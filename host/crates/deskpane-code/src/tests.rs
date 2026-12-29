use super::*;
use deskpane_protocol::code::{Reason, Token, MAX_PAYLOAD};
use Purpose::*;

fn code() -> Code {
    Code::parse("K7Q-2MX").unwrap()
}
fn key(n: u8) -> SecretKey {
    SecretKey::from_bytes(&[n; 32])
}
fn conn() -> Connection {
    Connection::new(key(1).public(), key(2).public(), Bytes([3; 32]))
}
fn entry() -> Option<Entry> {
    Some(Entry::Number("482913053".into()))
}
fn wire(m: Message) -> Message {
    Message::decode(&m.frame().unwrap()).unwrap()
}
fn begin() -> (Client, Message) {
    Client::start(conn(), code(), entry()).unwrap()
}
fn exchange(p: Purpose) -> (Host, Verified) {
    let (client, start) = begin();
    let (host, reply) = Request::parse(conn(), wire(start))
        .unwrap()
        .answer(Some((&code(), p)))
        .unwrap();
    let verified = client.check(wire(reply)).unwrap();
    assert_eq!(verified.purpose(), p);
    (host, verified)
}
fn finish(v: Verified) -> Message {
    let device = key(4);
    let proof = (v.purpose() == LongTerm).then_some(&device);
    wire(v.finish("App".into(), Kind::App, proof).unwrap())
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn numbers() {
    let vectors: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../protocol/test-vectors/directory-v1.json"
    ))
    .unwrap();
    for group in ["valid", "invalid"] {
        for value in vectors["numbers"][group].as_array().unwrap() {
            assert_eq!(
                Number::canonical(value.as_str().unwrap()).is_ok(),
                group == "valid"
            );
        }
    }
    let n = Number::parse("482 913-053").unwrap();
    assert_eq!(n.grouped(), "482 913 053");
    assert_eq!(n.digits(), "482913053");
}
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn inputs() {
    assert_eq!(*Code::parse("oI-l aB3").unwrap().grouped(), "011-AB3");
    for bad in [
        "123456",
        "o01234",
        "ABCDEF0",
        "ABCD",
        "ABCDEU",
        "ABC\tDEF",
        "ＡBCDEF",
        &"x".repeat(65),
    ] {
        assert!(Code::parse(bad).is_err())
    }
}
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn million_codes() {
    for _ in 0..1_000_000 {
        let c = Code::generate();
        assert!(c.0.iter().any(u8::is_ascii_uppercase));
        assert!(c
            .0
            .iter()
            .all(|b| b"0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(b)));
    }
}
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn both_purposes() {
    for p in [Temporary, LongTerm] {
        let (h, v) = exchange(p);
        let a = h
            .verify(wire(
                v.finish("Browser".into(), Kind::Browser, None).unwrap(),
            ))
            .unwrap();
        assert_eq!(a.purpose, p);
        assert!(a.identity == conn().client);
    }
    let (h, v) = exchange(LongTerm);
    let device = key(4);
    let a = h
        .verify(wire(
            v.finish("App".into(), Kind::App, Some(&device)).unwrap(),
        ))
        .unwrap();
    assert!(a.identity == Some(device.public()));
}
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn wrong_and_dummy_replies() {
    let mut lengths = Vec::new();
    let wrong = Code::parse("K7Q2MY").unwrap();
    for record in [
        None,
        Some((&wrong, Temporary)),
        Some((&wrong, LongTerm)),
        Some((&code(), LongTerm)),
    ] {
        let (client, start) = begin();
        let (_, reply) = Request::parse(conn(), start)
            .unwrap()
            .answer(record)
            .unwrap();
        lengths.push(reply.frame().unwrap().len());
        assert_eq!(client.check(reply).is_ok(), lengths.len() == 4);
    }
    assert!(lengths.iter().all(|n| *n == lengths[0]));
}
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn connection_fields() {
    for field in 0..4 {
        let (client, mut start) = begin();
        let mut c = conn();
        match field {
            0 => c.host = *key(5).public().as_bytes(),
            1 => c.client = Some(key(5).public()),
            2 => c.exporter.0[0] ^= 1,
            _ => {
                if let Message::CodeStart { entry, .. } = &mut start {
                    *entry = Some(Entry::Number("100000006".into()))
                }
            }
        }
        let (_, reply) = Request::parse(c, start)
            .unwrap()
            .answer(Some((&code(), Temporary)))
            .unwrap();
        assert!(client.check(reply).is_err());
    }
}
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn retry_and_purpose() {
    for p in [Temporary, LongTerm] {
        let (h, v) = exchange(p);
        let kept = h.verify(finish(v)).unwrap().keep(code());
        let (client, mut start) = Client::retry(conn(), code(), Temporary, kept.attempt()).unwrap();
        if let Message::CodeStart { entry: e, .. } = &mut start {
            *e = entry()
        }
        let r = Request::parse(conn(), wire(start)).unwrap();
        assert!(r.entry().is_none() && r.retry_key() == conn().client);
        let (_, reply) = r.answer_retry(Some(&kept)).ok().unwrap();
        assert_eq!(client.check(reply).is_ok(), p == Temporary);
    }
    let (h, v) = exchange(LongTerm);
    let kept = h.verify(finish(v)).unwrap().keep(code());
    let (_, start) = Client::retry(conn(), code(), LongTerm, kept.attempt()).unwrap();
    let mut c = conn();
    c.client = Some(key(6).public());
    assert!(matches!(
        Request::parse(c, start).unwrap().answer_retry(Some(&kept)),
        Err(Reason::RetryUnknown)
    ));
    wire(Message::CodeError {
        reason: Reason::RetryUnknown,
    });
}
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn device_proof() {
    for field in 0..6 {
        let p = if field == 0 { Temporary } else { LongTerm };
        let (h, v) = exchange(p);
        let mut c = conn();
        let mut num = Number::canonical("482913053").unwrap();
        match field {
            1 => c.host = *key(6).public().as_bytes(),
            2 => c.client = Some(key(6).public()),
            3 => c.exporter.0[1] ^= 1,
            4 => num = Number::canonical("100000006").unwrap(),
            _ => (),
        }
        let attempt = v.attempt();
        let mut m = finish(v);
        if let Message::CodeFinish { device, .. } = &mut m {
            *device = Some(Device {
                key: Bytes(*key(4).public().as_bytes()),
                signature: Bytes(
                    key(if field == 5 { 5 } else { 4 })
                        .sign(&c.context(p, Some(num), attempt, false))
                        .to_bytes(),
                ),
            })
        }
        assert!(h.verify(m).is_err());
    }
    let (_, v) = exchange(Temporary);
    assert!(v.finish("App".into(), Kind::App, Some(&key(4))).is_err());
}
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn mixed_messages() {
    let (client, _) = begin();
    let (_, start) = begin();
    let (_, reply) = Request::parse(conn(), start)
        .unwrap()
        .answer(Some((&code(), Temporary)))
        .unwrap();
    assert!(client.check(reply).is_err());
    let (h, _) = exchange(Temporary);
    let (_, v) = exchange(Temporary);
    assert!(h.verify(finish(v)).is_err());
    let (client, start) = begin();
    assert!(client.check(start).is_err());
    let (client, start) = begin();
    let (_, mut reply) = Request::parse(conn(), start)
        .unwrap()
        .answer(Some((&code(), Temporary)))
        .unwrap();
    if let Message::CodeReply { ke2 } = &mut reply {
        ke2.0[319] ^= 1
    }
    assert!(client.check(reply).is_err());
    let (_, mut start) = begin();
    if let Message::CodeStart { ke1, .. } = &mut start {
        ke1.0.fill(255)
    }
    assert!(Request::parse(conn(), start).unwrap().answer(None).is_err());
}
#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn bounds() {
    let (_, start) = begin();
    let mut frame = start.frame().unwrap();
    for i in 0..frame.len() {
        assert!(Message::decode(&frame[..i]).is_err())
    }
    frame.push(0);
    assert!(Message::decode(&frame).is_err());
    for payload in [
        r#"{"code_reply":{"ke2":"!"}}"#,
        r#"{"code_reply":{"ke2":"AA"}}"#,
        &"x".repeat(MAX_PAYLOAD + 1),
        &format!(r#"{{"code_reply":{{"ke2":"{}"}}}}"#, "A".repeat(428)),
    ] {
        let mut bytes = (payload.len() as u32).to_be_bytes().to_vec();
        bytes.extend(payload.as_bytes());
        assert!(Message::decode(&bytes).is_err());
    }
    let result = |n| Message::CodeResult {
        host_id: "host".into(),
        host_name: "name".into(),
        token: Token("a".repeat(n)),
    };
    wire(result(512));
    assert!(result(513).frame().is_err());
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn identifiers_and_domain() {
    let c = conn();
    assert!(c.ids().server == Some(c.host.as_slice()));
    assert!(c.ids().client == Some(c.client.unwrap().as_bytes().as_slice()));
    assert!(c
        .context(Temporary, None, [0; 16], false)
        .starts_with(b"\0\x0fdeskpane/code/1"));
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn reject_modified_finish() {
    let (h, v) = exchange(LongTerm);
    let mut m = finish(v);
    if let Message::CodeFinish { ke3, .. } = &mut m {
        ke3.0[0] ^= 1
    }
    assert!(h.verify(m).is_err());
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn app_requires_persistent_identity() {
    let (_, v) = exchange(LongTerm);
    assert!(v.finish("App".into(), Kind::App, None).is_err());
    let (_, v) = exchange(LongTerm);
    assert!(v.finish("App".into(), Kind::App, Some(&key(2))).is_err());
    let (h, v) = exchange(LongTerm);
    let mut stripped = finish(v);
    if let Message::CodeFinish { device, .. } = &mut stripped {
        *device = None
    }
    assert!(h.verify(wire(stripped)).is_err());

    let kept = {
        let (h, v) = exchange(LongTerm);
        h.verify(finish(v)).unwrap().keep(code())
    };
    // A restarted app has only its durable device key. Use a new exporter.
    let reconnect = || Connection::new(key(1).public(), key(4).public(), Bytes([9; 32]));
    let (client, start) = Client::retry(reconnect(), code(), LongTerm, kept.attempt()).unwrap();
    let r = Request::parse(reconnect(), wire(start)).unwrap();
    assert!(r.retry_key() == Some(key(4).public()));
    let (h, reply) = r.answer_retry(Some(&kept)).ok().unwrap();
    let v = client.check(wire(reply)).unwrap();
    let a = h
        .verify(wire(v.finish("App".into(), Kind::App, None).unwrap()))
        .unwrap();
    assert!(a.identity == Some(key(4).public()));
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn object_frames_omit_absent_fields() {
    fn decode(json: &str) -> Result<Message, deskpane_protocol::code::Invalid> {
        let mut frame = (json.len() as u32).to_be_bytes().to_vec();
        frame.extend(json.as_bytes());
        Message::decode(&frame)
    }
    let ke1 = "A".repeat(128);
    let id = "A".repeat(22);
    let ke3 = "A".repeat(86);
    let key = "A".repeat(43);
    assert!(decode(&format!(
        r#"{{"code_start":{{"version":1,"attempt":"{id}","retry":false,"ke1":"{ke1}"}}}}"#
    ))
    .is_ok());
    assert!(decode(&format!(
        r#"{{"code_finish":{{"ke3":"{ke3}","name":"[null]","kind":"app"}}}}"#
    ))
    .is_ok());
    for fields in [
        format!(r#""attempt":"{id}","retry":false,"entry":null"#),
        format!(r#""attempt":"{id}","retry":null"#),
        format!(r#""attempt":"{id}","retry":"{key}""#),
        format!(r#""attempt":"{id}""#),
        r#""retry":false"#.into(),
        r#""attempt":"AA","retry":false"#.into(),
    ] {
        assert!(decode(&format!(
            r#"{{"code_start":{{"version":1,"ke1":"{ke1}",{fields}}}}}"#
        ))
        .is_err());
    }
    assert!(decode(&format!(
        r#"{{"code_finish":{{"ke3":"{ke3}","name":"App","kind":"app","device":null}}}}"#
    ))
    .is_err());
    assert!(decode(&format!(r#"{{"code_finish":{{"ke3":"{ke3}","name":"App","kind":"app","device":["{key}","{ke3}"]}}}}"#)).is_err());
    assert!(decode(r#"{"code_error":["busy"]}"#).is_err());
    assert!(decode(r#"{"code_result":["id","host","token"]}"#).is_err());
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn same_device_distinct_attempts() {
    let (h, v) = exchange(LongTerm);
    let first = v.attempt();
    let mut kept = h.verify(finish(v)).unwrap().keep(code());
    let fresh = || Connection::new(key(1).public(), key(7).public(), Bytes([8; 32]));
    let (client, start) = Client::start(fresh(), code(), entry()).unwrap();
    let r = Request::parse(fresh(), wire(start)).unwrap();
    let second = r.attempt();
    assert_ne!(first, second);
    let (host, reply) = r.answer(Some((&code(), LongTerm))).unwrap();
    let v = client.check(reply).unwrap();
    assert_eq!(v.attempt(), second);
    let retry = |id| {
        let device = || Connection::new(key(1).public(), key(4).public(), Bytes([9; 32]));
        let (_, m) = Client::retry(device(), code(), LongTerm, id).unwrap();
        Request::parse(device(), wire(m)).unwrap()
    };
    // A lost second finish leaves the first record live.
    assert!(matches!(
        retry(second).answer_retry(Some(&kept)),
        Err(Reason::RetryUnknown)
    ));
    assert!(retry(first).answer_retry(Some(&kept)).is_ok());
    assert!(retry(first).answer(Some((&code(), LongTerm))).is_err());
    // Replace the record only after successful pairing for the same device.
    kept = host.verify(finish(v)).unwrap().keep(code());
    assert!(matches!(
        retry(first).answer_retry(Some(&kept)),
        Err(Reason::RetryUnknown)
    ));
    assert!(retry(second).answer_retry(Some(&kept)).is_ok());
    assert!(matches!(
        retry(second).answer_retry(None),
        Err(Reason::RetryUnknown)
    ));
}

#[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
#[cfg_attr(not(target_arch = "wasm32"), test)]
fn attempt_binding() {
    let (client, mut start) = begin();
    if let Message::CodeStart { attempt, .. } = &mut start {
        attempt.0[0] ^= 1
    }
    let (_, reply) = Request::parse(conn(), start)
        .unwrap()
        .answer(Some((&code(), Temporary)))
        .unwrap();
    assert!(client.check(reply).is_err());

    let (client, mut start) = Client::retry(conn(), code(), Temporary, [7; 16]).unwrap();
    if let Message::CodeStart { retry, .. } = &mut start {
        *retry = false
    }
    let (_, reply) = Request::parse(conn(), start)
        .unwrap()
        .answer(Some((&code(), Temporary)))
        .unwrap();
    assert!(client.check(reply).is_err());
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
#[ignore = "release timing smoke test on an idle host"]
fn answer_time_does_not_reveal_a_record() {
    use std::time::Instant;
    let mut elapsed = [0.; 2];
    for i in 0..400 {
        let (_, start) = begin();
        let r = Request::parse(conn(), start).unwrap();
        let c = code();
        let at = Instant::now();
        let result = r.answer((i % 2 == 1).then_some((&c, Temporary)));
        elapsed[i % 2] += at.elapsed().as_secs_f64();
        assert!(result.is_ok());
    }
    let ratio = elapsed[1] / elapsed[0];
    eprintln!("present / absent = {ratio}");
    assert!((0.9..1.1).contains(&ratio));
}

#[test]
fn reject_control_and_bidi_names() {
    for c in [
        '\n', '\u{80}', '\u{061c}', '\u{200e}', '\u{200f}', '\u{202a}', '\u{202e}', '\u{2066}',
        '\u{2069}',
    ] {
        let (_, v) = exchange(Temporary);
        let mut msg = finish(v);
        if let Message::CodeFinish { name, .. } = &mut msg {
            *name = format!("A{c}B");
        }
        assert!(msg.frame().is_err());
    }
}

#[test]
fn joiners_in_client_and_host_names() {
    let name = "A\u{200c}B\u{200d}C".to_owned();
    let (_, v) = exchange(Temporary);
    let finish = v.finish(name.clone(), Kind::App, None).unwrap();
    assert!(finish.frame().is_ok());
    let result = Message::CodeResult {
        host_name: name,
        host_id: "host".into(),
        token: Token("token".into()),
    };
    assert!(result.frame().is_ok());
}
#[test]
fn sanitize_before_client_finish() {
    let (_, v) = exchange(Temporary);
    let finish = v.finish("\u{202e}\n".into(), Kind::App, None).unwrap();
    assert!(finish.frame().is_ok());
}

#[test]
fn cleaned_host_names_fit_the_result_frame() {
    use deskpane_protocol::code::clean_name;
    for input in [
        "\n\u{202a}",
        "A\u{200c}B\u{200d}C",
        &format!("{}💻", "a".repeat(127)),
        &" ".repeat(130),
    ] {
        let name = clean_name(input);
        assert!(name.len() <= 128 && !name.trim().is_empty());
        let result = Message::CodeResult {
            host_name: name,
            host_id: "host".into(),
            token: Token("token".into()),
        };
        assert!(result.frame().is_ok());
    }
    assert_eq!(clean_name("A\u{200c}B\u{200d}C"), "A\u{200c}B\u{200d}C");
    assert_eq!(clean_name("a\u{061c}\n\u{2068}b"), "ab");
}
#[test]
fn invisible_names_get_the_fallback() {
    for name in [
        "\u{200b}\u{200c}\u{200d}\u{2060}\u{feff}",
        " \u{fe0f}\u{034f}",
        "\u{2800}\u{3164}",
    ] {
        assert_eq!(deskpane_protocol::code::clean_name(name), "DeskPane");
        let result = Message::CodeResult {
            host_name: name.into(),
            host_id: "host".into(),
            token: Token("token".into()),
        };
        assert!(result.frame().is_err());
    }
}

fn tls() -> Connection {
    Connection::tls([7; 32], Bytes([3; 32]))
}
fn pass() -> Option<Entry> {
    Some(Entry::Pass(Bytes([5; 32])))
}
/// An exchange over TLS up to the finish of the client.
fn tls_exchange(p: Purpose, kept: Option<&Kept>) -> (Host, Verified) {
    let (client, start) = match kept {
        None => Client::start(tls(), code(), pass()),
        Some(kept) => Client::retry_with(tls(), code(), LongTerm, kept.attempt(), pass()),
    }
    .unwrap();
    let request = Request::parse(tls(), wire(start)).unwrap();
    assert!(request.over_tls() && request.peer().is_none() && request.retry_key().is_none());
    // Unlike over QUIC, also a retry has to show where it comes from.
    assert!(matches!(request.entry(), Some(Entry::Pass(_))));
    assert_eq!(request.is_retry(), kept.is_some());
    let (host, reply) = match kept {
        None => request.answer(Some((&code(), p))).unwrap(),
        Some(kept) => request.answer_retry(Some(kept)).ok().unwrap(),
    };
    (host, client.check(wire(reply)).unwrap())
}

#[test]
fn tls_proves_the_device_only_with_its_signature() {
    let (h, v) = tls_exchange(LongTerm, None);
    let a = h.verify(finish(v)).unwrap();
    assert!(a.over_tls() && a.identity == Some(key(4).public()));
    // The client cannot leave it out, and the Host does not accept that.
    let (_, v) = tls_exchange(LongTerm, None);
    assert!(v.finish("App".into(), Kind::App, None).is_err());
    let (h, v) = tls_exchange(LongTerm, None);
    let mut stripped = finish(v);
    if let Message::CodeFinish { device, .. } = &mut stripped {
        *device = None;
    }
    assert_eq!(h.verify(wire(stripped)).err(), Some(Reason::Refused));
    // A signature for another connection.
    let (_, other) = exchange(LongTerm);
    let Message::CodeFinish { device: copied, .. } = finish(other) else {
        panic!()
    };
    let (h, v) = tls_exchange(LongTerm, None);
    let mut stolen = finish(v);
    if let Message::CodeFinish { device, .. } = &mut stolen {
        *device = copied;
    }
    assert_eq!(h.verify(stolen).err(), Some(Reason::Refused));
    // A temporary code proves only that the code is right.
    let (h, v) = tls_exchange(Temporary, None);
    let a = h.verify(finish(v)).unwrap();
    assert!(a.identity.is_none() && a.purpose == Temporary);
}

#[test]
fn tls_binds_certificate_exporter_and_entry() {
    let context = tls().context(LongTerm, None, [0; 16], false);
    let field = [&[0, 32][..], &[7; 32], &[0, 3], b"tls"].concat();
    assert!(context.windows(field.len()).any(|part| part == field));
    for changed in [
        Connection::tls([8; 32], Bytes([3; 32])),
        Connection::tls([7; 32], Bytes([4; 32])),
        conn(),
    ] {
        let (client, start) = Client::start(tls(), code(), pass()).unwrap();
        let request = Request::parse(changed, start).unwrap();
        let (_, reply) = request.answer(Some((&code(), LongTerm))).unwrap();
        assert!(client.check(reply).is_err());
    }
}

#[test]
fn tls_retry_needs_the_device_of_the_pairing() {
    let (h, v) = tls_exchange(LongTerm, None);
    let kept = h.verify(finish(v)).unwrap().keep(code());
    let (h, v) = tls_exchange(LongTerm, Some(&kept));
    let a = h.verify(finish(v)).unwrap();
    assert!(a.identity == Some(key(4).public()) && a.attempt == kept.attempt());
    // Another device, a missing signature and a wrong one.
    for case in 0..3 {
        let (h, v) = tls_exchange(LongTerm, Some(&kept));
        let device = key(if case == 0 { 5 } else { 4 });
        let mut message = v.finish("App".into(), Kind::App, Some(&device)).unwrap();
        if let Message::CodeFinish { device, .. } = &mut message {
            match case {
                1 => *device = None,
                2 => device.as_mut().unwrap().signature.0[0] ^= 1,
                _ => {}
            }
        }
        assert_eq!(h.verify(message).err(), Some(Reason::RetryUnknown), "{case}");
    }
    // The code comes first.
    let (h, v) = tls_exchange(LongTerm, Some(&kept));
    let mut message = finish(v);
    if let Message::CodeFinish { ke3, .. } = &mut message {
        ke3.0[0] ^= 1;
    }
    assert_eq!(h.verify(message).err(), Some(Reason::Refused));
}

#[test]
fn a_result_is_repeated_only_over_its_own_kind_of_connection() {
    let (h, v) = tls_exchange(LongTerm, None);
    let over_tls = h.verify(finish(v)).unwrap().keep(code());
    let (h, v) = exchange(LongTerm);
    let over_quic = h.verify(finish(v)).unwrap().keep(code());
    let device = Connection::new(key(1).public(), key(4).public(), Bytes([9; 32]));
    let (_, start) = Client::retry(device, code(), LongTerm, over_tls.attempt()).unwrap();
    let device = Connection::new(key(1).public(), key(4).public(), Bytes([9; 32]));
    let request = Request::parse(device, start).unwrap();
    assert_eq!(request.answer_retry(Some(&over_tls)).err(), Some(Reason::RetryUnknown));
    let (_, start) = Client::retry(tls(), code(), LongTerm, over_quic.attempt()).unwrap();
    let request = Request::parse(tls(), start).unwrap();
    assert_eq!(request.answer_retry(Some(&over_quic)).err(), Some(Reason::RetryUnknown));
}
