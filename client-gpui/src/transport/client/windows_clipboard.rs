//! Take all permissions from one active connection, before any platform call.
use super::{DesktopOutbound, FileGrant, HostSessionClient, ImageAccess, ImageGrant, TextGrant};

#[derive(Default)]
pub struct ClipboardGrants {
    text: Option<TextGrant>,
    files: Option<FileGrant>,
    images: Option<ImageGrant>,
}

impl HostSessionClient {
    pub(crate) fn clipboard_grants(&self, text: &TextGrant, files: Option<&FileGrant>) -> ClipboardGrants {
        let active = self.active.lock();
        let Some(handle) = active.as_ref() else { return ClipboardGrants::default() };
        handle.outbound.lock().clipboard_grants(text, files)
    }
}

impl DesktopOutbound {
    fn clipboard_grants(&self, text: &TextGrant, files: Option<&FileGrant>) -> ClipboardGrants {
        if !self.holds_text(text) {
            return ClipboardGrants::default();
        }
        let files = files.filter(|grant| {
            grant.is_live() && self.grant.as_ref().is_some_and(|source| grant.same_source(&source.subscribe()))
        });
        let images = match self.image_access() {
            ImageAccess::Granted(grant) => Some(grant),
            ImageAccess::No | ImageAccess::Unconfirmed => None,
        };
        ClipboardGrants { text: Some(text.clone()), files: files.cloned(), images }
    }
}

impl ClipboardGrants {
    pub(crate) fn live(&self) -> bool {
        self.text.as_ref().is_some_and(TextGrant::is_live)
    }

    pub(crate) fn files(&self) -> Option<&FileGrant> {
        self.files.as_ref().filter(|grant| self.live() && grant.is_live())
    }

    pub(crate) fn accepts_files(&self, grant: &FileGrant) -> bool {
        self.files().is_some_and(|active| active.same_source(grant))
    }

    pub(crate) fn images(&self) -> Option<&ImageGrant> {
        self.images.as_ref().filter(|grant| self.live() && grant.is_live())
    }

    pub(crate) fn accepts_text(&self, grant: &TextGrant) -> bool {
        self.live() && self.text.as_ref().is_some_and(|read| read.0.same_channel(&grant.0))
    }

    pub(crate) fn accepts_image(&self, grant: &ImageGrant) -> bool {
        self.images().is_some_and(|read| read.0.same_channel(&grant.0))
    }

    /// Compare channel identities even when a withdrawal and a replacement
    /// both arrived between two polls.
    pub(crate) fn changed(&self, next: &Self) -> (bool, bool) {
        let files = match (&self.files, &next.files) {
            (Some(a), Some(b)) => !a.same_source(b),
            (None, None) => false,
            _ => true,
        };
        let images = match (&self.images, &next.images) {
            (Some(a), Some(b)) => !a.0.same_channel(&b.0),
            (None, None) => false,
            _ => true,
        };
        (files, images)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::client::{FileSource, Images};

    #[test]
    fn format_grants_follow_the_active_session_and_their_own_channels() {
        let mut out = DesktopOutbound {
            host_control: true,
            controlling: true,
            clipboard_policy: Some(1),
            images: Images::Unconfirmed,
            ..Default::default()
        };
        let text = out.grant_text().unwrap();
        let other = FileSource::new();
        let foreign = other.subscribe();
        let none = out.clipboard_grants(&text, Some(&foreign));
        assert!(none.live() && none.files().is_none() && none.images().is_none());
        let files = out.confirm(0, true).unwrap();
        out.confirm_images(0, true);
        let bad = out.clipboard_grants(&TextGrant(other.signal.subscribe()), Some(&files));
        assert!(!bad.live() && bad.files().is_none() && bad.images().is_none());
        let first = out.clipboard_grants(&text, Some(&files));
        assert!(first.accepts_files(&files));
        assert!(!first.accepts_files(&foreign));
        assert!(out.clipboard_grants(&text, Some(&foreign)).files().is_none());
        assert!(first.accepts_text(&text));
        assert!(!first.accepts_text(first.images().unwrap()));
        assert!(!first.accepts_image(&text));
        assert!(first.accepts_image(first.images().unwrap()));
        assert_eq!(first.changed(&out.clipboard_grants(&text, Some(&files))), (false, false));
        let files = out.confirm(0, true).unwrap();
        let second = out.clipboard_grants(&text, Some(&files));
        assert!(second.accepts_files(&files) && !first.accepts_files(&files));
        assert_eq!(first.changed(&second), (true, false));
        assert!(first.files().is_none() && first.images().is_some());
        out.renew_images();
        let third = out.clipboard_grants(&text, Some(&files));
        assert_eq!(second.changed(&third), (false, true));
        assert!(second.images().is_none() && !second.accepts_image(third.images().unwrap()));
        out.confirm_images(0, false);
        assert!(out.clipboard_grants(&text, Some(&files)).images().is_none());
        out.end_text();
        assert!(!third.live() && third.files().is_none() && third.images().is_none());
    }
}
