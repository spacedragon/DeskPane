//! Drags a synthetic file from the real Finder desktop into the transfer window.
//!
//! This moves the pointer and uses ~/Desktop, so it runs only when
//! DESKPANE_ISOLATED_DESKTOP=1 marks a disposable desktop such as a CI runner.
#[cfg(target_os = "macos")]
#[path = "support/finder_drag.rs"]
mod finder_drag;

fn main() {
    #[cfg(target_os = "macos")]
    if std::env::var("DESKPANE_ISOLATED_DESKTOP").as_deref() == Ok("1") {
        return finder_drag::run();
    }
    println!("skipped: needs DESKPANE_ISOLATED_DESKTOP=1 on a disposable macOS desktop");
}
