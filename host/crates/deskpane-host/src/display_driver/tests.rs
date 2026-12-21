use super::*;

const TEMPLATE: &str = "<?xml version='1.0' encoding='utf-8'?>\n<vdd_settings>\n    <monitors>\n        <count>3</count>\n    </monitors>\n    <global>\n        <g_refresh_rate>60</g_refresh_rate>\n    </global>\n    <resolutions>\n        <resolution>\n            <width>800</width>\n            <height>600</height>\n            <refresh_rate>60</refresh_rate>\n        </resolution>\n    </resolutions>\n    <logging>\n        <logging>false</logging>\n    </logging>\n</vdd_settings>\n";

fn files() -> Vec<(String, Vec<u8>)> {
    // Synthetic contents whose digests replace the pinned ones below.
    vec![("a.inf".into(), b"inf".to_vec()), ("a.cat".into(), b"cat".to_vec())]
}

fn release() -> Release {
    let digests: &'static [(&'static str, &'static str)] = Box::leak(
        files()
            .into_iter()
            .map(|(n, b)| (&*Box::leak(n.into_boxed_str()), &*Box::leak(sha256_hex(&b).into_boxed_str())))
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );
    Release { files: digests, archive_size: 3, archive_sha256: Box::leak(sha256_hex(b"zip").into_boxed_str()), ..PINNED }
}

#[test]
fn the_pinned_release_is_complete_and_from_the_official_source() {
    assert!(PINNED.url.starts_with("https://github.com/VirtualDrivers/Virtual-Display-Driver/releases/download/"));
    assert!(PINNED.url.ends_with(PINNED.archive_name));
    assert!(PINNED.url.contains(&format!("/{}/", PINNED.tag)));
    assert_eq!(PINNED.archive_sha256.len(), 64);
    assert_eq!(PINNED.signer_thumbprint.len(), 40);
    assert!(PINNED.files.iter().any(|(n, _)| *n == PINNED.inf));
    for (_, digest) in PINNED.files {
        assert_eq!(digest.len(), 64);
        assert!(digest.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }
}

#[test]
fn a_damaged_or_different_archive_is_rejected() {
    let r = release();
    assert_eq!(verify_archive(&r, b"zip"), Ok(()));
    assert_eq!(verify_archive(&r, b"zap"), Err(Outcome::ChecksumMismatch));
    assert_eq!(verify_archive(&r, b"zi"), Err(Outcome::ChecksumMismatch));
    assert_eq!(verify_archive(&r, b""), Err(Outcome::ChecksumMismatch));
    assert_eq!(verify_archive(&PINNED, b"zip"), Err(Outcome::ChecksumMismatch));
}

#[test]
fn extracted_files_must_match_exactly() {
    let r = release();
    assert_eq!(verify_files(&r, &files()), Ok(()));
    let mut changed = files();
    changed[0].1.push(b'!');
    assert_eq!(verify_files(&r, &changed), Err(Outcome::ChecksumMismatch));
    let mut extra = files();
    extra.push(("evil.dll".into(), b"x".to_vec()));
    assert_eq!(verify_files(&r, &extra), Err(Outcome::ChecksumMismatch));
    let missing = files()[..1].to_vec();
    assert_eq!(verify_files(&r, &missing), Err(Outcome::ChecksumMismatch));
    let doubled = vec![files()[0].clone(), files()[0].clone()];
    assert_eq!(verify_files(&r, &doubled), Err(Outcome::ChecksumMismatch));
    let mut renamed = files();
    renamed[1].0 = "A.CAT".into();
    assert_eq!(verify_files(&r, &renamed), Ok(()));
}

/// Set `DESKPANE_VDD_ARCHIVE` to a downloaded copy of the pinned archive.
#[test]
#[ignore = "needs the downloaded archive"]
fn the_downloaded_archive_matches_the_pin() {
    let path = std::env::var("DESKPANE_VDD_ARCHIVE").expect("DESKPANE_VDD_ARCHIVE");
    let bytes = std::fs::read(path).unwrap();
    verify_archive(&PINNED, &bytes).unwrap();
}

#[test]
fn outcomes_survive_the_exit_code() {
    for o in [
        Outcome::Installed,
        Outcome::AlreadyInstalled,
        Outcome::Cancelled,
        Outcome::DownloadFailed,
        Outcome::ChecksumMismatch,
        Outcome::SignatureInvalid,
        Outcome::UnexpectedPublisher,
        Outcome::ForeignDriver,
        Outcome::ServiceRequired,
        Outcome::DriverRejected,
        Outcome::DeviceFailed,
        Outcome::RestartRequired,
        Outcome::Failed,
        Outcome::Incompatible,
        Outcome::UnsupportedArm64,
        Outcome::UnsupportedArchitecture,
        Outcome::ArchitectureUnknown,
    ] {
        assert_eq!(Outcome::from_code(o.code()), o);
    }
    // Exit 1 is how a helper reports an error of its own.
    assert_eq!(Outcome::from_code(1), Outcome::Failed);
    assert!(Outcome::ChecksumMismatch.retryable());
    assert!(Outcome::Cancelled.retryable());
    assert!(!Outcome::ForeignDriver.retryable());
}

#[test]
fn a_new_configuration_has_one_display_and_the_reference_modes() {
    let xml = render_config(TEMPLATE).unwrap();
    assert!(xml.starts_with("<?xml version='1.0' encoding='utf-8'?>\n<!-- Managed by DeskPane."));
    assert!(xml.contains("<count>1</count>"));
    assert!(!xml.contains("<count>3</count>"));
    assert!(!xml.contains("<width>800</width>"));
    for rate in [60, 100, 120] {
        assert!(xml.contains(&format!("<g_refresh_rate>{rate}</g_refresh_rate>")));
    }
    for (w, h) in [(1920, 1080), (2560, 1440), (3440, 1440), (3840, 2160)] {
        assert!(xml.contains(&format!("<width>{w}</width>\n            <height>{h}</height>")));
    }
    // Everything else is the template's.
    assert!(xml.contains("<logging>false</logging>"));
    assert!(render_config("<vdd_settings></vdd_settings>").is_err());
    let twice = TEMPLATE.replace("</vdd_settings>", "<resolutions></resolutions></vdd_settings>");
    assert!(render_config(&twice).is_err());
}

#[test]
fn modes_are_added_once_and_only_to_a_managed_file() {
    let xml = render_config(TEMPLATE).unwrap();
    let mode = DisplayMode::new(2560, 1080, 200);
    let added = add_mode(&xml, mode).unwrap().unwrap();
    assert!(added.contains("<refresh_rate>200</refresh_rate>"));
    assert!(added.trim_end().ends_with("</vdd_settings>"));
    assert_eq!(added.matches("<resolutions>").count(), 1);
    assert_eq!(add_mode(&added, mode).unwrap(), None);
    assert!(add_mode(TEMPLATE, mode).is_err());
    assert!(add_mode(&xml, DisplayMode::new(1, 1, 1)).is_err());
}

#[test]
fn ownership_records_reject_unknown_fields() {
    let own = Ownership {
        instance_id: r"ROOT\MTTVDD\0000".into(),
        driver_version: PINNED.driver_version.into(),
        config: None,
        shared: false,
        token: None,
    };
    let json = serde_json::to_string(&own).unwrap();
    // Records of the first version still read, sharing is off by default.
    assert!(!json.contains("shared"));
    let shared = Ownership { shared: true, ..own.clone() };
    let text = serde_json::to_string(&shared).unwrap();
    assert_eq!(serde_json::from_str::<Ownership>(&text).unwrap(), shared);
    assert_eq!(serde_json::from_str::<Ownership>(&json).unwrap(), own);
    assert!(serde_json::from_str::<Ownership>(&json.replace('}', ",\"x\":1}")).is_err());
}

#[test]
fn the_monitor_count_of_another_configuration_is_read_without_guessing() {
    assert_eq!(monitor_count(install::sim::TEMPLATE).unwrap(), Some(1));
    assert_eq!(monitor_count("<vdd_settings><monitors>\n <count> 3 </count>\n</monitors></vdd_settings>").unwrap(), Some(3));
    assert_eq!(monitor_count("<vdd_settings><gpu/></vdd_settings>").unwrap(), None);
    assert!(monitor_count("<monitors><count>two</count></monitors>").is_err());
    assert!(monitor_count("<monitors><count>2").is_err());
}

#[test]
fn only_x64_windows_gets_the_driver_and_an_unknown_architecture_never_does() {
    assert_eq!(platform_support(Ok(MACHINE_X64)), Ok(()));
    assert_eq!(platform_support(Ok(MACHINE_ARM64)), Err(Outcome::UnsupportedArm64));
    // IMAGE_FILE_MACHINE_I386.
    assert_eq!(platform_support(Ok(0x014c)), Err(Outcome::UnsupportedArchitecture));
    assert_eq!(platform_support(Err("IsWow64Process2 failed".into())), Err(Outcome::ArchitectureUnknown));
    for o in [Outcome::UnsupportedArm64, Outcome::UnsupportedArchitecture, Outcome::ArchitectureUnknown] {
        assert!(!o.retryable(), "{o:?}");
        assert!(!o.succeeded(), "{o:?}");
    }
}

/// Reads the architecture of this computer. Changes nothing.
#[cfg(windows)]
#[test]
fn the_architecture_of_windows_itself_is_read() {
    let native = super::windows::native_machine().expect("IsWow64Process2");
    assert!([MACHINE_X64, MACHINE_ARM64].contains(&native), "{native:#x}");
    if cfg!(target_arch = "x86_64") && native == MACHINE_X64 {
        assert_eq!(super::windows::platform(), Ok(()));
    }
}
