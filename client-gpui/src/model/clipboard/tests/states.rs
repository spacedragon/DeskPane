//! Every short sequence of what the user, the Host and the network can do to
//! a copy. A small model knows what the Host really has, and judges each paste.
use super::*;
use crate::model::paste::{self, Paste};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Text,
    /// The Host never answers this one.
    LostText,
    Image,
    /// Too large, which turns out only once it is converted.
    BadImage,
    Files,
    /// Files of the Host are fetched to this clipboard.
    Fetched,
    /// Each of these ends something, and starts it again the next time.
    Sync,
    Control,
    Link,
    OtherHost,
    /// The Host pauses and resumes, and the user pastes before the news.
    QuickPause,
    Paste,
}

use Step::*;
const STEPS: [Step; 12] = [
    Text, LostText, Image, BadImage, Files, Fetched, Sync, Control, Link, OtherHost, QuickPause, Paste,
];

#[derive(Debug, Clone, Copy)]
struct Setting {
    /// An older Host, whose text stays locked once it ended control.
    old: bool,
    only_text: bool,
    counted: bool,
}

struct World {
    is: Setting,
    clip: ClipboardSyncController,
    board: Board,
    sync: bool,
    control: bool,
    link: bool,
    elsewhere: bool,
    access: bool,
    locked: bool,
    /// Copies are numbered. The Host has `there`, the user made `newest`.
    newest: u32,
    there: u32,
    /// The user heard on this connection that this copy stays here.
    heard: u32,
    bad: bool,
    /// An update without an answer may still replace what the Host has.
    unsure: bool,
    done: Vec<Step>,
}

impl World {
    /// The Host was in sync once. An older one has locked text since.
    fn new(is: Setting) -> Self {
        let mut w = Self {
            is, clip: ClipboardSyncController::new("client".into(), 0), board: Board::default(),
            sync: true, control: true, link: true, elsewhere: false, access: false, locked: false,
            newest: 0, there: 0, heard: 0, bad: false, unsure: false, done: Vec::new(),
        };
        w.clip.for_host("one");
        w.connect();
        w.step(Text);
        assert_eq!(w.there, 1);
        if is.old {
            w.step(Control);
            w.step(Control);
            assert!(w.locked);
        }
        w
    }

    fn connect(&mut self) {
        self.clip.set_session_connected(true, self.sync || self.elsewhere, self.board.count);
        self.locked = self.is.old && !self.control && !self.elsewhere;
        self.heard = 0;
        self.begin();
    }

    fn hang_up(&mut self) {
        self.end();
        self.clip.set_session_connected(false, false, 0);
        self.locked = false;
    }

    /// Both sides share the clipboard, and keys reach the Host.
    fn shares(&self) -> bool {
        self.elsewhere || (self.link && self.sync && self.control)
    }

    fn begin(&mut self) {
        if !self.shares() {
            return;
        }
        if !(self.locked && self.is.only_text) {
            self.access = true;
            self.clip.access_started(self.board.count, self.is.counted);
            let images = self.elsewhere || !self.is.only_text;
            self.clip.images = if images { ImageSharing::Yes } else { ImageSharing::No };
        }
        if self.locked {
            self.clip.text_stopped(self.is.only_text);
        }
    }

    fn end(&mut self) {
        if std::mem::take(&mut self.access) && self.clip.unconfirmed() {
            self.clip.withdrawn();
        }
    }

    fn copy(&mut self, step: Step) {
        self.clip.window_left();
        self.newest += 1;
        self.bad = step == BadImage;
        if self.is.counted || self.access {
            self.board.count += 1;
        }
        let text = matches!(step, Text | LostText);
        self.board.text = text.then_some("copied");
        self.board.image = matches!(step, Image | BadImage).then_some(Ok(()));
        if !self.access {
            return;
        }
        let formats = self.elsewhere || !self.is.only_text;
        if step == Files && formats {
            self.clip.paste.offered(self.board.count, "files".into());
            self.clip.paste.files_answered("files", true);
        }
        let mut local = Guarded {
            board: std::mem::take(&mut self.board),
            access: if self.locked { TextAccess::Locked } else { TextAccess::Allowed },
            reads: 0,
        };
        let news = self.clip.poll(&mut local);
        self.board = local.board;
        assert!(!self.locked || local.reads == 0, "read locked text");
        // Whatever this Host could not have anyway does not count.
        let mut arrives = step == Files || (!text && !formats);
        match news {
            Some(News::Text(Ok(WireMessage { body: MessageBody::ClipboardUpdate(update), .. }))) => {
                assert!(text && !self.locked);
                arrives = step == Text;
                self.unsure = !arrives;
                if arrives { confirm(&mut self.clip, update.update_id); }
            }
            Some(News::Image { update_id, .. }) => {
                assert!(!text && formats);
                arrives = step == Image;
                if arrives {
                    self.unsure = false;
                    confirm(&mut self.clip, update_id);
                } else {
                    self.clip.image_failed(&update_id, Undelivered::ImageTooLarge);
                }
            }
            None => {}
            _ => panic!("strange news"),
        }
        if arrives && !self.elsewhere {
            self.there = self.newest;
        }
    }

    fn paste(&mut self) -> Paste {
        assert!(!self.elsewhere);
        if !self.access {
            self.clip.look_without_access(self.board.count, self.is.counted, self.locked && self.is.only_text);
        }
        let paste = self.clip.paste.paste(1);
        let case = || format!("{:?}: {:?}", self.is, self.done);
        match paste {
            Paste::Now => assert!(
                self.there == self.newest || (self.locked && self.heard == self.newest),
                "pasted something older after {}", case(),
            ),
            // Nothing holds up what the Host certainly has.
            _ => assert!(
                !self.is.counted || self.unsure || self.there != self.newest,
                "{paste:?} for no reason after {}", case(),
            ),
        }
        if paste == Paste::Refuse(Undelivered::TextStopped) {
            assert!(self.locked, "text did not stop: {}", case());
            assert!(!self.is.counted || self.heard != self.newest, "said it twice: {}", case());
            self.heard = self.newest;
        }
        paste
    }

    fn step(&mut self, step: Step) {
        self.done.push(step);
        match step {
            Text | LostText | Image | BadImage | Files => self.copy(step),
            Fetched if self.access && !self.elsewhere && !self.is.only_text => {
                self.board.count += 1;
                (self.board.text, self.board.image) = (None, None);
                self.clip.host_files_written(self.board.count);
                assert!(self.clip.poll(&mut self.board).is_none());
            }
            Sync if self.link && !self.elsewhere => {
                self.sync = !self.sync;
                self.clip.set_enabled(self.sync, self.board.count);
                self.end();
                self.begin();
            }
            Control if !self.elsewhere => {
                self.control = !self.control;
                self.end();
                self.locked |= self.link && self.is.old && !self.control;
                self.begin();
            }
            Link if !self.elsewhere => {
                self.link = !self.link;
                if self.link { self.connect() } else { self.hang_up() }
            }
            OtherHost if self.link => {
                self.hang_up();
                self.elsewhere = !self.elsewhere;
                self.clip.for_host(if self.elsewhere { "two" } else { "one" });
                self.connect();
            }
            QuickPause if self.shares() && !self.elsewhere => {
                self.end();
                if self.is.old {
                    self.locked = true;
                    self.clip.text_stopped(self.is.only_text);
                }
                self.paste();
                self.begin();
            }
            Paste if self.shares() && !self.elsewhere => {
                self.paste();
            }
            _ => {}
        }
    }

    /// Everything is shared again. What is still held up ends with a new copy.
    fn finish(mut self) {
        if self.elsewhere { self.step(OtherHost); }
        if !self.link { self.step(Link); }
        if !self.control { self.step(Control); }
        if !self.sync { self.step(Sync); }
        for _ in 0..3 {
            let bad = self.bad && self.there != self.newest;
            let paste = self.paste();
            // It failed while the Host could have had it, so nothing but a
            // newer copy helps. Without a count, that is not always known.
            if bad && paste == Paste::Now {
                assert!(self.heard == self.newest, "{:?}: {:?}", self.is, self.done);
            }
        }
        self.step(Text);
        let first = self.paste();
        let expected = if self.locked { Paste::Refuse(Undelivered::TextStopped) } else { Paste::Now };
        assert_eq!(first, expected, "{:?}: {:?}", self.is, self.done);
        assert_eq!(self.paste(), Paste::Now, "held up for good: {:?}: {:?}", self.is, self.done);
    }
}

#[test]
fn no_short_sequence_pastes_something_older_or_blocks_for_good() {
    #[cfg(target_os = "macos")]
    crate::bridge::NativeBridge::isolate_test_process();
    const LENGTH: u32 = 4;
    for setting in 0..8 {
        let is = Setting { old: setting & 1 != 0, only_text: setting & 2 != 0, counted: setting & 4 != 0 };
        for mut number in 0..STEPS.len().pow(LENGTH) {
            let mut world = World::new(is);
            for _ in 0..LENGTH {
                world.step(STEPS[number % STEPS.len()]);
                number /= STEPS.len();
            }
            world.finish();
        }
    }
}

/// The reason of an image outlives every detour that brings no newer copy.
#[test]
fn no_detour_weakens_the_reason_of_a_failed_image() {
    #[cfg(target_os = "macos")]
    crate::bridge::NativeBridge::isolate_test_process();
    const DETOURS: [Step; 5] = [Sync, Control, Link, QuickPause, Paste];
    for (old, counted) in [(false, false), (false, true), (true, false), (true, true)] {
        for mut number in 0..DETOURS.len().pow(5) {
            let mut world = World::new(Setting { old, only_text: false, counted });
            world.step(BadImage);
            for _ in 0..5 {
                world.step(DETOURS[number % DETOURS.len()]);
                number /= DETOURS.len();
            }
            for (off, step) in [(!world.link, Link), (!world.control, Control), (!world.sync, Sync)] {
                if off { world.step(step); }
            }
            for _ in 0..2 {
                assert_eq!(world.paste(), Paste::Refuse(Undelivered::ImageTooLarge), "{:?}", world.done);
            }
        }
    }
}

/// What happens every day, and what must never hold up a plain text copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Daily {
    Text,
    /// Files, offered to the Host before or after the look for text.
    OfferedFirst,
    OfferedLater,
    Refused,
    Taken,
    /// The platform cannot tell for a moment, or for long.
    Unclear,
    UnclearForLong,
    /// Files of the Host replace the last copy, which nobody looked at yet.
    Fetched,
    Restart,
    Paste,
}

#[test]
fn a_plain_text_copy_is_never_held_up_for_good() {
    #[cfg(target_os = "macos")]
    crate::bridge::NativeBridge::isolate_test_process();
    use Daily::*;
    const DAILY: [Daily; 10] =
        [Text, OfferedFirst, OfferedLater, Refused, Taken, Unclear, UnclearForLong, Fetched, Restart, Paste];
    const LENGTH: u32 = 4;

    fn look(clip: &mut ClipboardSyncController, board: &mut Board, locked: bool) {
        let mut local = Guarded {
            board: std::mem::take(board),
            access: if locked { TextAccess::Locked } else { TextAccess::Allowed },
            reads: 0,
        };
        let news = clip.poll(&mut local);
        *board = local.board;
        assert!(!locked || local.reads == 0, "read locked text");
        match news {
            Some(News::Text(Ok(WireMessage { body: MessageBody::ClipboardUpdate(update), .. }))) => {
                confirm(clip, update.update_id);
            }
            None => {}
            _ => panic!("strange news"),
        }
    }

    for (locked, images, length) in [false, true].into_iter()
        .flat_map(|locked| [ImageSharing::No, ImageSharing::Unknown, ImageSharing::Yes].map(|images| (locked, images)))
        .flat_map(|(locked, images)| (1..=LENGTH).map(move |length| (locked, images, length)))
    {
        for mut number in 0..DAILY.len().pow(length) {
            let (mut board, mut done, mut plain) = (Board::default(), Vec::new(), true);
            let mut cut_short = false;
            let mut clip = ClipboardSyncController::new("client".into(), 0);
            clip.set_session_connected(true, true, 0);
            clip.access_started(0, true);
            clip.images = images;
            if locked { clip.text_stopped(false); }
            for _ in 0..length {
                let step = DAILY[number % DAILY.len()];
                number /= DAILY.len();
                done.push(step);
                let copied = matches!(step, Text | OfferedFirst | OfferedLater);
                if copied || step == Fetched {
                    board.count += 1;
                    board.text = (step == Text).then_some("copied");
                }
                match step {
                    OfferedFirst => clip.paste.offered(board.count, "files".into()),
                    OfferedLater => {
                        look(&mut clip, &mut board, locked);
                        clip.paste.offered(board.count, "files".into());
                    }
                    Refused | Taken => clip.paste.files_answered("files", step == Taken),
                    Unclear => clip.note_pending(Some(board.count + 1), board.count),
                    UnclearForLong => {
                        for _ in 0..=MAX_LOOKS { clip.note_pending(Some(board.count + 1), board.count); }
                    }
                    Fetched => clip.host_files_written(board.count),
                    Restart => {
                        cut_short |= clip.paste.is_unread();
                        clip.access_started(board.count, true);
                    }
                    Paste => { clip.paste.paste(1); }
                    Text => {}
                }
                if copied {
                    // Until it is known whether to look for an image.
                    for _ in 0..=MAX_LOOKS { look(&mut clip, &mut board, locked); }
                    plain = true;
                }
                // Nobody knows whether there was a newer copy.
                plain &= !matches!(step, Unclear | UnclearForLong);
            }
            clip.note_pending(None, board.count);
            let case = || format!("locked={locked}, images={images:?}: {done:?}");
            if locked {
                // Whatever it was, it holds up one paste at most.
                clip.paste.paste(1);
            }
            if locked || plain {
                assert_eq!(clip.paste.paste(1), paste::Paste::Now, "held up for good: {}", case());
            }
            // One more copy of text.
            board.count += 1;
            board.text = Some("copied");
            for _ in 0..=MAX_LOOKS { look(&mut clip, &mut board, locked); }
            // Known limit: if access starts over while the platform cannot
            // tell, the next copy can be taken for the one announced then.
            if locked && !cut_short {
                assert_eq!(clip.paste.paste(1), paste::Paste::Refuse(Undelivered::TextStopped), "{}", case());
            }
            if cut_short { clip.paste.paste(1); }
            assert_eq!(clip.paste.paste(1), paste::Paste::Now, "held up for good: {}", case());
        }
    }
}
