mod build_info;

use std::env;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=deskpane-host.exe.manifest");
    println!("cargo:rerun-if-env-changed=CARGO_CFG_TARGET_OS");
    println!("cargo:rerun-if-env-changed=CARGO_CFG_TARGET_ENV");

    // Bake the port into the executable. A service must never inherit a
    // user-controlled runtime override that differs from its firewall rule.
    println!("cargo:rerun-if-env-changed=DESKPANE_SERVICE_PORT");
    let port = match env::var("DESKPANE_SERVICE_PORT") {
        Err(env::VarError::NotPresent) => 39450,
        value => value
            .ok()
            .and_then(|s| s.parse::<u16>().ok())
            .filter(|&n| n >= 1024)
            .expect("DESKPANE_SERVICE_PORT must be an integer from 1024 to 65535"),
    };
    println!("cargo:rustc-env=DESKPANE_SERVICE_PORT={port}");

    // Release builds take the version from the tag, other builds from Cargo.toml.
    println!("cargo:rerun-if-env-changed=DESKPANE_VERSION");
    let version = env::var("DESKPANE_VERSION")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| env::var("CARGO_PKG_VERSION").expect("CARGO_PKG_VERSION is set"));
    println!("cargo:rustc-env=DESKPANE_VERSION={version}");
    describe_build(&version);

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let target_env = env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();

    if target_os == "windows" && target_env == "msvc" {
        let manifest_dir =
            env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set by Cargo");
        let manifest_path = PathBuf::from(manifest_dir).join("deskpane-host.exe.manifest");
        let manifest_str = manifest_path
            .to_str()
            .expect("manifest path must be valid UTF-8");

        // The single Windows program `deskpane.exe` is the application in
        // client-gpui. This is the console Host for development.
        let bin = "deskpane-host";
        println!("cargo:rustc-link-arg-bin={bin}=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg-bin={bin}=/MANIFESTUAC:NO");
        println!("cargo:rustc-link-arg-bin={bin}=/MANIFESTINPUT:{manifest_str}");
    }

    if target_os == "macos" {
        let manifest_dir =
            env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR must be set by Cargo");
        let source = PathBuf::from(manifest_dir).join("src/macos/capture.m");
        println!("cargo:rerun-if-changed={}", source.display());
        cc::Build::new()
            .file(source)
            .flag("-fobjc-arc")
            .flag("-mmacosx-version-min=13.0")
            .compile("deskpane_capture");
        for framework in [
            "ScreenCaptureKit",
            "VideoToolbox",
            "CoreMedia",
            "CoreVideo",
            "CoreGraphics",
            "CoreAudio",
            "AudioToolbox",
            "ApplicationServices",
            "Foundation",
            "AppKit",
        ] {
            println!("cargo:rustc-link-lib=framework={framework}");
        }
    }
}

fn describe_build(version: &str) {
    let variable = |name: &str| {
        println!("cargo:rerun-if-env-changed={name}");
        env::var(name).ok()
    };
    let (commit, release) = (variable("DESKPANE_COMMIT"), variable("DESKPANE_RELEASE_TIME"));
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("set by Cargo"));
    let root = manifest.join("../../..");
    let info = build_info::Info::collect(&root, commit.as_deref(), release.as_deref())
        .unwrap_or_else(|error| panic!("{error}"));
    // This script runs again after a commit or an edit, which is quick. Only
    // a different result compiles this crate and the programs again, never
    // their dependencies. Cargo treats a missing path as always changed.
    let mut watched: Vec<PathBuf> = vec![manifest.join("build.rs"), manifest.join("build_info.rs")];
    if commit.is_none_or(|c| c.trim().is_empty()) && info.commit.is_some() {
        watched.extend(build_info::SOURCES.iter().map(|path| root.join(path)));
        for name in ["HEAD", "logs/HEAD"] {
            let path = ["rev-parse", "--path-format=absolute", "--git-path", name];
            watched.extend(build_info::git(&root, &path).map(PathBuf::from));
        }
    }
    for path in watched.into_iter().filter(|path| path.exists()) {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    let number = |value: Option<i64>| value.map(|n| n.to_string()).unwrap_or_default();
    println!("cargo:rustc-env=DESKPANE_FULL_VERSION={}", info.version(version));
    println!("cargo:rustc-env=DESKPANE_RELEASED={}", number(info.released));
    println!("cargo:rustc-env=DESKPANE_COMMITTED={}", number(info.committed));
    println!("cargo:rustc-env=DESKPANE_MODIFIED={}", info.modified);
}
