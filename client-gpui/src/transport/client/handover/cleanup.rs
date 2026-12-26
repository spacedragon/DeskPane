//! Stop the writer after the permit has timed out, before it takes the
//! outbound lock again. The UI can replace a grant in exactly this interval.
use super::*;
use deskpane_host::clipboard_image::{ClipboardImage, EncodedImage};
use tokio::sync::oneshot;

pub(super) async fn after_timeout() {
    let mut failures = Vec::new();
    for kind in ["text", "image"] {
        for replace in [false, true] {
            let mut line = Line::new().await;
            let start = line.valve.lock().taken.len();
            assert!(line.arrives().await.is_empty());
            let marker = line.valve.lock().taken[start..].to_vec();
            let before = start + marker.len();
            let out = line.outbound();
            let (reached, paused) = oneshot::channel();
            let (resume, wait) = oneshot::channel();
            out.lock().pause_cleanup = Some((reached, wait));
            let focus = std::fs::File::options().read(true).write(true)
                .open(line.sessions._dir.path().join("clipboard-owner.focus")).unwrap();
            let focus = crate::model::clipboard_owner::hold_record(focus);
            let started = Instant::now();
            line.copies(kind, OLD).await;
            paused.await.unwrap();
            assert!(started.elapsed() >= Duration::from_millis(500));
            drop(focus);
            let body = if kind == "text" { text_copy(OLD).body } else { image_offer(OLD) };
            let old = TextGrant(out.lock().permit(&body).unwrap().grant);
            assert!(old.is_live() && out.lock().queue.is_empty());

            let mut job = None;
            let mut expected = Vec::new();
            let current = if !replace {
                old.clone()
            } else if kind == "text" {
                assert!(line.client.withdraw_clipboard_text());
                let grant = line.client.grant_clipboard_text().unwrap();
                let msg = text_copy("fresh");
                expected = encode_frame(&msg).unwrap();
                assert!(line.client.send_clipboard_text(&grant, msg));
                grant
            } else {
                turn_to(&mut line.sessions.b);
                line.begins();
                let ImageAccess::Granted(grant) = line.client.image_access() else { panic!() };
                let pixels = ClipboardImage::new(1, 1, vec![1, 2, 3, 255]).unwrap();
                let offer = EncodedImage::encode(&pixels).unwrap().offer("fresh".into(), "client".into(), None);
                expected = encode_frame(&WireMessage::v1(MessageBody::ClipboardImageOffer(offer))).unwrap();
                job = Some(line.client.share_image(&grant, "fresh".into(), "client".into(),
                    Box::new(move || Ok(pixels)), VideoQueuePressure::default()).unwrap());
                while out.lock().queue.is_empty() {
                    tokio::task::yield_now().await;
                }
                grant
            };
            assert_eq!(old.is_live(), !replace);
            assert_eq!(current.0.same_channel(&old.0), !replace);
            assert!(current.is_live());
            assert_eq!(out.lock().queue.len(), usize::from(replace));
            assert_eq!(line.valve.lock().taken.len(), before);
            resume.send(()).unwrap();
            let ids = line.arrives().await;
            let bytes = line.valve.lock().taken[before..].to_vec();
            let sent = bytes.strip_suffix(marker.as_slice()).unwrap();
            assert!(!old.is_live() && out.lock().queue.is_empty());
            let state = out.lock();
            let ready = if kind == "text" {
                state.writing_text.is_none() && state.text_withdrawn != replace
            } else {
                state.image_answers.as_ref().map(|(id, _)| id.as_str()) == replace.then_some("fresh")
            };
            let wanted = if replace { vec!["fresh"] } else { vec![] };
            if current.is_live() != replace || !ready || ids != wanted || sent != expected {
                failures.push((kind, replace, current.is_live(), ready, ids, sent.len(), expected.len()));
            }
            drop(state);
            drop(job);
        }
    }
    assert!(failures.is_empty(), "(kind, replaced, live, state correct, IDs, bytes, expected): {failures:?}");
}
