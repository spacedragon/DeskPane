#![cfg(target_os = "linux")]

use std::process::Command;

#[test]
fn both_host_entry_points_work_without_a_display() {
    let dir = tempfile::tempdir().unwrap();
    let app = env!("CARGO_BIN_EXE_deskpane-gpui");
    let legacy = dir.path().join("deskpane-host");
    std::os::unix::fs::symlink(app, &legacy).unwrap();
    let capabilities = |command: &mut Command| {
        let output = command
            .env_clear()
            .env("HOME", dir.path())
            .arg("capabilities")
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(json["displays"], serde_json::json!([]));
        json
    };
    assert_eq!(
        capabilities(Command::new(app).arg("--host")),
        capabilities(&mut Command::new(legacy))
    );
}
