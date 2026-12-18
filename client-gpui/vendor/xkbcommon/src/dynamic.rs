//! DeskPane modification: libxkbcommon is opened with `dlopen` on first use
//! instead of being linked.
//!
//! A program that links libxkbcommon does not start on a computer without it,
//! even when it would never open a window. DeskPane's single Linux executable
//! must also run as a headless Host, so the keyboard library is loaded only
//! when a window system needs it. Each function is resolved on its first call,
//! like lazy binding, so a library without a newer symbol still works for the
//! functions it has. A missing library or symbol panics with its name; check
//! [`available`] before starting a user interface.

use std::ffi::{c_void, CStr};
use std::sync::OnceLock;

pub struct Library {
    soname: &'static CStr,
    handle: OnceLock<usize>,
}

pub static XKBCOMMON: Library = Library::new(c"libxkbcommon.so.0");
pub static XKBCOMMON_X11: Library = Library::new(c"libxkbcommon-x11.so.0");

impl Library {
    const fn new(soname: &'static CStr) -> Self {
        Self {
            soname,
            handle: OnceLock::new(),
        }
    }

    fn handle(&self) -> usize {
        *self.handle.get_or_init(|| {
            // SAFETY: the name is a valid C string. The handle is never closed.
            unsafe { libc::dlopen(self.soname.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) as usize }
        })
    }

    /// Whether the library can be opened.
    pub fn available(&self) -> bool {
        self.handle() != 0
    }

    #[doc(hidden)]
    pub fn symbol(&self, name: &CStr) -> *mut c_void {
        let handle = self.handle();
        if handle == 0 {
            panic!("{} could not be loaded", self.soname.to_string_lossy());
        }
        // SAFETY: the handle came from dlopen and the name is a valid C string.
        let symbol = unsafe { libc::dlsym(handle as *mut c_void, name.as_ptr()) };
        if symbol.is_null() {
            panic!(
                "{} has no {}",
                self.soname.to_string_lossy(),
                name.to_string_lossy()
            );
        }
        symbol
    }
}

/// Whether libxkbcommon can be opened.
pub fn available() -> bool {
    XKBCOMMON.available()
}

/// Declares functions of a library loaded at run time, with the syntax of an
/// `extern "C"` block.
macro_rules! dynamic_library {
    (
        library = $library:ident;
        $(
            $(#[$meta:meta])*
            pub fn $name:ident ( $( $arg:ident : $ty:ty ),* $(,)? ) $( -> $ret:ty )? ;
        )*
    ) => {
        $(
            $(#[$meta])*
            #[allow(clippy::missing_safety_doc)]
            pub unsafe fn $name( $( $arg : $ty ),* ) $( -> $ret )? {
                use std::sync::atomic::{AtomicPtr, Ordering};
                static SYMBOL: AtomicPtr<std::ffi::c_void> = AtomicPtr::new(std::ptr::null_mut());
                let mut symbol = SYMBOL.load(Ordering::Relaxed);
                if symbol.is_null() {
                    symbol = $crate::dynamic::$library.symbol(
                        // SAFETY: the literal ends with its only NUL.
                        unsafe {
                            std::ffi::CStr::from_bytes_with_nul_unchecked(
                                concat!(stringify!($name), "\0").as_bytes(),
                            )
                        },
                    );
                    SYMBOL.store(symbol, Ordering::Relaxed);
                }
                // SAFETY: the declaration matches the C prototype of the symbol.
                let function: unsafe extern "C" fn( $( $ty ),* ) $( -> $ret )? =
                    unsafe { std::mem::transmute(symbol) };
                unsafe { function( $( $arg ),* ) }
            }
        )*
    };
}
