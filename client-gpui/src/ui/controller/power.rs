//! Power actions from the device page: shutdown and sleep over a one-shot
//! connection, and wake-on-LAN over the local network.

use super::*;
use crate::transport::{
    client::shared_runtime,
    power, wake,
};
use deskpane_protocol::PowerAction;

impl AppController {
    /// Asks a Host to shut down or sleep, after the user confirmed it. An
    /// accepted answer marks the Host as powering off, so the disconnect
    /// that follows is treated as expected instead of a link failure.
    pub fn request_power(&mut self, host_id: String, action: PowerAction, cx: &mut Context<Self>) {
        let Some(record) = self.host(&host_id).cloned() else {
            return;
        };
        let client_id = self.store_data.client_id.clone();
        let client_name = self.store_data.client_name.clone();
        let transport = self.host_client.transport();
        let answer = shared_runtime().spawn(power::request(
            transport,
            record,
            client_id,
            client_name,
            action,
        ));
        cx.spawn(async move |this, cx| {
            let outcome = match answer.await {
                Ok(Ok(result)) => Some(result),
                _ => None,
            };
            let _ = this.update(cx, |ctrl, cx| {
                let name = ctrl.host(&host_id).map_or_else(String::new, |h| h.host_name.clone());
                match outcome {
                    Some(result) if result.accepted => {
                        ctrl.powering_off.insert(host_id.clone(), action);
                        let action_name = match action {
                            PowerAction::Shutdown => tr::power_shutdown().to_string(),
                            PowerAction::Sleep => tr::power_sleep().to_string(),
                        };
                        ctrl.push_notice(NoticeLevel::Info, tr::power_sent(action_name, name));
                    }
                    Some(result) => {
                        let message = match result.reason.as_deref() {
                            Some("power_permission_denied") => tr::power_denied().into(),
                            Some("power_unsupported") => tr::power_unsupported().into(),
                            _ => tr::power_failed().into(),
                        };
                        ctrl.push_notice(NoticeLevel::Error, message);
                    }
                    None => ctrl.push_notice(NoticeLevel::Error, tr::power_failed().into()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Wakes a Host over the local network from its recorded physical
    /// interfaces. No connection to the Host is involved.
    pub fn request_wake(&mut self, host_id: String, cx: &mut Context<Self>) {
        let Some(record) = self.host(&host_id).cloned() else {
            return;
        };
        let interfaces = record.wake_interfaces.clone();
        if interfaces.is_empty() {
            return;
        }
        let answer = shared_runtime().spawn(wake::wake(interfaces));
        cx.spawn(async move |this, cx| {
            let sent = answer.await.unwrap_or(Err(()));
            let _ = this.update(cx, |ctrl, cx| {
                let name = ctrl.host(&host_id).map_or_else(String::new, |h| h.host_name.clone());
                match sent {
                    Ok(_) => ctrl.push_notice(NoticeLevel::Info, tr::power_wake_sent(name)),
                    Err(()) => ctrl.push_notice(NoticeLevel::Error, tr::power_wake_failed(name)),
                }
                cx.notify();
            });
        })
        .detach();
    }
}
