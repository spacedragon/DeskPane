// DeskPane: the upstream source predates this lint. Kept unchanged.
#![allow(mismatched_lifetime_syntaxes)]
extern crate libc;
#[cfg(feature = "wayland")]
extern crate memmap2;

#[macro_use]
pub mod dynamic;
pub mod xkb;
