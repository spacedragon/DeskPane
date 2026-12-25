use super::{ClipboardAccess, NativeBridge};
use std::{
    io::{BufRead, BufReader, Write},
    process::{Child, ChildStdout, Command, Stdio},
};

pub(super) struct Host {
    pub(super) child: Child,
    lines: BufReader<ChildStdout>,
}

impl Host {
    pub(super) fn start() -> Self {
        assert!(deskpane_iroh::loopback_only());
        assert_eq!(
            std::env::var("DESKPANE_ISOLATED_CLIPBOARD").as_deref(),
            Ok("1")
        );
        let mut child = Command::new(std::env::var_os("DESKPANE_TEST_OWNER").unwrap())
            .env_remove("DISPLAY")
            .env("WAYLAND_DISPLAY", "wayland-host-test")
            .args(["--ignored", "isolated_quic_host", "--nocapture"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let lines = BufReader::new(child.stdout.take().unwrap());
        Self { child, lines }
    }

    pub(super) fn read(&mut self) -> String {
        loop {
            let mut line = String::new();
            assert!(self.lines.read_line(&mut line).unwrap() > 0, "Host stopped");
            if let Some(value) = line.trim_end().strip_prefix("fixture ") {
                return value.to_owned();
            }
        }
    }

    pub(super) fn command(&mut self, command: &str) -> String {
        writeln!(self.child.stdin.as_mut().unwrap(), "{command}").unwrap();
        self.read()
    }

    pub(super) fn check(&mut self, command: &str) {
        assert!(self.command(command) == "ok");
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.wait();
        NativeBridge::clipboard_set_access(ClipboardAccess::Off);
    }
}
