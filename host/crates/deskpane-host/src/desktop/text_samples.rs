//! Text a clipboard listener read, bound to the selection it read.
//!
//! A listener runs apart from the session. It can read a copy, or receive its
//! notice, long before the text reaches a channel. Subscribing anew at each
//! grant therefore only drops what was already sent. The number travels in the
//! same message as the text, so that nothing has to be looked up on arrival.
use tokio::sync::broadcast::{self, error::RecvError};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextSample {
    pub text: String,
    /// The clipboard's number taken BEFORE the text was read, so the text is
    /// at least as new as this. Never a number taken after the read or when
    /// sending. Zero if it was unavailable.
    pub selection: u32,
}

/// Whether text still waits that a session has not looked at.
pub trait TextQueue: Sync {
    fn has_text(&self) -> bool;
}

impl TextQueue for broadcast::Receiver<String> {
    fn has_text(&self) -> bool {
        !self.is_empty()
    }
}

/// One session's view of the samples, limited to copies newer than its grant.
pub struct TextSamples {
    rx: broadcast::Receiver<TextSample>,
    current: Box<dyn Fn() -> u32 + Send + Sync>,
    // Everything up to and including this selection is private or was seen.
    // Zero: not known yet, so nothing can be shown to be newer.
    boundary: u32,
    grant: u64,
}

impl TextSamples {
    /// `current` returns the clipboard's number now, or zero if unavailable.
    /// It must not open the clipboard. Nothing is admitted before `renew`.
    pub fn new(
        rx: broadcast::Receiver<TextSample>,
        current: impl Fn() -> u32 + Send + Sync + 'static,
    ) -> Self {
        Self { rx, current: Box::new(current), boundary: 0, grant: 0 }
    }

    /// Text is allowed from here on. Call it for every new permission, but not
    /// for a repeated confirmation of the present one.
    pub fn renew(&mut self) {
        self.grant += 1;
        self.rx = self.rx.resubscribe();
        self.boundary = (self.current)();
    }

    /// Finds a missing boundary as soon as the clipboard has a number again.
    /// A later boundary only refuses more, and text then resumes. Before the
    /// first grant there is none to find, so nothing is admitted either.
    pub fn settle(&mut self) {
        if self.grant != 0 && self.boundary == 0 {
            self.boundary = (self.current)();
        }
    }

    /// Changes with each `renew`, for text held back after `next`.
    pub fn grant(&self) -> u64 {
        self.grant
    }

    /// Cancel safe. `None` if this sample does not count or some were lost.
    pub async fn next(&mut self) -> Option<(u64, String)> {
        let sample = match self.rx.recv().await {
            Ok(sample) => sample,
            Err(RecvError::Lagged(_)) => return None,
            Err(RecvError::Closed) => std::future::pending().await,
        };
        self.admit(sample).map(|text| (self.grant, text))
    }

    fn admit(&mut self, sample: TextSample) -> Option<String> {
        self.settle();
        // The numbers count up and may wrap. Compare distances rather than
        // with the current number: several copies can wait here in order.
        let ahead = sample.selection.wrapping_sub(self.boundary) as i32;
        if sample.selection == 0 || self.boundary == 0 || ahead <= 0 {
            return None;
        }
        self.boundary = sample.selection;
        Some(sample.text)
    }
}

impl TextQueue for TextSamples {
    fn has_text(&self) -> bool {
        !self.rx.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{atomic::{AtomicU32, Ordering::SeqCst}, Arc};

    #[test]
    fn only_a_selection_after_the_boundary_counts_and_only_once() {
        let number = Arc::new(AtomicU32::new(0));
        let tx = broadcast::channel(4).0;
        let current = number.clone();
        let mut samples = TextSamples::new(tx.subscribe(), move || current.load(SeqCst));
        let mut admit = |now: u32, renew: bool, selection: u32| {
            number.store(now, SeqCst);
            if renew {
                samples.renew();
            }
            samples.admit(TextSample { text: "X".into(), selection }).is_some()
        };
        assert!(!admit(7, true, 7), "copied before the grant");
        assert!(!admit(9, false, 6), "read even earlier");
        assert!(!admit(9, false, 0), "unknown sample");
        assert!(admit(9, false, 8), "superseded, but in order");
        assert!(admit(9, false, 9));
        assert!(!admit(9, false, 9), "repeated notice");
        assert!(!admit(9, true, 9), "new grant, old copy");
        assert!(admit(10, false, 10));
        // Without a number at the grant, the first one found is the boundary.
        assert!(!admit(0, true, 10));
        assert!(!admit(11, false, 11));
        assert!(admit(12, false, 12));
        // Wrapping around zero.
        assert!(!admit(u32::MAX, true, u32::MAX));
        assert!(admit(1, false, 1));
        assert!(!admit(1, false, u32::MAX));
    }

    #[test]
    fn nothing_counts_before_the_first_grant() {
        let number = Arc::new(AtomicU32::new(5));
        let current = number.clone();
        let mut samples = TextSamples::new(
            broadcast::channel(4).0.subscribe(), move || current.load(SeqCst),
        );
        // A session looks for a missing boundary on every pass.
        samples.settle();
        for selection in [6, 7] {
            number.store(selection, SeqCst);
            assert_eq!(samples.admit(TextSample { text: "X".into(), selection }), None);
        }
        samples.renew();
        assert_eq!(samples.admit(TextSample { text: "X".into(), selection: 7 }), None);
        assert!(samples.admit(TextSample { text: "X".into(), selection: 8 }).is_some());
    }

    #[tokio::test]
    async fn a_grant_drops_the_queue_and_marks_text_taken_earlier() {
        let number = Arc::new(AtomicU32::new(1));
        let tx = broadcast::channel(4).0;
        let current = number.clone();
        let mut samples = TextSamples::new(tx.subscribe(), move || current.load(SeqCst));
        let send = |selection: u32| {
            number.store(selection, SeqCst);
            tx.send(TextSample { text: selection.to_string(), selection }).unwrap();
        };
        samples.renew();
        send(2);
        send(3);
        let (grant, text) = samples.next().await.unwrap();
        assert_eq!((grant, text.as_str()), (samples.grant(), "2"));
        assert!(samples.has_text());
        samples.renew();
        assert!(!samples.has_text());
        assert_ne!(grant, samples.grant());
        send(4);
        assert_eq!(samples.next().await, Some((samples.grant(), "4".into())));
    }
}
