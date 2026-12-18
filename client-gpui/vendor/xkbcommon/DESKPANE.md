MIT xkbcommon 0.8.0 from crates.io (rust-x-bindings/xkbcommon-rs 02e6d6c).
The crate links libxkbcommon, so a program using it does not start where the
library is missing. DeskPane's Linux executable must also start as a headless
Host, so this copy opens libxkbcommon.so.0 and libxkbcommon-x11.so.0 with
dlopen on first use instead (src/dynamic.rs). The `extern "C"` blocks in
src/xkb/ffi.rs and src/xkb/x11/ffi.rs became `dynamic_library!` blocks with the
same declarations. The two variadic functions `xkb_state_mod_names_are_active`
and `xkb_state_mod_index_are_active` cannot be forwarded and were removed;
neither this crate nor GPUI calls them. The example and its evdev dev-dependency
were dropped, and lib.rs allows a newer lint that the upstream source
raises. Regenerate with the original crate on upgrades.
