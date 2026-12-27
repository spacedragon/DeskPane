//! `web-bindgen INPUT.wasm OUTPUT_DIR`. A separately installed `wasm-bindgen`
//! would have to match the library version by hand.
fn main() {
    let mut args = std::env::args_os().skip(1);
    let (Some(input), Some(output)) = (args.next(), args.next()) else {
        eprintln!("usage: web-bindgen INPUT.wasm OUTPUT_DIR");
        std::process::exit(2);
    };
    let result = wasm_bindgen_cli_support::Bindgen::new()
        .input_path(input)
        .remove_name_section(true)
        .remove_producers_section(true)
        .web(true)
        .and_then(|b| b.typescript(false).generate(output));
    if let Err(e) = result {
        eprintln!("{e:?}");
        std::process::exit(1);
    }
}
