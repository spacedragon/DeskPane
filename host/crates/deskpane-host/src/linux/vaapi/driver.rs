//! The only FFI boundary. One process owns one VA display and two alternating
//! reference surfaces. No libva symbol is linked into the host at startup.
#[allow(
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    dead_code,
    clippy::all
)]
#[path = "bindings.rs"]
mod ffi;
use super::{h264, Format, Request};
use ffi::*;
use std::ffi::{c_void, CStr};
use std::fs::{File, OpenOptions};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::ptr::{addr_of_mut, null_mut};

pub(super) fn bind_parent() -> Option<()> {
    let parent = std::env::args().nth(2)?.parse::<libc::pid_t>().ok()?;
    // SAFETY: scalar arguments only. Check after arming to cover orphaning during exec.
    unsafe {
        (libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == 0 && libc::getppid() == parent)
            .then_some(())
    }
}

pub(super) fn receive() -> Option<(Request, OwnedFd)> {
    let mut words = [0u32; 8];
    let mut io = libc::iovec {
        iov_base: words.as_mut_ptr().cast(),
        iov_len: size_of_val(&words),
    };
    let mut control = [0usize; 3];
    // SAFETY: stdin is the connected socket from the portal. The aligned
    // control buffer holds one cmsghdr and one padded descriptor. recvmsg
    // transfers ownership of the descriptor into this process.
    unsafe {
        let mut msg: libc::msghdr = std::mem::zeroed();
        msg.msg_iov = &mut io;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr().cast();
        msg.msg_controllen = size_of_val(&control);
        let n = libc::recvmsg(0, &mut msg, libc::MSG_CMSG_CLOEXEC);
        if n != size_of_val(&words) as isize
            || msg.msg_flags & (libc::MSG_TRUNC | libc::MSG_CTRUNC) != 0
        {
            return None;
        }
        let c = libc::CMSG_FIRSTHDR(&msg);
        if c.is_null()
            || (*c).cmsg_level != libc::SOL_SOCKET
            || (*c).cmsg_type != libc::SCM_RIGHTS
            || (*c).cmsg_len != libc::CMSG_LEN(size_of::<i32>() as u32) as usize
        {
            return None;
        }
        let fd = OwnedFd::from_raw_fd(libc::CMSG_DATA(c).cast::<i32>().read_unaligned());
        Some((Request::parse(words)?, fd))
    }
}

struct Library(*mut c_void);
impl Library {
    fn load(name: &CStr) -> Option<Self> {
        // SAFETY: fixed NUL-terminated system SONAME. Keep both handles
        // resident until the short-lived driver process exits.
        let handle = unsafe { libc::dlopen(name.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        (!handle.is_null()).then_some(Self(handle))
    }
}

pub(super) struct Device {
    api: Api,
    display: VADisplay,
    _render: File,
    vpp: u32,
    encoder: u32,
    nv12: u32,
    reference: [u32; 2],
    coded: u32,
    previous: VAPictureH264,
}

fn ok(status: VAStatus) -> Option<()> {
    (status == 0).then_some(())
}

impl Device {
    pub fn open(format: Format) -> Option<Self> {
        let api = Api::load()?;
        let render = (128..192).find_map(|i| {
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(format!("/dev/dri/renderD{i}"))
                .ok()
        })?;
        let (w, h) = (format.width, format.height);
        let (mut major, mut minor) = (0, 0);
        let (mut config, mut nv12, mut vpp, mut encoder, mut coded) = (0, 0, 0, 0, 0);
        let mut reference = [0; 2];
        let mut attrs = [
            VAConfigAttrib {
                type_: VAConfigAttribRTFormat,
                value: VA_RT_FORMAT_YUV420,
            },
            VAConfigAttrib {
                type_: VAConfigAttribRateControl,
                value: VA_RC_CBR,
            },
            VAConfigAttrib {
                type_: VAConfigAttribEncPackedHeaders,
                value: VA_ENC_PACKED_HEADER_SEQUENCE
                    | VA_ENC_PACKED_HEADER_PICTURE
                    | VA_ENC_PACKED_HEADER_SLICE,
            },
        ];
        // SAFETY: render stays open for the entire VA display lifetime.
        // All arrays and output pointers are live for the specified counts.
        unsafe {
            let display = (api.vaGetDisplayDRM)(render.as_raw_fd());
            if display.is_null() {
                return None;
            }
            ok((api.vaInitialize)(display, &mut major, &mut minor))?;
            if major != 1 || minor < 17 {
                return None;
            }
            ok((api.vaCreateConfig)(
                display,
                VAProfileNone,
                VAEntrypointVideoProc,
                null_mut(),
                0,
                &mut config,
            ))?;
            ok((api.vaCreateSurfaces)(
                display,
                VA_RT_FORMAT_YUV420,
                w,
                h,
                &mut nv12,
                1,
                null_mut(),
                0,
            ))?;
            ok((api.vaCreateContext)(
                display,
                config,
                w as i32,
                h as i32,
                VA_PROGRESSIVE as i32,
                &mut nv12,
                1,
                &mut vpp,
            ))?;
            ok((api.vaCreateConfig)(
                display,
                VAProfileH264High,
                VAEntrypointEncSlice,
                attrs.as_mut_ptr(),
                3,
                &mut config,
            ))?;
            ok((api.vaCreateSurfaces)(
                display,
                VA_RT_FORMAT_YUV420,
                w,
                h,
                reference.as_mut_ptr(),
                2,
                null_mut(),
                0,
            ))?;
            ok((api.vaCreateContext)(
                display,
                config,
                w as i32,
                h as i32,
                VA_PROGRESSIVE as i32,
                reference.as_mut_ptr(),
                2,
                &mut encoder,
            ))?;
            ok((api.vaCreateBuffer)(
                display,
                encoder,
                VAEncCodedBufferType,
                w * h * 3,
                1,
                null_mut(),
                &mut coded,
            ))?;
            Some(Self {
                api,
                display,
                _render: render,
                vpp,
                encoder,
                nv12,
                reference,
                coded,
                previous: Default::default(),
            })
        }
    }

    fn import(&self, fd: BorrowedFd<'_>, request: Request) -> Option<u32> {
        let (w, h) = (request.format.width, request.format.height);
        // SAFETY: DMA-BUF implements SEEK_END for the backing object size.
        let size = u32::try_from(unsafe { libc::lseek(fd.as_raw_fd(), 0, libc::SEEK_END) }).ok()?;
        if size < request.offset + request.pitch * (h - 1) + w * 4 {
            return None;
        }
        let mut desc = VADRMPRIMESurfaceDescriptor {
            fourcc: VA_FOURCC_BGRX,
            width: w,
            height: h,
            num_objects: 1,
            num_layers: 1,
            ..Default::default()
        };
        desc.objects[0].fd = fd.as_raw_fd();
        desc.objects[0].size = size;
        desc.layers[0].drm_format = u32::from_le_bytes(*b"XR24");
        desc.layers[0].num_planes = 1;
        desc.layers[0].pitch[0] = request.pitch;
        desc.layers[0].offset[0] = request.offset;
        let mut attrs = [VASurfaceAttrib::default(); 3];
        for a in &mut attrs {
            a.flags = VA_SURFACE_ATTRIB_SETTABLE;
            a.value.type_ = VAGenericValueTypeInteger;
        }
        attrs[0].type_ = VASurfaceAttribMemoryType;
        attrs[0].value.value.i = VA_SURFACE_ATTRIB_MEM_TYPE_DRM_PRIME_2 as i32;
        attrs[1].type_ = VASurfaceAttribExternalBufferDescriptor;
        attrs[1].value.type_ = VAGenericValueTypePointer;
        attrs[1].value.value.p = addr_of_mut!(desc).cast();
        attrs[2].type_ = VASurfaceAttribPixelFormat;
        attrs[2].value.value.i = VA_FOURCC_BGRX as i32;
        let mut surface = 0;
        // SAFETY: single linear XR24 plane, extent validated against the FD.
        // The caller retains the FD until the converted surface is synchronized.
        unsafe {
            ok((self.api.vaCreateSurfaces)(
                self.display,
                VA_RT_FORMAT_RGB32,
                w,
                h,
                &mut surface,
                1,
                attrs.as_mut_ptr(),
                3,
            ))?;
        }
        Some(surface)
    }

    fn submit<T: ?Sized>(&self, ctx: u32, kind: VABufferType, buf: &mut T) -> Option<()> {
        let mut id = 0;
        // SAFETY: only VA parameter structs and packed byte slices are submitted.
        // vaCreateBuffer copies exactly size_of_val bytes before returning.
        unsafe {
            ok((self.api.vaCreateBuffer)(
                self.display,
                ctx,
                kind,
                size_of_val(buf) as u32,
                1,
                (buf as *mut T).cast(),
                &mut id,
            ))?;
            ok((self.api.vaRenderPicture)(self.display, ctx, &mut id, 1))?;
            ok((self.api.vaDestroyBuffer)(self.display, id))
        }
    }

    fn packed(&self, kind: u32, mut h: h264::Header) -> Option<()> {
        let mut info = VAEncPackedHeaderParameterBuffer {
            type_: kind,
            bit_length: h.bits,
            ..Default::default()
        };
        self.submit(
            self.encoder,
            VAEncPackedHeaderParameterBufferType,
            &mut info,
        )?;
        self.submit(
            self.encoder,
            VAEncPackedHeaderDataBufferType,
            h.bytes.as_mut_slice(),
        )
    }

    fn output(&self) -> Option<Vec<u8>> {
        let mut raw = null_mut();
        let mut bytes = Vec::new();
        // SAFETY: the synchronized coded buffer is mapped until unmap. VA
        // owns the segment chain; copy payloads only while the mapping lives.
        unsafe {
            ok((self.api.vaMapBuffer)(self.display, self.coded, &mut raw))?;
            let mut segment = raw.cast::<VACodedBufferSegment>();
            while let Some(s) = segment.as_ref() {
                if s.buf.is_null()
                    || s.size == 0
                    || s.bit_offset != 0
                    || s.status
                        & (VA_CODED_BUF_STATUS_FRAME_SIZE_OVERFLOW
                            | VA_CODED_BUF_STATUS_BAD_BITSTREAM
                            | VA_CODED_BUF_STATUS_SLICE_OVERFLOW_MASK)
                        != 0
                    || bytes.len() + s.size as usize > deskpane_protocol::MAX_UNI_VIDEO_FRAME_BYTES
                {
                    return None;
                }
                bytes.extend_from_slice(std::slice::from_raw_parts(
                    s.buf.cast::<u8>(),
                    s.size as usize,
                ));
                segment = s.next.cast();
            }
            ok((self.api.vaUnmapBuffer)(self.display, self.coded))?;
        }
        Some(bytes)
    }

    pub fn encode(
        &mut self,
        fd: BorrowedFd<'_>,
        r: Request,
        index: u32,
        changed: bool,
    ) -> Option<Vec<u8>> {
        let mut surface = self.import(fd, r)?;
        let matrix = if r.format.bt709 {
            VAProcColorStandardBT709
        } else {
            VAProcColorStandardBT601
        };
        let mut v = VAProcPipelineParameterBuffer {
            surface,
            surface_color_standard: matrix,
            output_color_standard: matrix,
            ..Default::default()
        };
        v.input_color_properties.color_range = VA_SOURCE_RANGE_FULL as u8;
        v.output_color_properties.color_range = VA_SOURCE_RANGE_FULL as u8;
        let a = &self.api;
        let d = self.display;
        let e = self.encoder;
        // SAFETY: both contexts and the destination surface belong to d.
        unsafe {
            ok((a.vaBeginPicture)(d, self.vpp, self.nv12))?;
            self.submit(self.vpp, VAProcPipelineParameterBufferType, &mut v)?;
            ok((a.vaEndPicture)(d, self.vpp))?;
            ok((a.vaBeginPicture)(d, e, self.nv12))?;
        }
        self.previous = self.parameters(r, index, changed)?;
        // SAFETY: wait for both readers before returning the DMA-BUF.
        unsafe {
            ok((a.vaEndPicture)(d, e))?;
            ok((a.vaSyncSurface)(d, self.nv12))?;
            ok((a.vaDestroySurfaces)(d, &mut surface, 1))?;
        }
        self.output()
    }

    fn parameters(&self, r: Request, index: u32, changed: bool) -> Option<VAPictureH264> {
        let key = index == 0;
        let Format {
            width,
            height,
            bt709,
        } = r.format;
        let e = self.encoder;
        let (cols, rows) = (width.div_ceil(16), height.div_ceil(16));
        if key || changed {
            let mut q = VAEncSequenceParameterBufferH264 {
                level_idc: 52,
                intra_period: 1024,
                intra_idr_period: 1024,
                ip_period: 1,
                bits_per_second: r.bps,
                max_num_ref_frames: 1,
                picture_width_in_mbs: cols as u16,
                picture_height_in_mbs: rows as u16,
                frame_cropping_flag: u8::from(cols * 16 != width || rows * 16 != height),
                frame_crop_right_offset: (cols * 16 - width) / 2,
                frame_crop_bottom_offset: (rows * 16 - height) / 2,
                vui_parameters_present_flag: 1,
                time_scale: 2 * r.fps,
                num_units_in_tick: 1,
                ..Default::default()
            };
            // SAFETY: the zero-initialized VA flag unions are plain u32
            // storage. Only use the generated bitfield view of each union.
            unsafe {
                q.seq_fields.bits.set_chroma_format_idc(1);
                q.seq_fields.bits.set_frame_mbs_only_flag(1);
                q.seq_fields.bits.set_direct_8x8_inference_flag(1);
                q.seq_fields.bits.set_log2_max_frame_num_minus4(8);
                q.seq_fields.bits.set_log2_max_pic_order_cnt_lsb_minus4(8);
                q.vui_fields.bits.set_timing_info_present_flag(1);
            }
            self.submit(e, VAEncSequenceParameterBufferType, &mut q)?;
        }
        #[repr(C)]
        struct Misc<T>(VAEncMiscParameterType, T);
        let fr = VAEncMiscParameterFrameRate {
            framerate: r.fps,
            ..Default::default()
        };
        self.submit(
            e,
            VAEncMiscParameterBufferType,
            &mut Misc(VAEncMiscParameterTypeFrameRate, fr),
        )?;
        let mut rc = VAEncMiscParameterRateControl {
            bits_per_second: r.bps,
            target_percentage: 100,
            window_size: 500,
            max_qp: 51,
            min_qp: if r.compact { 48 } else { 0 },
            initial_qp: if r.compact { 51 } else { 0 },
            ..Default::default()
        };
        // SAFETY: same zeroed integer union representation as above.
        unsafe {
            rc.rc_flags.bits.set_disable_frame_skip(1);
            rc.rc_flags.bits.set_disable_bit_stuffing(1);
            rc.rc_flags.bits.set_reset(changed.into());
        }
        self.submit(
            e,
            VAEncMiscParameterBufferType,
            &mut Misc(VAEncMiscParameterTypeRateControl, rc),
        )?;
        let invalid = VAPictureH264 {
            picture_id: u32::MAX,
            flags: VA_PICTURE_H264_INVALID,
            ..Default::default()
        };
        let mut p = VAEncPictureParameterBufferH264 {
            CurrPic: VAPictureH264 {
                picture_id: self.reference[index as usize % 2],
                frame_idx: index,
                TopFieldOrderCnt: (index * 2) as i32,
                BottomFieldOrderCnt: (index * 2) as i32,
                ..Default::default()
            },
            ReferenceFrames: [invalid; 16],
            coded_buf: self.coded,
            frame_num: index as u16,
            pic_init_qp: 26,
            ..Default::default()
        };
        if !key {
            p.ReferenceFrames[0] = self.previous;
        }
        // SAFETY: same zeroed integer union representation as above.
        unsafe {
            p.pic_fields.bits.set_idr_pic_flag(key.into());
            p.pic_fields.bits.set_reference_pic_flag(1);
            p.pic_fields.bits.set_entropy_coding_mode_flag(1);
            p.pic_fields
                .bits
                .set_deblocking_filter_control_present_flag(1);
        }
        self.submit(e, VAEncPictureParameterBufferType, &mut p)?;
        if key {
            self.packed(
                VAEncPackedHeaderSequence,
                h264::sequence(width, height, bt709),
            )?;
            self.packed(VAEncPackedHeaderPicture, h264::picture())?;
        }
        self.packed(VAEncPackedHeaderSlice, h264::slice(index))?;
        let mut slice = VAEncSliceParameterBufferH264 {
            num_macroblocks: cols * rows,
            macroblock_info: u32::MAX,
            slice_type: if key { 2 } else { 0 },
            pic_order_cnt_lsb: (index * 2) as u16,
            RefPicList0: [invalid; 32],
            RefPicList1: [invalid; 32],
            ..Default::default()
        };
        if !key {
            slice.RefPicList0[0] = self.previous;
        }
        self.submit(e, VAEncSliceParameterBufferType, &mut slice)?;
        p.CurrPic.flags = VA_PICTURE_H264_SHORT_TERM_REFERENCE;
        Some(p.CurrPic)
    }
}
