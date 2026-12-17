//! Independent observations for the real-token and ConPTY tests. Never infer
//! the runner's identity from an environment variable or a Host error.
use std::sync::OnceLock;

pub fn process_session() -> u32 {
    let mut session = 0;
    let ok = unsafe {
        windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId(
            std::process::id(),
            &mut session,
        )
    };
    assert_ne!(ok, 0, "ProcessIdToSessionId failed");
    session
}

pub fn user_sid() -> &'static str {
    static SID: OnceLock<String> = OnceLock::new();
    SID.get_or_init(|| {
        let out = std::process::Command::new("whoami")
            .args(["/user", "/fo", "csv", "/nh"])
            .output()
            .expect("run whoami");
        assert!(out.status.success());
        let text = String::from_utf8_lossy(&out.stdout);
        let sid = text.trim().rsplit(',').next().unwrap().trim_matches('"');
        assert!(sid.starts_with("S-1-"), "missing user SID");
        sid.to_owned()
    })
}
