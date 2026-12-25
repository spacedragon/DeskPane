use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rustc-check-cfg=cfg(deskpane_isolated_tests)");
    // Only macOS uses the Swift bridge.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let manifest_dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let swift_pkg_dir = manifest_dir.join("swift-bridge");
    let swift_src = swift_pkg_dir.join("Sources/DeskPaneMacBridge/MacBridge.swift");
    let swift_pkg = swift_pkg_dir.join("Package.swift");
    let core_dir = manifest_dir.join("../client-macos/Sources/DeskPaneCore");

    println!("cargo:rerun-if-changed={}", swift_src.display());
    println!("cargo:rerun-if-changed={}", swift_pkg.display());
    println!("cargo:rerun-if-changed={}", core_dir.display());

    println!("cargo:rerun-if-env-changed=DESKPANE_BUILD_ISOLATED_TESTS");
    let isolated = std::env::var("DESKPANE_BUILD_ISOLATED_TESTS").as_deref() == Ok("1");
    let mut swift = Command::new("swift");
    swift.args(["build", "-c", "release", "--arch", "arm64"]);
    let release_dir = if isolated {
        // Never replace the app's Swift library with the guarded test build.
        let scratch = PathBuf::from(std::env::var_os("OUT_DIR").unwrap()).join("isolated-swift");
        swift
            .arg("--scratch-path")
            .arg(&scratch)
            .args(["-Xswiftc", "-DDESKPANE_ISOLATED_TESTS"]);
        println!("cargo:rustc-cfg=deskpane_isolated_tests");
        scratch.join("release")
    } else {
        swift_pkg_dir.join(".build/release")
    };
    // SwiftPM performs its own incremental check, including DeskPaneCore changes.
    {
        let status = swift
            .current_dir(&swift_pkg_dir)
            .status()
            .expect("failed to invoke `swift build -c release --arch arm64`");
        assert!(
            status.success(),
            "Swift DeskPaneMacBridge build failed with status: {status}"
        );
    }

    println!("cargo:rustc-link-search=native={}", release_dir.display());
    println!("cargo:rustc-link-lib=dylib=DeskPaneMacBridge");
    if !isolated {
        println!("cargo:rustc-link-arg=-Wl,-rpath,@executable_path/../Frameworks");
        println!("cargo:rustc-link-arg=-Wl,-rpath,@executable_path");
    }
    println!("cargo:rustc-link-arg=-Wl,-rpath,{}", release_dir.display());
}
