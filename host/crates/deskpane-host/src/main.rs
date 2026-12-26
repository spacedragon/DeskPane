fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(target_os = "linux")]
    deskpane_host::cli::dispatch_portal_encoder();
    deskpane_host::cli::run(std::env::args_os())
}
