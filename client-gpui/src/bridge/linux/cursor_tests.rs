//! Use a private X server with XFixes, no window manager and no other clients.
//! DESKPANE_ISOLATED_X11=1 cargo test --lib isolated_x11_focus -- --ignored
use super::NativeBridge;
use gpui::{
    AppContext, Context, InteractiveElement, IntoElement, QuitMode, Render, Styled, Window,
    WindowOptions, div,
};
use std::{cell::Cell, rc::Rc, time::Duration};
use x11rb::{
    connection::Connection,
    protocol::{xfixes::ConnectionExt as _, xproto::*},
};

#[derive(Default)]
struct Events {
    active: Cell<bool>,
    moves: Cell<usize>,
    hides: Cell<usize>,
}

struct Video {
    bridge: NativeBridge,
    events: Rc<Events>,
}

impl Render for Video {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .on_mouse_move(cx.listener(|this, _, _, _| {
                this.events.moves.set(this.events.moves.get() + 1);
            }))
    }
}

#[test]
#[ignore = "moves the pointer and keyboard focus on a private X server"]
fn isolated_x11_focus() {
    assert_eq!(std::env::var("DESKPANE_ISOLATED_X11").as_deref(), Ok("1"));
    assert!(std::env::var_os("WAYLAND_DISPLAY").is_none());
    let (x, screen) = x11rb::connect(None).unwrap();
    x.xfixes_query_version(4, 0).unwrap().reply().unwrap();
    let screen = &x.setup().roots[screen];
    let root = screen.root;
    let (mx, my) = (
        (screen.width_in_pixels / 2) as i16,
        (screen.height_in_pixels / 2) as i16,
    );
    let other = x.generate_id().unwrap();
    x.create_window(
        0,
        other,
        root,
        0,
        0,
        16,
        16,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &Default::default(),
    )
    .unwrap();
    x.map_window(other).unwrap();
    x.flush().unwrap();

    gpui_kit::application()
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx| {
            let events = Rc::new(Events::default());
            let observed = events.clone();
            let opening = cx.open_window(WindowOptions::default(), move |window, cx| {
                cx.new(|cx: &mut Context<Video>| {
                    cx.observe_window_activation(window, |this, window, _| {
                        let active = window.is_window_active();
                        let e = &this.events;
                        // As in the session controller, hide once on activation when the
                        // pointer already hit the video. Motion must not have to retry.
                        if active && !e.active.get() && e.moves.get() > 0 {
                            this.bridge.set_cursor_hidden(true, 0);
                            e.hides.set(e.hides.get() + 1);
                        } else if !active {
                            e.moves.set(0);
                        }
                        e.active.set(active);
                    })
                    .detach();
                    Video {
                        bridge: NativeBridge::decode_only().0,
                        events: observed,
                    }
                })
            });
            cx.spawn(async move |cx| {
                let window = opening.await.unwrap();
                let focus = |id| {
                    x.set_input_focus(InputFocus::PARENT, id, x11rb::CURRENT_TIME)
                        .unwrap()
                        .check()
                        .unwrap()
                };
                let motion = |dx| {
                    x.warp_pointer(0u32, root, 0, 0, 0, 0, mx + dx, my)
                        .unwrap()
                        .check()
                        .unwrap()
                };
                let cursor = |stage, hidden| {
                    let image = x.xfixes_get_cursor_image().unwrap().reply().unwrap();
                    let opaque = image.cursor_image.iter().filter(|p| *p >> 24 != 0).count();
                    eprintln!(
                        "{stage}: nontransparent={opaque}, serial={}",
                        image.cursor_serial
                    );
                    assert_eq!(opaque == 0, hidden, "{stage}");
                    image.cursor_serial
                };
                macro_rules! wait_for {
                    ($condition:expr) => {{
                        for _ in 0..200 {
                            if $condition {
                                break;
                            }
                            cx.background_executor()
                                .timer(Duration::from_millis(10))
                                .await;
                        }
                        assert!($condition, "timed out: {}", stringify!($condition));
                    }};
                }
                // Use the keyboard-only focus transition of Alt+Tab, without a click.
                focus(other);
                motion(0);
                wait_for!(!events.active.get() && events.moves.get() > 0);
                let video = x.query_pointer(root).unwrap().reply().unwrap().child;
                assert_ne!(video, other);
                cursor("inactive", false);
                focus(video);
                wait_for!(events.active.get());
                let serial = cursor("focused", true);
                let moves = events.moves.get();
                motion(15);
                wait_for!(events.moves.get() > moves);
                assert_eq!(cursor("motion", true), serial);
                assert_eq!(events.hides.get(), 1);
                focus(other);
                wait_for!(!events.active.get());
                cursor("blur", false);
                motion(30);
                wait_for!(events.moves.get() > 0);
                focus(video);
                wait_for!(events.active.get());
                cursor("refocus", true);
                window
                    .update(cx, |_, window, _| window.remove_window())
                    .unwrap();
                wait_for!(x.query_pointer(root).unwrap().reply().unwrap().child != video);
                cursor("closed", false);
                cx.update(|cx| cx.quit());
            })
            .detach();
        });
}
