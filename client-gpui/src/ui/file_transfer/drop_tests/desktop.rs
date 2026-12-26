//! Drops on the remote desktop through the real controller and session window.
//! GPUI simulates the drag, the windows and full screen. No picture is shown.
use std::prelude::v1::test;

use gpui_kit::AnyWindowHandle;

use super::*;
use crate::model::state::ControlState;
use crate::model::store::{ClientPrefsData, ClientStoreData};
use crate::platform::TEST_PROFILE;

fn until(cx: &mut TestAppContext, what: &str, mut done: impl FnMut(&mut TestAppContext) -> bool) {
    for _ in 0..4000 {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("timed out: {what}");
}

/// Lets the connection run without any user action.
fn idle(cx: &mut TestAppContext) {
    for _ in 0..100 {
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn transfer_view(handle: AnyWindowHandle, cx: &mut TestAppContext) -> View {
    let root = cx
        .update(|cx| handle.update(cx, |root, _, _| root))
        .unwrap();
    let root = root.downcast::<gpui_kit::base::Root>().ok().unwrap();
    root.read_with(cx, |r, _| r.view().clone())
        .downcast()
        .ok()
        .unwrap()
}

fn click(handle: AnyWindowHandle, id: &'static str, cx: &mut TestAppContext) {
    let mut cx = VisualTestContext::from_window(handle, cx);
    cx.update(|window, cx| window.draw(cx).clear(cx));
    let at = cx.debug_bounds(id).expect(id).center();
    cx.simulate_click(at, Modifiers::none());
}

#[test]
fn a_drop_on_the_desktop_asks_in_the_window_of_the_session_host() {
    let mut a = Host::start(true);
    let mut b = Host::start_with(true, None);
    for (host, id) in [(&mut a, "a"), (&mut b, "b")] {
        host.record.host_id = id.into();
    }
    let store = ClientStoreData {
        client_id: "mac".into(),
        client_name: "mac".into(),
        hosts: vec![a.record.clone(), b.record.clone()],
    };
    let prefs = ClientPrefsData {
        skip_update_check: true,
        ..Default::default()
    };
    let profile = tempfile::tempdir().unwrap();
    TEST_PROFILE.set(Some(profile.path().to_path_buf()));
    let save = |name, json| fs::write(profile.path().join(name), json).unwrap();
    save("client_hosts.json", serde_json::to_vec(&store).unwrap());
    save("client_prefs.json", serde_json::to_vec(&prefs).unwrap());

    let local = tempfile::tempdir().unwrap();
    let files = ["window.txt", "full.txt"].map(|name| local.path().join(name));
    files.iter().for_each(|f| fs::write(f, "mine").unwrap());

    let mut app = TestAppContext::single();
    app.update(gpui_kit::init);
    // The hidden test source keeps cameras and capture cards of this computer closed.
    let ctrl = app.update(|cx| cx.new(|cx| AppController::new(Some("test".into()), None, cx)));
    ctrl.update(&mut app, |c, cx| {
        assert_eq!(c.store_data.hosts, store.hosts);
        c.select_host("b".into());
        c.open_or_focus_session_window(ControlState::Controlling, cx);
    });
    until(&mut app, "session", |cx| {
        ctrl.read_with(cx, |c, _| {
            c.session_window.is_some() && c.host_link().is_connected()
        })
    });
    // The main window shows another Host than the session.
    ctrl.update(&mut app, |c, _| c.select_host("a".into()));
    let session = ctrl.read_with(&app, |c, _| c.session_window.unwrap());

    let mut received = Vec::new();
    for (full, source) in [false, true].into_iter().zip(&files) {
        let mut cx = VisualTestContext::from_window(session, &app);
        if full {
            cx.update(|window, _| window.toggle_fullscreen());
            cx.run_until_parked();
        }
        ctrl.read_with(&app, |c, _| {
            assert_eq!(c.fullscreen_chrome.is_fullscreen, full)
        });
        for send in [false, true] {
            let mut cx = VisualTestContext::from_window(session, &app);
            cx.update(|window, cx| window.draw(cx).clear(cx));
            let size = cx.update(|window, _| window.viewport_size());
            drop_at(&mut cx, source, point(size.width * 0.5, size.height * 0.5));
            let handle = ctrl.read_with(&app, |c, _| {
                assert_eq!(c.file_transfer_windows.keys().collect::<Vec<_>>(), ["b"]);
                c.file_transfer_windows["b"]
            });
            let view = transfer_view(handle, &mut app);
            until(&mut app, "ready", |cx| {
                view.read_with(cx, |v, _| {
                    v.status == ConnectionStatus::Connected && !v.current_remote_dir.is_empty()
                })
            });
            // Connected and allowed, but not confirmed.
            idle(&mut app);
            view.read_with(&app, |v, _| {
                assert_eq!(v.host.host_id, "b");
                assert_eq!(v.dropped, std::slice::from_ref(source));
                assert!(v.transfers.is_empty());
            });
            assert_eq!(b.names(), received);
            if send {
                click(handle, "ft-drop-send", &mut app);
                until(&mut app, "upload", |cx| {
                    view.read_with(cx, |v, _| completed(v) == 1)
                });
                received.push(source.file_name().unwrap().to_string_lossy().into_owned());
                received.sort();
                let sent = b.files.path().join(source.file_name().unwrap());
                assert_eq!(fs::read_to_string(sent).unwrap(), "mine");
            } else {
                click(handle, "ft-drop-cancel", &mut app);
                idle(&mut app);
                view.read_with(&app, |v, _| {
                    assert!(v.dropped.is_empty() && v.transfers.is_empty())
                });
            }
            assert_eq!(b.names(), received);
            assert!(a.names().is_empty());
            assert_eq!(fs::read_to_string(source).unwrap(), "mine");
            app.update(|cx| handle.update(cx, |_, window, _| window.remove_window()))
                .unwrap();
            app.run_until_parked();
        }
    }
    crate::transport::client::shared_runtime().block_on(ctrl.update(&mut app, |c, _| c.shutdown()));
    TEST_PROFILE.set(None);
}
