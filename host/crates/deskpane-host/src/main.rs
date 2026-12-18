fn main() -> Result<(), Box<dyn std::error::Error>> {
    deskpane_host::cli::run(std::env::args_os())
}
