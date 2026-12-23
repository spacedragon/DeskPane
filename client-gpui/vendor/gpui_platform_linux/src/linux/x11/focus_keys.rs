/// Physical keys already down when this X11 client received keyboard focus.
/// KeymapNotify omits byte zero (X keycodes start at eight).
#[derive(Default)]
pub(crate) struct FocusKeys {
    keys: [u8; 31],
    awaiting_snapshot: bool,
}

impl FocusKeys {
    pub(crate) fn focus_in(&mut self) {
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

    pub(crate) fn release(&mut self, code: u8) {
        if code >= 8 {
            self.keys[usize::from(code / 8 - 1)] &= !(1 << (code % 8));
        }
    }
}
