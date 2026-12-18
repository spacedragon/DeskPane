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
}
