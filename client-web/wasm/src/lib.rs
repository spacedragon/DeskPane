//! The network half of the browser client: connection, credentials, wire protocol
//! and media framing. The page itself decodes, draws and handles input.
//!
//! The page only sees ordered control messages, whole video frames and audio
//! packets. A later direct media path can deliver the same without changing it.
use wasm_bindgen::prelude::*;

mod attempt;
mod key;
mod link;
mod order;
mod outbox;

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

/// Throws the reason if this is not a usable session key.
#[wasm_bindgen]
pub fn check_key(text: &str) -> Result<(), JsValue> {
    key::parse(text).map(drop).map_err(refused)
}

/// Translates what a Host sent, with the catalog of the other clients. Unknown
/// text is returned unchanged.
#[wasm_bindgen]
pub fn host_message(language: &str, text: &str) -> String {
    use deskpane_i18n as tr;
    tr::apply(language);
    tr::peer_message(text).to_owned()
}
