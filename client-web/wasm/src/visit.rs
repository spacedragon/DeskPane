//! The verified purpose chooses storage before the browser sends its final proof.
use crate::{key, link::release, refused, Client};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD as BASE64, Engine};
use deskpane_code::{Code, Number, Purpose};
use deskpane_protocol::code::{Bytes, Entry, Kind, Message, Reason, MAX_PAYLOAD};
use iroh::{endpoint::RecvStream, Endpoint, EndpointId, SecretKey, Signature};
use js_sys::{Function, Promise};
use n0_future::time::timeout;
use std::time::Duration;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

#[wasm_bindgen]
pub fn short_number(input: &str) -> Result<String, JsValue> {
    Number::parse(input)
        .map(|n| n.digits().to_owned())
        .map_err(|_| refused("number"))
}

#[wasm_bindgen]
pub fn visit_code(input: &str) -> Result<String, JsValue> {
    Code::parse(input)
        .map(|c| c.grouped().to_string())
        .map_err(|_| refused("code_format"))
}

// Only a signed put or change may supply a relay. A valid signature alone
// does not authenticate the number. The code exchange does that next.
fn verify(record: &str) -> Option<key::Key> {
    if record.len() > 512 {
        return None;
    }
    let data = BASE64.decode(record).ok()?;
    if !(130..=384).contains(&data.len())
        || &data[..22] != b"deskpane-directory-v1\0"
        || !matches!(data[22], 1 | 2)
    {
        return None;
    }
    let id = EndpointId::from_bytes(data[23..55].try_into().ok()?).ok()?;
    let (payload, signature) = data.split_at(data.len() - 64);
    let length = u16::from_be_bytes([data[63], data[64]]) as usize;
    if payload.len() != 65 + length {
        return None;
    }
    let relay = std::str::from_utf8(&payload[65..]).ok()?;
    let parsed: url::Url = relay.parse().ok()?;
    if parsed.scheme() != "https" || parsed.as_str() != relay {
        return None;
    }
    id.verify(payload, &Signature::from_bytes(signature.try_into().ok()?))
        .ok()?;
    key::route(id, relay, None).ok()
}

#[wasm_bindgen]
pub fn directory_route(record: &str) -> Result<String, JsValue> {
    let route = verify(record).ok_or_else(|| refused("unavailable"))?;
    Ok(serde_json::json!({
        "host": route.host.id.to_string(), "relay": route.relay.to_string()
    })
    .to_string())
}

fn lost<T>(_: T) -> JsValue {
    refused("connection_lost")
}

fn stored<const N: usize>(value: &str) -> Result<[u8; N], JsValue> {
    let mut bytes = [0; N];
    if BASE64.decode_slice(value, &mut bytes) != Ok(N) {
        return Err(refused("storage"));
    }
    Ok(bytes)
}

async fn read(recv: &mut RecvStream) -> Result<Message, JsValue> {
    let mut head = [0; 4];
    recv.read_exact(&mut head).await.map_err(lost)?;
    let n = u32::from_be_bytes(head) as usize;
    if !(1..=MAX_PAYLOAD).contains(&n) {
        return Err(lost(()));
    }
    let mut data = vec![0; 4 + n];
    data[..4].copy_from_slice(&head);
    recv.read_exact(&mut data[4..]).await.map_err(lost)?;
    Message::decode(&data).map_err(lost)
}

#[wasm_bindgen]
impl Client {
    pub fn visit(
        host: &str,
        relay: &str,
        name: String,
        secret: Option<String>,
        token: Option<String>,
    ) -> Result<Client, JsValue> {
        let identity = match secret {
            Some(s) => SecretKey::from_bytes(&stored(&s)?),
            None => SecretKey::generate(),
        };
        let host = host.parse().map_err(|_| refused("storage"))?;
        Ok(Self {
            identity,
            key: key::route(host, relay, None).map_err(refused)?,
            name,
            token: token.into(),
            endpoint: Default::default(),
        })
    }

    pub fn public_key(&self) -> String {
        self.identity.public().to_string()
    }

    /// The save callback must resolve before KE3 can leave.
    pub async fn exchange(
        &self,
        number: &str,
        input: &str,
        retry: Option<String>,
        save: Function,
        previous_purpose: Option<String>,
    ) -> Result<String, JsValue> {
        let retry = match (retry, previous_purpose.as_deref()) {
            (None, None) => None,
            (Some(id), Some("temporary")) => Some((id, Purpose::Temporary)),
            (Some(id), Some("paired")) => Some((id, Purpose::LongTerm)),
            _ => return Err(refused("retry_unknown")),
        };
        let code = Code::parse(input).map_err(|_| refused("code_format"))?;
        let endpoint = self.bind().await?;
        let result = timeout(
            Duration::from_secs(45),
            self.prove(&endpoint, number, code, retry, save),
        )
        .await;
        endpoint.close().await;
        result.map_err(|_| refused("host_timeout"))?
    }

    /// Close a disconnected visit without requesting a desktop.
    pub async fn end_visit(&self) -> Result<(), JsValue> {
        let (attempt, endpoint) = self.begin().await?;
        let result = self.dial(&endpoint).await;
        // A timed-out notice must never end a later visit after lock release.
        let Some(endpoint) = self.endpoint.borrow_mut().finish(attempt) else {
            return Err(refused("connection_lost"));
        };
        if let Ok(conn) = &result {
            conn.close(
                deskpane_protocol::session_key::END_CODE.into(),
                b"session ended",
            );
        }
        release(endpoint);
        result.map(drop)
    }
}

impl Client {
    async fn prove(
        &self,
        endpoint: &Endpoint,
        number: &str,
        code: Code,
        retry: Option<(String, Purpose)>,
        save: Function,
    ) -> Result<String, JsValue> {
        timeout(Duration::from_secs(10), endpoint.online())
            .await
            .map_err(|_| refused("relay_unreachable"))?;
        let conn = timeout(
            Duration::from_secs(12),
            endpoint.connect(self.key.host.clone(), b"deskpane/code/1"),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .filter(|conn| conn.remote_id() == self.key.host.id)
        .ok_or_else(|| refused("host_unreachable"))?;
        let mut export = Bytes([0; 32]);
        conn.export_keying_material(&mut export.0, deskpane_code::EXPORTER_LABEL, b"")
            .map_err(lost)?;
        let context = deskpane_code::Connection::new(conn.remote_id(), endpoint.id(), export);
        let (client, start) = match &retry {
            Some((attempt, purpose)) => {
                deskpane_code::Client::retry(context, code, *purpose, stored(attempt)?)
            }
            None => deskpane_code::Client::start(context, code, Some(Entry::Number(number.into()))),
        }
        .map_err(lost)?;
        let (mut tx, mut rx) = conn.open_bi().await.map_err(lost)?;
        tx.write_all(&start.frame().map_err(lost)?)
            .await
            .map_err(lost)?;
        let reply = match read(&mut rx).await? {
            reply @ Message::CodeReply { .. } => reply,
            Message::CodeError { reason } => {
                return Err(refused(match reason {
                    Reason::RetryUnknown if retry.is_some() => "retry_unknown",
                    Reason::Busy => "exchange_busy",
                    _ => "entry_refused",
                }))
            }
            _ => return Err(lost(())),
        };
        let verified = client.check(reply).map_err(|_| {
            refused(if retry.is_some() {
                "retry_code"
            } else {
                "wrong_code"
            })
        })?;
        let purpose = match verified.purpose() {
            Purpose::Temporary => "temporary",
            Purpose::LongTerm => "paired",
        };
        let saved = save
            .call3(
                &JsValue::NULL,
                &BASE64.encode(verified.attempt()).into(),
                &BASE64.encode(self.identity.to_bytes()).into(),
                &purpose.into(),
            )
            .map_err(|_| refused("storage"))?;
        JsFuture::from(Promise::resolve(&saved))
            .await
            .map_err(|_| refused("storage"))?;
        let finish = verified
            .finish(self.name.clone(), Kind::Browser, None)
            .map_err(lost)?;
        tx.write_all(&finish.frame().map_err(lost)?)
            .await
            .map_err(lost)?;
        match read(&mut rx).await? {
            Message::CodeResult {
                host_name, token, ..
            } => {
                self.token.replace(Some(token.0.clone()));
                Ok(serde_json::json!({"name":host_name, "token":token.0}).to_string())
            }
            Message::CodeError { reason } => Err(refused(match reason {
                Reason::CodeUsed => "code_used",
                Reason::RetryUnknown => "retry_unknown",
                // A verified retry may still be waiting for the original save.
                // Keep its identity just as for Busy before the proof.
                Reason::Busy if retry.is_some() => "exchange_busy",
                Reason::Busy if purpose == "paired" => "exchange_busy_finish",
                Reason::Busy => "finish_busy",
                // The second one is only for TLS, which no browser uses.
                Reason::Refused | Reason::DirectRequired => "finish_refused",
            })),
            _ => Err(lost(())),
        }
    }
}

#[test]
fn signed_directory_vectors() {
    let data: serde_json::Value = serde_json::from_str(include_str!(
        "../../../protocol/test-vectors/directory-v1.json"
    ))
    .unwrap();
    for row in data["records"].as_array().unwrap() {
        let valid = matches!(row["operation"].as_u64(), Some(1 | 2));
        assert_eq!(
            verify(row["record"].as_str().unwrap()).is_some(),
            valid,
            "{}",
            row["name"]
        );
    }
    for row in data["invalid_records"].as_array().unwrap() {
        assert!(
            verify(row["record"].as_str().unwrap()).is_none(),
            "{}",
            row["name"]
        );
    }
}
