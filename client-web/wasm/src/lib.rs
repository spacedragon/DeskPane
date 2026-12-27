//! The network half of the browser client: identity, connection, wire protocol
//! and media framing. The page itself decodes, draws and handles input.
//!
//! The page only sees ordered control messages, whole video frames and audio
//! packets. A later direct media path can deliver the same without changing it.
use iroh::SecretKey;
use wasm_bindgen::prelude::*;

mod link;
mod order;
mod outbox;
mod pairing;

pub use link::{Client, Session};

/// An error for the page: `kind` is `client` or `host`, `code` is stable, and
/// `message` is what a Host said. None of them contains credentials.
fn failure(kind: &str, code: &str, message: &str) -> JsValue {
    let error = js_sys::Error::new(message);
    for (key, value) in [("kind", kind), ("code", code)] {
        let _ = js_sys::Reflect::set(&error, &key.into(), &value.into());
    }
    error.into()
}

fn refused(code: &str) -> JsValue {
    failure("client", code, code)
}

/// A new device key. It never leaves this browser.
#[wasm_bindgen]
pub fn generate_key() -> Vec<u8> {
    SecretKey::generate().to_bytes().to_vec()
}

/// Checks pasted text. Returns `[ticket, endpoint id, relay, code or undefined]`.
#[wasm_bindgen]
pub fn parse_pairing(text: &str) -> Result<js_sys::Array, JsValue> {
    let pasted = pairing::parse(text).map_err(refused)?;
    let code = pasted.code.map_or(JsValue::UNDEFINED, Into::into);
    Ok([pasted.ticket.into(), pasted.endpoint_id.into(), pasted.relay.into(), code].into_iter().collect())
}

/// Translates what a Host sent, with the catalog of the other clients. Unknown
/// text is returned unchanged.
#[wasm_bindgen]
pub fn host_message(language: &str, text: &str) -> String {
    use deskpane_i18n as tr;
    tr::apply(language);
    match text {
        "pairing_code_invalid_or_expired" => tr::pairing_code_invalid(),
        "pairing_device_limit" => tr::pairing_device_limit(),
        "pairing_save_failed" => tr::pairing_save_failed(),
        _ => tr::peer_message(text),
    }
    .to_owned()
}
