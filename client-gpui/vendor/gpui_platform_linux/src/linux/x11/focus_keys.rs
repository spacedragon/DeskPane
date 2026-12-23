/// Physical keys already down when this X11 client received keyboard focus.
/// KeymapNotify omits byte zero (X keycodes start at eight).
#[derive(Default)]
pub(crate) struct FocusKeys {
    keys: [u8; 31],
    awaiting_snapshot: bool,
    window: u32,
    legacy_release: Option<(u8, u32)>,
}

impl FocusKeys {
    pub(crate) fn focus_in(&mut self, window: u32) {
        self.window = window;
        self.legacy_release = None;
        self.keys.fill(0);
        self.awaiting_snapshot = true;
    }

    pub(crate) fn snapshot(&mut self, keys: [u8; 31]) {
        // Pointer entry can also send KeymapNotify without a focus change.
        if std::mem::take(&mut self.awaiting_snapshot) {
            self.keys = keys;
        }
    }

    pub(crate) fn held(&self, code: u8) -> bool {
        code >= 8 && self.keys[usize::from(code / 8 - 1)] & (1 << (code % 8)) != 0
    }

    pub(crate) fn press(&mut self, window: u32, code: u8, time: u32) -> bool {
        let previous = self.legacy_release.take();
        if window != self.window {
            return false;
        }
        // Empty polls may separate the two halves of a legacy repeat.
        if previous == Some((code, time)) {
            self.keys[usize::from(code / 8 - 1)] |= 1 << (code % 8);
        }
        self.held(code)
    }

    pub(crate) fn release(&mut self, window: u32, code: u8, time: u32, detectable: bool) {
        // Deliver the release immediately. Keep only the identity of an
        // inherited key until the next keyboard event, never the event itself.
        self.legacy_release = None;
        if window != self.window {
            return;
        }
        if !detectable && self.held(code) {
            self.legacy_release = Some((code, time));
        }
        if code >= 8 {
            self.keys[usize::from(code / 8 - 1)] &= !(1 << (code % 8));
        }
    }
}
