//! One bounded log per connection, independent of video restarts on display changes.
use deskpane_host::virtual_display::reason;
use deskpane_protocol::{DisplayInfo, VirtualDisplayLayout, VirtualDisplayStatus};
use serde_json::{Value, json};
use std::sync::mpsc::SyncSender;

const LIMIT: usize = 64;

#[derive(Default)]
pub(super) struct SessionLog {
    writer: Option<SyncSender<String>>,
    remaining: usize,
}

impl SessionLog {
    pub(super) fn start(supported: bool, displays: &[DisplayInfo]) -> Self {
        let mut log = Self {
            writer: crate::ui::stream::log_writer("VirtualDisplays", "display-", LIMIT),
            remaining: LIMIT,
        };
        log.push(json!({"virtual_display": supported}));
        log.displays(displays);
        log
    }

    fn push(&mut self, event: Value) {
        if self.remaining > 0 && let Some(writer) = &self.writer {
            self.remaining -= 1;
            let _ = writer.try_send(event.to_string());
        }
    }

    pub(super) fn displays(&mut self, displays: &[DisplayInfo]) {
        let primary = displays.iter().position(|d| d.is_primary).map(|i| i + 1);
        self.push(json!({"display_count": displays.len(), "primary": primary}));
    }

    pub(super) fn request(&mut self, layout: Option<VirtualDisplayLayout>) {
        self.push(json!({"send_layout": layout}));
    }

    pub(super) fn status(&mut self, status: &VirtualDisplayStatus) {
        // Both strings come from the peer. Reject unknown text, including localized messages.
        let id = status.display_id.as_deref().filter(|id| {
            id.strip_prefix("DISPLAY").is_some_and(|n| {
                (1..=5).contains(&n.len()) && n.bytes().all(|c| c.is_ascii_digit())
            })
        });
        let reason = status.reason.as_deref().filter(|r| matches!(*r,
            reason::DRIVER_MISSING | reason::DRIVER_FOREIGN | reason::DRIVER_BROKEN | reason::SERVICE_REQUIRED
            | reason::CONTROLLER_ONLY | reason::MODE_UNSUPPORTED | reason::MODE_FAILED | reason::TIMEOUT
            | reason::BUSY | reason::CLEANUP_PENDING | reason::ONLY_DISPLAY | reason::REPLACE_UNAVAILABLE
            | reason::MIRROR_UNAVAILABLE | reason::RESTORE_FAILED | reason::DETACHED | reason::FAILED | reason::INVALID
        ));
        self.push(json!({
            "state": status.state, "display_id": id, "alone": status.alone,
            "requested_layout": status.requested_layout, "layout": status.layout, "reason": reason,
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn virtual_display_log_rejects_free_text_and_limits_each_connection() {
        let (tx, rx) = std::sync::mpsc::sync_channel(LIMIT + 1);
        let mut log = SessionLog { writer: Some(tx), remaining: LIMIT };
        let mut status: VirtualDisplayStatus = serde_json::from_value(json!({
            "state": "active", "display_id": "DISPLAY66", "reason": reason::RESTORE_FAILED,
            "requested_layout": "replace_only", "layout": "extend"
        })).unwrap();
        log.status(&status);
        let row: Value = serde_json::from_str(&rx.try_recv().unwrap()).unwrap();
        assert_eq!(row["display_id"], "DISPLAY66");
        assert_eq!(row["reason"], reason::RESTORE_FAILED);
        assert_eq!(row["requested_layout"], "replace_only");
        assert_eq!(row["layout"], "extend");
        status.display_id = Some("DISPLAY66\nprivate".into());
        status.reason = Some("deskpane:vd_unknown_private".into());
        for _ in 0..LIMIT {
            log.status(&status);
        }
        let rows: Vec<_> = rx.try_iter().collect();
        assert_eq!(rows.len(), LIMIT - 1);
        assert!(rows.iter().all(|line| !line.contains("private")));
    }
}
