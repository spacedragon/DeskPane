//! Software encoder for the isolated portal worker. Only system libraries
//! are opened here, even in builds that have a bundled client-side decoder.
use super::Request;
use openh264_sys2::{libloading::APILoader, *};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::ptr::{from_mut, null_mut};

fn compatible(version: OpenH264Version) -> bool {
    // The C encoder structures are identical in the 2.6 and 2.7 headers.
    version.uMajor == 2 && matches!(version.uMinor, 6 | 7)
}

fn budget(bps: u32, requested: u32, actual: f32) -> Option<i32> {
    // RC_BITRATE_MODE divides the configured bitrate by the codec's own
    // frame rate. Keep that per-frame allocation when it clamps 120 to 60.
    if requested == 0 || !(1.0..=480.0).contains(&actual) {
        return None;
    }
    let value = (bps as f64 * f64::from(actual) / f64::from(requested)).round();
    (1.0..=f64::from(i32::MAX))
        .contains(&value)
        .then_some(value as i32)
}

fn threads(available: usize) -> u16 {
    // Leave room for capture, the compositor and the foreground app.
    (available / 2).clamp(1, 3) as u16
}

fn check(result: i32) -> Option<()> {
    (result == 0).then_some(())
}

pub(super) struct Encoder {
    api: APILoader,
    handle: *mut ISVCEncoder,
    initialized: bool,
    pixels: Vec<u8>,
    timestamp_us: i64,
    fps: u32,
    actual: f32,
    level: u8,
}

impl Encoder {
    fn library() -> Option<APILoader> {
        // SAFETY: fixed system SONAMEs. Check the version and all required
        // entry points before creating any object. Keep the loader alive
        // until after Uninitialize and WelsDestroySVCEncoder.
        ["libopenh264.so.8", "libopenh264.so.9", "libopenh264.so"]
            .into_iter()
            .find_map(|name| unsafe {
                let api = APILoader::new(name).ok()?;
                let version = (api.WelsGetCodecVersion.as_ref().ok()?)();
                compatible(version).then_some(api)
            })
    }

    pub fn open(first: Request) -> Option<Self> {
        let api = Self::library()?;
        let mut handle = null_mut();
        api.WelsDestroySVCEncoder.as_ref().ok()?;
        // SAFETY: the version-checked constructor initializes this out pointer.
        unsafe { check((api.WelsCreateSVCEncoder.as_ref().ok()?)(&mut handle))? };
        if handle.is_null() {
            return None;
        }
        let mut encoder = Self {
            api,
            handle,
            initialized: false,
            pixels: Vec::new(),
            timestamp_us: 0,
            fps: 0,
            actual: 0.0,
            level: first.level(),
        };
        encoder.initialize(first)?;
        Some(encoder)
    }

    fn methods(&self) -> Option<&ISVCEncoderVtbl> {
        // SAFETY: only constructed with a live, non-null encoder handle.
        unsafe { (*self.handle).as_ref() }
    }

    fn initialize(&mut self, r: Request) -> Option<()> {
        let w = r.format.width as i32;
        let h = r.format.height as i32;
        let count = threads(std::thread::available_parallelism().map_or(1, usize::from));
        let mut config = SEncParamExt::default();
        let api = self.methods()?;
        // SAFETY: this object and its parameter layout use the same checked ABI.
        unsafe { check((api.GetDefaultParams?)(self.handle, &mut config))? };
        config.iUsageType = CAMERA_VIDEO_REAL_TIME;
        config.iPicWidth = w;
        config.iPicHeight = h;
        config.iTargetBitrate = r.bps as i32;
        config.iRCMode = RC_BITRATE_MODE;
        config.iMinQp = 12;
        config.iMaxQp = 51;
        config.fMaxFrameRate = r.fps as f32;
        config.iTemporalLayerNum = 1;
        config.iSpatialLayerNum = 1;
        config.iComplexityMode = LOW_COMPLEXITY;
        config.uiIntraPeriod = 0;
        config.iNumRefFrame = 1;
        config.bEnableFrameSkip = false;
        config.bEnableDenoise = false;
        config.bEnableSceneChangeDetect = false;
        config.iMultipleThreadIdc = count;
        config.iEntropyCodingModeFlag = 1;
        let layer = &mut config.sSpatialLayers[0];
        layer.iVideoWidth = w;
        layer.iVideoHeight = h;
        layer.fFrameRate = config.fMaxFrameRate;
        layer.iSpatialBitrate = config.iTargetBitrate;
        layer.uiProfileIdc = PRO_HIGH;
        // Auto level only sees the library's 60 Hz clock.
        layer.uiLevelIdc = self.level.into();
        layer.sSliceArgument.uiSliceMode = if count == 1 {
            SM_SINGLE_SLICE
        } else {
            SM_FIXEDSLCNUM_SLICE
        };
        layer.sSliceArgument.uiSliceNum = count.into();
        layer.bVideoSignalTypePresent = true;
        layer.uiVideoFormat = 5;
        layer.bFullRange = true;
        layer.bColorDescriptionPresent = true;
        let matrix = if r.format.bt709 { 1 } else { 6 };
        layer.uiColorPrimaries = matrix;
        layer.uiTransferCharacteristics = matrix;
        layer.uiColorMatrix = matrix;
        // SAFETY: InitializeExt copies the configuration synchronously.
        unsafe { check((api.InitializeExt?)(self.handle, &config))? };
        self.initialized = true;
        self.pixels.resize((w * h * 3 / 2) as usize, 0);
        self.rate(r)
    }

    fn rate(&mut self, request: Request) -> Option<()> {
        // SAFETY: FRAME_RATE expects a float and BITRATE expects SBitrateInfo.
        // Neither option retains the pointer beyond the call.
        unsafe {
            let set = self.methods()?.SetOption?;
            if request.fps != self.fps {
                let mut fps = request.fps as f32;
                if self.fps != 0 {
                    check(set(
                        self.handle,
                        ENCODER_OPTION_FRAME_RATE,
                        from_mut(&mut fps).cast(),
                    ))?;
                }
                let mut actual = 0.0f32;
                check((self.methods()?.GetOption?)(
                    self.handle,
                    ENCODER_OPTION_FRAME_RATE,
                    from_mut(&mut actual).cast(),
                ))?;
                self.actual = actual;
                self.fps = request.fps;
            }
            let mut rate = SBitrateInfo {
                iLayer: SPATIAL_LAYER_ALL,
                iBitrate: budget(request.bps, self.fps, self.actual)?,
            };
            check(set(
                self.handle,
                ENCODER_OPTION_BITRATE,
                from_mut(&mut rate).cast(),
            ))
        }
    }

    pub fn encode(
        &mut self,
        file: &File,
        r: Request,
        index: u32,
        changed: bool,
    ) -> Option<Vec<u8>> {
        if r.level() > self.level {
            // Sequence starts an IDR on upgrade. Reinitialize the software
            // encoder so it cannot reuse an SPS from a lower cap.
            *self = Self::open(r)?;
        } else if changed {
            self.rate(r)?;
        }
        if index == 0 && self.timestamp_us != 0 {
            // SAFETY: the C header omits the trailing layer argument of the
            // Linux C++ virtual method. Pass the documented all-layer default
            // explicitly instead of letting the callee read an absent argument.
            unsafe {
                let force: unsafe extern "C" fn(*mut ISVCEncoder, bool, i32) -> i32 =
                    std::mem::transmute(self.methods()?.ForceIntraFrame?);
                check(force(self.handle, true, -1))?;
            }
        }
        file.read_exact_at(&mut self.pixels, 0).ok()?;
        let w = r.format.width as i32;
        let h = r.format.height as i32;
        let n = (w * h) as usize;
        let pic = SSourcePicture {
            iColorFormat: videoFormatI420,
            iPicWidth: w,
            iPicHeight: h,
            iStride: [w, w / 2, w / 2, 0],
            pData: [
                self.pixels.as_mut_ptr(),
                self.pixels[n..].as_mut_ptr(),
                self.pixels[n + n / 4..].as_mut_ptr(),
                null_mut(),
            ],
            uiTimeStamp: self.timestamp_us / 1000,
            ..Default::default()
        };
        self.timestamp_us += 1_000_000 / i64::from(r.fps);
        let mut info = SFrameBSInfo::default();
        // SAFETY: the checked, even frame dimensions match the three planes
        // above. The library owns the layer data until the next EncodeFrame.
        unsafe {
            check((self.methods()?.EncodeFrame?)(self.handle, &pic, &mut info))?;
        }
        let total = usize::try_from(info.iFrameSizeInBytes).ok()?;
        if !(1..=deskpane_protocol::MAX_UNI_VIDEO_FRAME_BYTES).contains(&total) {
            return None;
        }
        let mut out = Vec::with_capacity(total);
        for layer in info.sLayerInfo.get(..info.iLayerNum as usize)? {
            if !(1..=total).contains(&(layer.iNalCount as usize))
                || layer.pNalLengthInByte.is_null()
                || layer.pBsBuf.is_null()
            {
                return None;
            }
            // SAFETY: each populated layer supplies iNalCount sizes and their
            // concatenated NAL units. Copy before the next codec operation.
            unsafe {
                let sizes =
                    std::slice::from_raw_parts(layer.pNalLengthInByte, layer.iNalCount as usize);
                let len = sizes
                    .iter()
                    .try_fold(0usize, |sum, &n| sum.checked_add(usize::try_from(n).ok()?))?;
                if len > total - out.len() {
                    return None;
                }
                out.extend_from_slice(std::slice::from_raw_parts(layer.pBsBuf, len));
            }
        }
        (out.len() == total).then_some(out)
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: the constructor verified the destructor before taking ownership.
        unsafe {
            if self.initialized {
                if let Some(stop) = self.methods().and_then(|v| v.Uninitialize) {
                    stop(self.handle);
                }
            }
            (self.api.WelsDestroySVCEncoder.as_ref().unwrap())(self.handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn clamped_fps_preserves_the_requested_bits_per_frame() {
        for bps in [4_000_000, 16_000_000] {
            assert_eq!(budget(bps, 120, 60.), Some((bps / 2) as i32));
            assert_eq!(budget(bps, 60, 60.), Some(bps as i32));
            assert_eq!(budget(bps, 30, 30.), Some(bps as i32));
            assert_eq!(budget(bps, 60, f32::NAN), None);
            assert_eq!(budget(bps, 120, 0.), None);
        }
    }
    #[test]
    fn system_bitstream_covers_a_hot_cap_increase() {
        // The library is optional on build and CI machines.
        let Some(_library) = Encoder::library() else {
            return;
        };
        let pixels = File::open("/dev/zero").unwrap();
        for (w, h, initial, level) in [
            (1280, 800, 60, 40),
            (1920, 1080, 30, 40),
            (1920, 1080, 60, 42),
            (1920, 1080, 120, 51),
            (2560, 1440, 60, 51),
            (2560, 1440, 120, 52),
            (3840, 2160, 60, 52),
        ] {
            let mut r = Request::parse([w, h, 0, 0, initial, 16_000_000, 1, 1]).unwrap();
            let mut encoder = Encoder::open(r).unwrap();
            for changed in [false, true] {
                if changed {
                    if w != 1920 {
                        break;
                    }
                    r.fps = 120;
                }
                let bytes = encoder.encode(&pixels, r, 0, changed).unwrap();
                let sps = bytes
                    .windows(7)
                    .find(|n| n[..4] == [0, 0, 1, 0x67])
                    .unwrap();
                assert_eq!((sps[4], sps[6]), (100, if changed { 51 } else { level }));
            }
        }
    }

    #[test]
    fn restrict_versions_and_thread_count() {
        for (major, minor, expected) in [(2, 6, true), (2, 7, true), (2, 5, false), (3, 6, false)] {
            assert_eq!(
                compatible(OpenH264Version {
                    uMajor: major,
                    uMinor: minor,
                    ..Default::default()
                }),
                expected
            );
        }
        assert_eq!([1, 2, 4, 8, 64].map(threads), [1, 1, 2, 3, 3]);
    }
}
