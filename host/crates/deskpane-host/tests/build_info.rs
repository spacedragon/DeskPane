//! The details that the build script puts behind the version.

#[path = "../build_info.rs"]
mod build_info;

use build_info::{Info, git};
use std::{fs, path::Path};

fn repository(root: &Path) {
    fs::create_dir_all(root.join("host/crates")).unwrap();
    fs::write(root.join("host/crates/main.rs"), "one").unwrap();
    fs::write(root.join("README.md"), "one").unwrap();
    for args in [
        &["init", "-q"][..],
        &["add", "."],
        &[
            "-c", "user.name=Test", "-c", "user.email=test@example.invalid",
            "-c", "commit.gpgsign=false", "commit", "-q", "-m", "one",
        ],
    ] {
        git(root, args).unwrap();
    }
}

#[test]
fn a_local_build_names_its_commit_and_changes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    repository(root);
    let clean = Info::collect(root, None, Some(" ")).unwrap();
    let head = git(root, &["rev-parse", "HEAD"]).unwrap();
    assert_eq!(clean.commit.as_deref(), Some(&head[..7]));
    assert!(clean.committed.unwrap() > 1_700_000_000);
    assert!(clean.released.is_none() && !clean.modified);
    assert_eq!(clean.version("1.2.3"), format!("1.2.3 ({})", &head[..7]));

    // Only what is built counts.
    fs::write(root.join("README.md"), "two").unwrap();
    assert!(!Info::collect(root, None, None).unwrap().modified);
    fs::write(root.join("host/crates/new.rs"), "new").unwrap();
    let changed = Info::collect(root, None, None).unwrap();
    assert_eq!(changed.version("1.2.3"), format!("1.2.3 ({}, modified)", &head[..7]));
    // A release job may leave files behind.
    assert!(!Info::collect(root, None, Some("1766132343")).unwrap().modified);
}

#[test]
fn a_source_archive_builds_without_git() {
    let dir = tempfile::tempdir().unwrap();
    let unknown = Info::collect(dir.path(), None, None).unwrap();
    assert_eq!(unknown, Info::default());
    assert_eq!(unknown.version("1.2.3"), "1.2.3 (unknown)");
    // Not even when it was unpacked inside another repository.
    repository(dir.path());
    let inner = dir.path().join("DeskPane-1.2.3");
    fs::create_dir(&inner).unwrap();
    assert_eq!(Info::collect(&inner, None, None).unwrap(), Info::default());
}

#[test]
fn a_release_is_described_by_its_inputs_alone() {
    let hash = "7EEF636aa11bb22cc33dd44ee55ff66778899aab";
    let here = Info::collect(Path::new(env!("CARGO_MANIFEST_DIR")), Some(hash), Some("1766132343"));
    let nowhere = Info::collect(Path::new("/missing"), Some(hash), Some("1766132343"));
    assert_eq!(here, nowhere);
    let info = here.unwrap();
    assert_eq!(info.version("1.2.3-beta.1"), "1.2.3-beta.1 (7eef636)");
    assert_eq!((info.released, info.committed, info.modified), (Some(1_766_132_343), None, false));
    for (commit, time) in [("main", None), ("7eef63", None), ("", Some("today")), ("", Some("12"))] {
        assert!(Info::collect(Path::new("/missing"), Some(commit), time).is_err());
    }
}

#[test]
fn the_program_keeps_the_plain_version_first() {
    let full = deskpane_host::FULL_VERSION;
    assert_eq!(full.split(' ').next(), Some(deskpane_host::VERSION));
    assert!(!deskpane_host::VERSION.contains(['(', ' ']));
    assert!(full.ends_with(')'));
}
