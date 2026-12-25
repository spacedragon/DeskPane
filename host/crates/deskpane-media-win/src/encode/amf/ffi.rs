//! The part of the AMF runtime interface that the encoder uses, declared from
//! the MIT licensed public C headers of the GPUOpen AMF SDK (see
//! `scripts/notices/extra.txt`). The runtime itself, `amfrt64.dll`, belongs to
//! the AMD graphics driver and is only loaded when present.
//!
//! The virtual tables repeat the header order, including the unused entries.

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;
use std::sync::Mutex;

use windows::core::{s, w};
use windows::Win32::Foundation::{FreeLibrary, HMODULE};
use windows::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
};

use super::Value;
use crate::encode::EncodeError;

pub(super) const AMF_OK: i32 = 0;
const AMF_REPEAT: i32 = 24;
pub(super) const AMF_INPUT_FULL: i32 = 25;
const AMF_NEED_MORE_INPUT: i32 = 44;

const AMF_FULL_VERSION: u64 = (1u64 << 48) | (4u64 << 32) | (33u64 << 16);
const AMF_DX11_0: i32 = 110;
const AMF_SURFACE_NV12: i32 = 1;

const AMF_VARIANT_EMPTY: i32 = 0;
const AMF_VARIANT_BOOL: i32 = 1;
const AMF_VARIANT_INT64: i32 = 2;
const AMF_VARIANT_SIZE: i32 = 5;
const AMF_VARIANT_RATE: i32 = 7;
const AMF_VARIANT_INTERFACE: i32 = 12;

#[repr(C)]
#[derive(Clone, Copy)]
struct AmfGuid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

const IID_AMF_BUFFER: AmfGuid = AmfGuid {
    data1: 0xb04b_7248,
    data2: 0xb6f0,
    data3: 0x4321,
    data4: [0xb6, 0x91, 0xba, 0xa4, 0x74, 0x0f, 0x9f, 0xcb],
};

#[repr(C)]
#[derive(Clone, Copy)]
struct AmfSize {
    width: i32,
    height: i32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AmfRate {
    num: u32,
    den: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
union AmfVariantUnion {
    bool_value: u8,
    int64_value: i64,
    ptr_value: *mut c_void,
    size_value: AmfSize,
    rate_value: AmfRate,
    raw: [u64; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct AmfVariantStruct {
    ty: i32,
    _pad: i32,
    val: AmfVariantUnion,
}

const _: () = assert!(size_of::<AmfVariantStruct>() == 24);
const _: () = assert!(std::mem::align_of::<AmfVariantStruct>() == 8);

impl AmfVariantStruct {
    fn empty() -> Self {
        Self {
            ty: AMF_VARIANT_EMPTY,
            _pad: 0,
            val: AmfVariantUnion { raw: [0, 0] },
        }
    }

    fn from(v: Value) -> Self {
        let mut s = Self::empty();
        match v {
            Value::Bool(b) => {
                s.ty = AMF_VARIANT_BOOL;
                s.val.bool_value = u8::from(b);
            }
            Value::Int64(i) => {
                s.ty = AMF_VARIANT_INT64;
                s.val.int64_value = i;
            }
            Value::Size(width, height) => {
                s.ty = AMF_VARIANT_SIZE;
                s.val.size_value = AmfSize { width, height };
            }
            Value::Rate(num, den) => {
                s.ty = AMF_VARIANT_RATE;
                s.val.rate_value = AmfRate { num, den };
            }
        }
        s
    }

    fn as_i64(&self) -> Option<i64> {
        if self.ty == AMF_VARIANT_INT64 {
            Some(unsafe { self.val.int64_value })
        } else {
            None
        }
    }

    fn as_interface(&self) -> Option<*mut AMFData> {
        if self.ty == AMF_VARIANT_INTERFACE {
            let p = unsafe { self.val.ptr_value } as *mut AMFData;
            (!p.is_null()).then_some(p)
        } else {
            None
        }
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[repr(C)]
struct AMFFactory {
    vtbl: *const AMFFactoryVtbl,
}

#[repr(C)]
struct AMFFactoryVtbl {
    create_context: unsafe extern "system" fn(*mut AMFFactory, *mut *mut AMFContext) -> i32,
    create_component: unsafe extern "system" fn(
        *mut AMFFactory,
        *mut AMFContext,
        *const u16,
        *mut *mut AMFComponent,
    ) -> i32,
    _set_cache_folder: unsafe extern "system" fn(*mut AMFFactory, *const u16) -> i32,
    _get_cache_folder: unsafe extern "system" fn(*mut AMFFactory) -> *const u16,
    _get_debug: unsafe extern "system" fn(*mut AMFFactory, *mut *mut c_void) -> i32,
    _get_trace: unsafe extern "system" fn(*mut AMFFactory, *mut *mut c_void) -> i32,
    _get_programs: unsafe extern "system" fn(*mut AMFFactory, *mut *mut c_void) -> i32,
}

#[repr(C)]
struct AMFContext {
    vtbl: *const AMFContextVtbl,
}

#[repr(C)]
struct AMFContextVtbl {
    // AMFInterface (3)
    _acquire: unsafe extern "system" fn(*mut AMFContext) -> i32,
    release: unsafe extern "system" fn(*mut AMFContext) -> i32,
    _query_interface:
        unsafe extern "system" fn(*mut AMFContext, *const AmfGuid, *mut *mut c_void) -> i32,
    // AMFPropertyStorage (10)
    _set_property: unsafe extern "system" fn(*mut AMFContext, *const u16, AmfVariantStruct) -> i32,
    _get_property:
        unsafe extern "system" fn(*mut AMFContext, *const u16, *mut AmfVariantStruct) -> i32,
    _has_property: unsafe extern "system" fn(*mut AMFContext, *const u16) -> u8,
    _get_property_count: unsafe extern "system" fn(*mut AMFContext) -> usize,
    _get_property_at: unsafe extern "system" fn(
        *mut AMFContext,
        usize,
        *mut u16,
        usize,
        *mut AmfVariantStruct,
    ) -> i32,
    _clear: unsafe extern "system" fn(*mut AMFContext) -> i32,
    _add_to: unsafe extern "system" fn(*mut AMFContext, *mut c_void, u8, u8) -> i32,
    _copy_to: unsafe extern "system" fn(*mut AMFContext, *mut c_void, u8) -> i32,
    _add_observer: unsafe extern "system" fn(*mut AMFContext, *mut c_void),
    _remove_observer: unsafe extern "system" fn(*mut AMFContext, *mut c_void),
    // AMFContext
    terminate: unsafe extern "system" fn(*mut AMFContext) -> i32,
    // DX9 (4)
    _init_dx9: unsafe extern "system" fn(*mut AMFContext, *mut c_void) -> i32,
    _get_dx9_device: unsafe extern "system" fn(*mut AMFContext, i32) -> *mut c_void,
    _lock_dx9: unsafe extern "system" fn(*mut AMFContext) -> i32,
    _unlock_dx9: unsafe extern "system" fn(*mut AMFContext) -> i32,
    // DX11 (4)
    init_dx11: unsafe extern "system" fn(*mut AMFContext, *mut c_void, i32) -> i32,
    _get_dx11_device: unsafe extern "system" fn(*mut AMFContext, i32) -> *mut c_void,
    _lock_dx11: unsafe extern "system" fn(*mut AMFContext) -> i32,
    _unlock_dx11: unsafe extern "system" fn(*mut AMFContext) -> i32,
    // OpenCL (8)
    _init_opencl: unsafe extern "system" fn(*mut AMFContext, *mut c_void) -> i32,
    _get_opencl_context: unsafe extern "system" fn(*mut AMFContext) -> *mut c_void,
    _get_opencl_command_queue: unsafe extern "system" fn(*mut AMFContext) -> *mut c_void,
    _get_opencl_device_id: unsafe extern "system" fn(*mut AMFContext) -> *mut c_void,
    _get_opencl_compute_factory:
        unsafe extern "system" fn(*mut AMFContext, *mut *mut c_void) -> i32,
    _init_opencl_ex: unsafe extern "system" fn(*mut AMFContext, *mut c_void) -> i32,
    _lock_opencl: unsafe extern "system" fn(*mut AMFContext) -> i32,
    _unlock_opencl: unsafe extern "system" fn(*mut AMFContext) -> i32,
    // OpenGL (5)
    _init_opengl:
        unsafe extern "system" fn(*mut AMFContext, *mut c_void, *mut c_void, *mut c_void) -> i32,
    _get_opengl_context: unsafe extern "system" fn(*mut AMFContext) -> *mut c_void,
    _get_opengl_drawable: unsafe extern "system" fn(*mut AMFContext) -> *mut c_void,
    _lock_opengl: unsafe extern "system" fn(*mut AMFContext) -> i32,
    _unlock_opengl: unsafe extern "system" fn(*mut AMFContext) -> i32,
    // XV (4)
    _init_xv: unsafe extern "system" fn(*mut AMFContext, *mut c_void) -> i32,
    _get_xv_device: unsafe extern "system" fn(*mut AMFContext) -> *mut c_void,
    _lock_xv: unsafe extern "system" fn(*mut AMFContext) -> i32,
    _unlock_xv: unsafe extern "system" fn(*mut AMFContext) -> i32,
    // Gralloc (4)
    _init_gralloc: unsafe extern "system" fn(*mut AMFContext, *mut c_void) -> i32,
    _get_gralloc_device: unsafe extern "system" fn(*mut AMFContext) -> *mut c_void,
    _lock_gralloc: unsafe extern "system" fn(*mut AMFContext) -> i32,
    _unlock_gralloc: unsafe extern "system" fn(*mut AMFContext) -> i32,
    // Allocation (3)
    _alloc_buffer:
        unsafe extern "system" fn(*mut AMFContext, i32, usize, *mut *mut AMFBuffer) -> i32,
    _alloc_surface:
        unsafe extern "system" fn(*mut AMFContext, i32, i32, i32, i32, *mut *mut AMFSurface) -> i32,
    _alloc_audio_buffer: unsafe extern "system" fn(
        *mut AMFContext,
        i32,
        i32,
        i32,
        i32,
        i32,
        *mut *mut c_void,
    ) -> i32,
    // Wrap existing native objects
    _create_buffer_from_host_native: unsafe extern "system" fn(
        *mut AMFContext,
        *mut c_void,
        usize,
        *mut *mut AMFBuffer,
        *mut c_void,
    ) -> i32,
    _create_surface_from_host_native: unsafe extern "system" fn(
        *mut AMFContext,
        i32,
        i32,
        i32,
        i32,
        i32,
        *mut c_void,
        *mut *mut AMFSurface,
        *mut c_void,
    ) -> i32,
    _create_surface_from_dx9_native: unsafe extern "system" fn(
        *mut AMFContext,
        *mut c_void,
        *mut *mut AMFSurface,
        *mut c_void,
    ) -> i32,
    create_surface_from_dx11_native: unsafe extern "system" fn(
        *mut AMFContext,
        *mut c_void,
        *mut *mut AMFSurface,
        *mut c_void,
    ) -> i32,
}

#[repr(C)]
struct AMFComponent {
    vtbl: *const AMFComponentVtbl,
}

#[repr(C)]
struct AMFComponentVtbl {
    // AMFInterface (3)
    _acquire: unsafe extern "system" fn(*mut AMFComponent) -> i32,
    release: unsafe extern "system" fn(*mut AMFComponent) -> i32,
    _query_interface:
        unsafe extern "system" fn(*mut AMFComponent, *const AmfGuid, *mut *mut c_void) -> i32,
    // AMFPropertyStorage (10)
    set_property: unsafe extern "system" fn(*mut AMFComponent, *const u16, AmfVariantStruct) -> i32,
    get_property:
        unsafe extern "system" fn(*mut AMFComponent, *const u16, *mut AmfVariantStruct) -> i32,
    _has_property: unsafe extern "system" fn(*mut AMFComponent, *const u16) -> u8,
    _get_property_count: unsafe extern "system" fn(*mut AMFComponent) -> usize,
    _get_property_at: unsafe extern "system" fn(
        *mut AMFComponent,
        usize,
        *mut u16,
        usize,
        *mut AmfVariantStruct,
    ) -> i32,
    _clear: unsafe extern "system" fn(*mut AMFComponent) -> i32,
    _add_to: unsafe extern "system" fn(*mut AMFComponent, *mut c_void, u8, u8) -> i32,
    _copy_to: unsafe extern "system" fn(*mut AMFComponent, *mut c_void, u8) -> i32,
    _add_observer: unsafe extern "system" fn(*mut AMFComponent, *mut c_void),
    _remove_observer: unsafe extern "system" fn(*mut AMFComponent, *mut c_void),
    // AMFPropertyStorageEx (4) — MSVC reverses overloaded virtuals: GetPropertyInfo(name)
    // precedes GetPropertyInfo(index).
    _get_properties_info_count: unsafe extern "system" fn(*mut AMFComponent) -> usize,
    _get_property_info:
        unsafe extern "system" fn(*mut AMFComponent, *const u16, *mut *const c_void) -> i32,
    _get_property_info_at:
        unsafe extern "system" fn(*mut AMFComponent, usize, *mut *const c_void) -> i32,
    _validate_property: unsafe extern "system" fn(
        *mut AMFComponent,
        *const u16,
        AmfVariantStruct,
        *mut AmfVariantStruct,
    ) -> i32,
    // AMFComponent
    init: unsafe extern "system" fn(*mut AMFComponent, i32, i32, i32) -> i32,
    _re_init: unsafe extern "system" fn(*mut AMFComponent, i32, i32) -> i32,
    terminate: unsafe extern "system" fn(*mut AMFComponent) -> i32,
    _drain: unsafe extern "system" fn(*mut AMFComponent) -> i32,
    _flush: unsafe extern "system" fn(*mut AMFComponent) -> i32,
    submit_input: unsafe extern "system" fn(*mut AMFComponent, *mut AMFData) -> i32,
    query_output: unsafe extern "system" fn(*mut AMFComponent, *mut *mut AMFData) -> i32,
}

#[repr(C)]
struct AMFData {
    vtbl: *const AMFDataVtbl,
}

#[repr(C)]
struct AMFDataVtbl {
    // AMFInterface (3)
    _acquire: unsafe extern "system" fn(*mut AMFData) -> i32,
    release: unsafe extern "system" fn(*mut AMFData) -> i32,
    query_interface:
        unsafe extern "system" fn(*mut AMFData, *const AmfGuid, *mut *mut c_void) -> i32,
    // AMFPropertyStorage (10)
    set_property: unsafe extern "system" fn(*mut AMFData, *const u16, AmfVariantStruct) -> i32,
    get_property: unsafe extern "system" fn(*mut AMFData, *const u16, *mut AmfVariantStruct) -> i32,
    _has_property: unsafe extern "system" fn(*mut AMFData, *const u16) -> u8,
    _get_property_count: unsafe extern "system" fn(*mut AMFData) -> usize,
    _get_property_at: unsafe extern "system" fn(
        *mut AMFData,
        usize,
        *mut u16,
        usize,
        *mut AmfVariantStruct,
    ) -> i32,
    _clear: unsafe extern "system" fn(*mut AMFData) -> i32,
    _add_to: unsafe extern "system" fn(*mut AMFData, *mut c_void, u8, u8) -> i32,
    _copy_to: unsafe extern "system" fn(*mut AMFData, *mut c_void, u8) -> i32,
    _add_observer: unsafe extern "system" fn(*mut AMFData, *mut c_void),
    _remove_observer: unsafe extern "system" fn(*mut AMFData, *mut c_void),
    // AMFData
    _get_memory_type: unsafe extern "system" fn(*mut AMFData) -> i32,
    _duplicate: unsafe extern "system" fn(*mut AMFData, i32, *mut *mut AMFData) -> i32,
    _convert: unsafe extern "system" fn(*mut AMFData, i32) -> i32,
    _interop: unsafe extern "system" fn(*mut AMFData, i32) -> i32,
    _get_data_type: unsafe extern "system" fn(*mut AMFData) -> i32,
    _is_reusable: unsafe extern "system" fn(*mut AMFData) -> u8,
    set_pts: unsafe extern "system" fn(*mut AMFData, i64),
    get_pts: unsafe extern "system" fn(*mut AMFData) -> i64,
    _set_duration: unsafe extern "system" fn(*mut AMFData, i64),
    _get_duration: unsafe extern "system" fn(*mut AMFData) -> i64,
}

#[repr(C)]
struct AMFBuffer {
    vtbl: *const AMFBufferVtbl,
}

#[repr(C)]
struct AMFBufferVtbl {
    base: AMFDataVtbl,
    _set_size: unsafe extern "system" fn(*mut AMFBuffer, usize) -> i32,
    get_size: unsafe extern "system" fn(*mut AMFBuffer) -> usize,
    get_native: unsafe extern "system" fn(*mut AMFBuffer) -> *mut c_void,
}

#[repr(C)]
struct AMFSurface {
    vtbl: *const AMFSurfaceVtbl,
}

#[repr(C)]
struct AMFSurfaceVtbl {
    base: AMFDataVtbl,
    _get_format: unsafe extern "system" fn(*mut AMFSurface) -> i32,
    _get_planes_count: unsafe extern "system" fn(*mut AMFSurface) -> usize,
    _get_plane_at: unsafe extern "system" fn(*mut AMFSurface, usize) -> *mut c_void,
    _get_plane: unsafe extern "system" fn(*mut AMFSurface, i32) -> *mut c_void,
    _get_frame_type: unsafe extern "system" fn(*mut AMFSurface) -> i32,
    _set_frame_type: unsafe extern "system" fn(*mut AMFSurface, i32),
    set_crop: unsafe extern "system" fn(*mut AMFSurface, i32, i32, i32, i32) -> i32,
}

type QueryVersion = unsafe extern "C" fn(*mut u64) -> i32;
type Init = unsafe extern "C" fn(u64, *mut *mut AMFFactory) -> i32;

/// The loaded runtime. It is never unloaded: the driver keeps worker threads,
/// and rate changes can reopen a session at any time.
#[derive(Clone, Copy)]
pub(super) struct Runtime {
    version: u64,
    factory: *mut AMFFactory,
}

// The factory is one process-wide object without thread affinity.
unsafe impl Send for Runtime {}

impl Runtime {
    pub(super) fn get() -> Result<Self, EncodeError> {
        static LOADED: Mutex<Option<Runtime>> = Mutex::new(None);
        let mut loaded = LOADED.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(runtime) = *loaded {
            return Ok(runtime);
        }
        // Never search the program or working directory for a driver file.
        let module =
            unsafe { LoadLibraryExW(w!("amfrt64.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
                .map_err(|e| EncodeError::Unavailable(format!("amfrt64.dll: {e}")))?;
        match unsafe { Self::init(module) } {
            Ok(runtime) => Ok(*loaded.insert(runtime)),
            Err(e) => {
                let _ = unsafe { FreeLibrary(module) };
                Err(EncodeError::Unavailable(e))
            }
        }
    }

    unsafe fn init(module: HMODULE) -> Result<Self, String> {
        let query = GetProcAddress(module, s!("AMFQueryVersion")).ok_or("no AMFQueryVersion")?;
        let init = GetProcAddress(module, s!("AMFInit")).ok_or("no AMFInit")?;
        let query =
            std::mem::transmute::<unsafe extern "system" fn() -> isize, QueryVersion>(query);
        let init = std::mem::transmute::<unsafe extern "system" fn() -> isize, Init>(init);
        let mut version = 0;
        check("AMFQueryVersion", query(&mut version))?;
        let mut factory = ptr::null_mut();
        check("AMFInit", init(version.min(AMF_FULL_VERSION), &mut factory))?;
        if factory.is_null() {
            return Err("AMFInit returned no factory".into());
        }
        Ok(Self { version, factory })
    }

    pub(super) fn version(self) -> String {
        let part = |shift: u32| (self.version >> shift) & 0xffff;
        format!("{}.{}.{}.{}", part(48), part(32), part(16), part(0))
    }

    /// `device` is an `ID3D11Device` that outlives the context.
    pub(super) unsafe fn context(self, device: *mut c_void) -> Result<Context, String> {
        let mut context = ptr::null_mut();
        check(
            "CreateContext",
            ((*(*self.factory).vtbl).create_context)(self.factory, &mut context),
        )?;
        if context.is_null() {
            return Err("CreateContext returned nothing".into());
        }
        let context = Context(context);
        check(
            "InitDX11",
            ((*(*context.0).vtbl).init_dx11)(context.0, device, AMF_DX11_0),
        )?;
        Ok(context)
    }

    pub(super) unsafe fn component(self, context: &Context, id: &str) -> Result<Component, String> {
        let id = wide(id);
        let mut component = ptr::null_mut();
        check(
            "CreateComponent",
            ((*(*self.factory).vtbl).create_component)(
                self.factory,
                context.0,
                id.as_ptr(),
                &mut component,
            ),
        )?;
        if component.is_null() {
            return Err("CreateComponent returned nothing".into());
        }
        Ok(Component(component))
    }
}

pub(super) fn check(what: &str, result: i32) -> Result<(), String> {
    match result {
        AMF_OK => Ok(()),
        code => Err(format!("{what} failed with AMF_RESULT {code}")),
    }
}

pub(super) struct Context(*mut AMFContext);

impl Context {
    /// Wraps an NV12 `ID3D11Texture2D` without a copy.
    pub(super) unsafe fn surface(
        &self,
        texture: *mut c_void,
        width: u32,
        height: u32,
    ) -> Result<Data, String> {
        let mut surface = ptr::null_mut();
        let create = (*(*self.0).vtbl).create_surface_from_dx11_native;
        check(
            "CreateSurfaceFromDX11Native",
            create(self.0, texture, &mut surface, ptr::null_mut()),
        )?;
        if surface.is_null() {
            return Err("CreateSurfaceFromDX11Native returned nothing".into());
        }
        let data = Data(surface.cast());
        let _ = ((*(*surface).vtbl).set_crop)(surface, 0, 0, width as i32, height as i32);
        Ok(data)
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        unsafe {
            let _ = ((*(*self.0).vtbl).terminate)(self.0);
            let _ = ((*(*self.0).vtbl).release)(self.0);
        }
    }
}

pub(super) struct Component(*mut AMFComponent);

impl Component {
    pub(super) unsafe fn init(&self, width: u32, height: u32) -> Result<(), String> {
        let init = (*(*self.0).vtbl).init;
        check(
            "Init",
            init(self.0, AMF_SURFACE_NV12, width as i32, height as i32),
        )
    }

    pub(super) unsafe fn set(&self, name: &str, value: Value) -> Result<(), String> {
        let wide = wide(name);
        let set = (*(*self.0).vtbl).set_property;
        check(
            name,
            set(self.0, wide.as_ptr(), AmfVariantStruct::from(value)),
        )
    }

    pub(super) unsafe fn get(&self, name: &str) -> Option<i64> {
        self.variant(name)?.as_i64()
    }

    unsafe fn variant(&self, name: &str) -> Option<AmfVariantStruct> {
        let name = wide(name);
        let mut value = AmfVariantStruct::empty();
        let get = (*(*self.0).vtbl).get_property;
        (get(self.0, name.as_ptr(), &mut value) == AMF_OK).then_some(value)
    }

    /// Bytes of a property that holds a buffer, such as the parameter sets.
    pub(super) unsafe fn bytes(&self, name: &str) -> Option<Vec<u8>> {
        // The property hands out a reference that `Data` gives back.
        let data = Data(self.variant(name)?.as_interface()?);
        data.bytes().ok()
    }

    pub(super) unsafe fn submit(&self, data: &Data) -> i32 {
        ((*(*self.0).vtbl).submit_input)(self.0, data.0)
    }

    /// Waits as long as the query timeout property says.
    pub(super) unsafe fn output(&self) -> Result<Option<Data>, String> {
        let mut data = ptr::null_mut();
        let result = ((*(*self.0).vtbl).query_output)(self.0, &mut data);
        if !data.is_null() {
            let data = Data(data);
            check("QueryOutput", result)?;
            return Ok(Some(data));
        }
        match result {
            // Drivers without timeout support report "nothing yet" as success.
            AMF_OK | AMF_REPEAT | AMF_NEED_MORE_INPUT => Ok(None),
            code => check("QueryOutput", code).map(|()| None),
        }
    }
}

impl Drop for Component {
    fn drop(&mut self) {
        unsafe {
            let _ = ((*(*self.0).vtbl).terminate)(self.0);
            let _ = ((*(*self.0).vtbl).release)(self.0);
        }
    }
}

/// A surface or an output buffer.
pub(super) struct Data(*mut AMFData);

impl Data {
    pub(super) unsafe fn set(&self, name: &str, value: Value) -> Result<(), String> {
        let wide = wide(name);
        let set = (*(*self.0).vtbl).set_property;
        check(
            name,
            set(self.0, wide.as_ptr(), AmfVariantStruct::from(value)),
        )
    }

    pub(super) unsafe fn get(&self, name: &str) -> Option<i64> {
        let name = wide(name);
        let mut value = AmfVariantStruct::empty();
        let get = (*(*self.0).vtbl).get_property;
        (get(self.0, name.as_ptr(), &mut value) == AMF_OK).then(|| value.as_i64())?
    }

    pub(super) unsafe fn set_pts(&self, pts: i64) {
        ((*(*self.0).vtbl).set_pts)(self.0, pts);
    }

    pub(super) unsafe fn pts(&self) -> i64 {
        ((*(*self.0).vtbl).get_pts)(self.0)
    }

    pub(super) unsafe fn bytes(&self) -> Result<Vec<u8>, String> {
        let mut buffer = ptr::null_mut();
        let query = (*(*self.0).vtbl).query_interface;
        check(
            "QueryInterface(AMFBuffer)",
            query(self.0, &IID_AMF_BUFFER, &mut buffer),
        )?;
        if buffer.is_null() {
            return Err("QueryInterface(AMFBuffer) returned nothing".into());
        }
        let _owner = Data(buffer.cast());
        let buffer = buffer.cast::<AMFBuffer>();
        let size = ((*(*buffer).vtbl).get_size)(buffer);
        let start = ((*(*buffer).vtbl).get_native)(buffer).cast::<u8>();
        if size == 0 || start.is_null() {
            return Err("AMF produced an empty buffer".into());
        }
        Ok(std::slice::from_raw_parts(start, size).to_vec())
    }
}

impl Drop for Data {
    fn drop(&mut self) {
        let _ = unsafe { ((*(*self.0).vtbl).release)(self.0) };
    }
}
