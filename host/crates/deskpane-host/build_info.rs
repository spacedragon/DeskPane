//! Which commit a program was built from and when it was released. Display
//! only: versions are compared, sent and stored without it.
//!
//! The release workflow passes `DESKPANE_COMMIT` and `DESKPANE_RELEASE_TIME`
//! (Unix seconds), so that the same inputs give the same program. Otherwise
//! Git is asked, and a source archive without it still builds.

use std::{path::Path, process::Command};

/// What ends up in the program, seen from the repository root.
pub const SOURCES: &[&str] = &[
    "host/crates",
    "host/Cargo.toml",
    "host/Cargo.lock",
    "client-gpui/src",
    "client-gpui/vendor",
    "client-gpui/Cargo.toml",
    "client-gpui/Cargo.lock",
    "client-gpui/swift-bridge/Sources",
    "client-macos/Sources/DeskPaneCore",
    "third_party/noq",
];

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Info {
    /// Seven digits.
    pub commit: Option<String>,
    pub committed: Option<i64>,
    pub released: Option<i64>,
    pub modified: bool,
}

impl Info {
    /// Values of the environment first. A wrong one must not go unnoticed.
    pub fn collect(root: &Path, commit: Option<&str>, release: Option<&str>) -> Result<Self, String> {
        let set = |value: Option<&str>| value.map(str::trim).filter(|v| !v.is_empty()).map(str::to_owned);
        let released = set(release)
            .map(|time| {
                time.parse::<i64>()
                    .ok()
                    .filter(|t| (1_500_000_000..10_000_000_000).contains(t))
                    .ok_or(format!("DESKPANE_RELEASE_TIME must be Unix seconds, not {time:?}"))
            })
            .transpose()?;
        if let Some(commit) = set(commit) {
            let valid = (7..=64).contains(&commit.len()) && commit.bytes().all(|b| b.is_ascii_hexdigit());
            if !valid {
                return Err(format!("DESKPANE_COMMIT must be a commit hash, not {commit:?}"));
            }
            return Ok(Self {
                commit: Some(commit[..7].to_ascii_lowercase()),
                released,
                ..Self::default()
            });
        }
        let mut info = Self { released, ..Self::from_git(root).unwrap_or_default() };
        // Files that a release job creates are no changes of the source.
        info.modified &= released.is_none();
        Ok(info)
    }

    fn from_git(root: &Path) -> Option<Self> {
        // An unpacked archive can lie inside some other repository.
        let top = git(root, &["rev-parse", "--show-toplevel"])?;
        if Path::new(&top).canonicalize().ok()? != root.canonicalize().ok()? {
            return None;
        }
        let head = git(root, &["show", "-s", "--format=%H %ct", "HEAD"])?;
        let (hash, time) = head.split_once(' ')?;
        let mut status = vec!["status", "--porcelain", "--"];
        status.extend(SOURCES);
        Some(Self {
            commit: Some(hash.get(..7)?.to_owned()),
            committed: time.parse().ok(),
            released: None,
            modified: git(root, &status).is_none_or(|changes| !changes.is_empty()),
        })
    }

    /// `1.2.3 (7eef636)`, for people. The version always comes first and ends
    /// at the space.
    pub fn version(&self, version: &str) -> String {
        let commit = self.commit.as_deref().unwrap_or("unknown");
        let modified = if self.modified { ", modified" } else { "" };
        format!("{version} ({commit}{modified})")
    }
}

pub fn git(root: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        // Reading the status must not write to the repository.
        .arg("--no-optional-locks")
        .args(args)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}
