use deskpane_gpui::bridge::NativeBridge;
use std::{env, process::Command};

/// Choose the board before either Rust or Foundation can read the environment.
pub fn in_child(test: &str) -> Option<String> {
    NativeBridge::isolate_test_process();
    const CHILD: &str = "DESKPANE_TEST_BOARD_CHILD";
    if env::var_os(CHILD).is_some() {
        assert!(
            NativeBridge::clipboard_supported(),
            "missing or invalid private board"
        );
        return Some(env::var("DESKPANE_PASTEBOARD").unwrap());
    }
    let output = Command::new(env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env(CHILD, "1")
        .env(
            "DESKPANE_PASTEBOARD",
            format!("com.deskpane.test.{}", uuid::Uuid::new_v4()),
        )
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success() && text.contains("1 passed"),
        "{text}"
    );
    None
}
