//! The interface language starts from the saved preference and can change while
//! the program runs. Tests and unattended roles default to English.
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Once;

mod messages;
pub use messages::*;

#[derive(Debug, Copy, Clone, Default, PartialEq, Eq)]
pub enum Language {
    #[default]
    English,
    Simplified,
    Traditional,
}

static LANGUAGE: AtomicU8 = AtomicU8::new(Language::English as u8);

pub fn current() -> Language {
    match LANGUAGE.load(Ordering::Relaxed) {
        n if n == Language::Simplified as u8 => Language::Simplified,
        n if n == Language::Traditional as u8 => Language::Traditional,
        _ => Language::English,
    }
}

/// Keep startup initialization idempotent for the Host and its native dialogs.
pub fn initialize(setting: &str) {
    static STARTED: Once = Once::new();
    STARTED.call_once(|| apply(setting));
}

/// Re-read the preferred languages when the user returns to Follow system.
pub fn apply(setting: &str) {
    let language = select(setting, preferred_languages());
    LANGUAGE.store(language as u8, Ordering::Relaxed);
}

fn supported(tag: &str) -> Option<Language> {
    use Language::*;
    let tag = tag.trim().split(['.', '@']).next()?.to_ascii_lowercase();
    let mut parts = tag.split(['-', '_']);
    match parts.next()? {
        "en" => Some(English),
        "zh" => {
            let mut region = Simplified;
            for part in parts {
                match part {
                    "hans" => return Some(Simplified),
                    "hant" => return Some(Traditional),
                    "tw" | "hk" | "mo" => region = Traditional,
                    _ if part.len() == 1 => break, // BCP 47 extensions
                    _ => (),
                }
            }
            Some(region)
        }
        _ => None,
    }
}

fn select(setting: &str, preferences: impl IntoIterator<Item = impl AsRef<str>>) -> Language {
    supported(setting)
        .or_else(|| preferences.into_iter().find_map(|s| supported(s.as_ref())))
        .unwrap_or_default()
}

#[cfg(target_os = "macos")]
fn preferred_languages() -> Vec<String> {
    use std::ffi::c_void;
    type Ref = *const c_void;
    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFLocaleCopyPreferredLanguages() -> Ref;
        fn CFArrayGetCount(array: Ref) -> isize;
        fn CFArrayGetValueAtIndex(array: Ref, i: isize) -> Ref;
        fn CFStringGetCString(value: Ref, buf: *mut u8, size: isize, encoding: u32) -> u8;
        fn CFRelease(value: Ref);
    }
    let mut tags = Vec::new();
    // The copied array owns each borrowed CFString until CFRelease.
    unsafe {
        let array = CFLocaleCopyPreferredLanguages();
        if !array.is_null() {
            for i in 0..CFArrayGetCount(array) {
                let mut buf = [0; 256];
                let value = CFArrayGetValueAtIndex(array, i);
                if CFStringGetCString(value, buf.as_mut_ptr(), buf.len() as isize, 0x08000100) != 0
                {
                    if let Ok(s) = std::ffi::CStr::from_bytes_until_nul(&buf) {
                        tags.push(s.to_string_lossy().into_owned());
                    }
                }
            }
            CFRelease(array);
        }
    }
    tags
}

#[cfg(windows)]
fn preferred_languages() -> Vec<String> {
    #[link(name = "kernel32")]
    extern "system" {
        fn GetUserPreferredUILanguages(
            flags: u32,
            count: *mut u32,
            buffer: *mut u16,
            size: *mut u32,
        ) -> i32;
        fn GetUserDefaultUILanguage() -> u16;
        fn LCIDToLocaleName(locale: u32, buffer: *mut u16, size: i32, flags: u32) -> i32;
    }
    const MUI_LANGUAGE_NAME: u32 = 8;
    let (mut count, mut len) = (0, 0);
    // First query the buffer size in UTF-16 code units, including both terminators.
    unsafe {
        GetUserPreferredUILanguages(
            MUI_LANGUAGE_NAME,
            &mut count,
            std::ptr::null_mut(),
            &mut len,
        );
        let mut buffer = vec![0; len as usize];
        if len != 0
            && GetUserPreferredUILanguages(
                MUI_LANGUAGE_NAME,
                &mut count,
                buffer.as_mut_ptr(),
                &mut len,
            ) != 0
        {
            return buffer
                .split(|c| *c == 0)
                .take(count as usize)
                .map(String::from_utf16_lossy)
                .collect();
        }
        let mut name = [0; 85];
        let n = LCIDToLocaleName(
            GetUserDefaultUILanguage() as u32,
            name.as_mut_ptr(),
            name.len() as i32,
            0,
        );
        if n > 0 {
            return vec![String::from_utf16_lossy(&name[..n as usize - 1])];
        }
    }
    Vec::new()
}

#[cfg(not(any(windows, target_os = "macos")))]
fn preferred_languages() -> Vec<String> {
    ["LC_ALL", "LC_MESSAGES", "LANGUAGE", "LANG"]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .flat_map(|s| s.split(':').map(String::from).collect::<Vec<_>>())
        .collect()
}

/// Stable IPC value, independent of the catalog. The v0.2.0 Windows client
/// displays input_error verbatim and rejects extra snapshot fields.
pub const WINDOWS_INPUT_UNAVAILABLE: &str = "Windows input is unavailable on the current desktop";

// The existing free-form message field also carries stable diagnostic IDs.
// Preserve unknown text verbatim, including messages from older Hosts.
pub fn peer_message(message: &str) -> &str {
    current().peer_message(message)
}

// Hosts use a fixed English fallback for peers that predate diagnostic IDs.
// The service account's UI language must never select the client's wording.
pub fn session_diagnostic(id: &str, supports_ids: bool) -> &str {
    if supports_ids {
        id
    } else {
        Language::English.peer_message(id)
    }
}

impl Language {
    fn peer_message(self, message: &str) -> &str {
        match message {
            "deskpane:menu_changed" => self.menu_changed(),
            "deskpane:offer_pending" => self.offer_pending(),
            "deskpane:offer_retry" => self.offer_retry(),
            "deskpane:desktop_cleaning" => self.desktop_cleaning(),
            "deskpane:pair_guest_active" => self.pair_guest_active(),
            "deskpane:desktop_cleanup_stalled" => self.desktop_cleanup_stalled(),
            "deskpane:sharing_required" => self.sharing_required(),
            "deskpane:kde_denied" => self.kde_denied(),
            "deskpane:sharing_timeout" => self.sharing_timeout(),
            "deskpane:sharing_portal_error" => self.sharing_portal_error(),
            "deskpane:sharing_identity_error" => self.sharing_identity_error(),
            "deskpane:sharing_incomplete" => self.sharing_incomplete(),
            "deskpane:sharing_busy_elsewhere" => self.sharing_busy_elsewhere(),
            "deskpane:sharing_no_frame" => self.sharing_no_frame(),
            "deskpane:sharing_components" => self.sharing_components(),
            "deskpane:sharing_old_portal" => self.sharing_old_portal(),
            "deskpane:sharing_setup_failed" => self.sharing_setup_failed(),
            "deskpane:system_sharing_required" => self.system_sharing_required(),
            "deskpane:system_sharing_failed" => self.system_sharing_failed(),
            "deskpane:system_sharing_unsupported" => self.system_sharing_unsupported(),
            "deskpane:system_sharing_connection_code" => self.system_sharing_connection_code(),
            "deskpane:scene_failed" => self.scene_failed(),
            "deskpane:identity_invalid" => self.identity_invalid(),
            "deskpane:invalid_request" => self.invalid_request(),
            "deskpane:pairing_verification_failed" => self.pairing_verification_failed(),
            "deskpane:invalid_token" => self.invalid_token(),
            "deskpane:only_terminals" => self.only_terminals(),
            "deskpane:control_busy" => self.control_busy(),
            "deskpane:single_window_unsupported" => self.single_window_unsupported(),
            "deskpane:app_audio_unsupported" => self.app_audio_unsupported(),
            "deskpane:app_audio_shared_process" => self.app_audio_shared_process(),
            "deskpane:app_audio_service_mode" => self.app_audio_service_mode(),
            "deskpane:app_window_elevated" => self.app_window_elevated(),
            "deskpane:app_window_protected" => self.app_window_protected(),
            "deskpane:app_window_closed" => self.app_window_closed(),
            "deskpane:app_window_minimized" => self.app_window_minimized(),
            "deskpane:app_window_unavailable" => self.app_window_unavailable(),
            "deskpane:app_window_occluded" => self.app_window_occluded(),
            "deskpane:app_window_unfocused" => self.app_window_unfocused(),
            "deskpane:app_capture_failed" => self.app_capture_failed(),
            "deskpane:app_launch_failed" => self.app_launch_failed(),
            "deskpane:app_launch_timeout" => self.app_launch_timeout(),
            "deskpane:app_snapshot_busy" => self.app_snapshot_busy(),
            "deskpane:app_not_found" => self.app_not_found(),
            "deskpane:app_quit_unconfirmed" => self.app_quit_unconfirmed(),
            "deskpane:app_service_user_required" => self.app_service_user_required(),
            "deskpane:app_unsupported_host" => self.app_unsupported_host(),
            "deskpane:app_disabled_clipboard" => self.app_disabled_clipboard(),
            "deskpane:app_disabled_gamepad" => self.app_disabled_gamepad(),
            "deskpane:app_disabled_shortcuts" => self.app_disabled_shortcuts(),
            "deskpane:app_disabled_virtual_display" => self.app_disabled_virtual_display(),
            "deskpane:app_disabled_file_clipboard" => self.app_disabled_file_clipboard(),
            "deskpane:revoked" => self.revoked(),
            WINDOWS_INPUT_UNAVAILABLE | "deskpane:input_unavailable" => self.input_unavailable(),
            "deskpane:process_exited" => self.process_exited(),
            "host_paused" => self.control_paused(),
            "display_changed" => self.desktop_changed(),
            "deskpane:network_video_required" => self.network_video_required(),
            "deskpane:vd_driver_missing" => self.vd_driver_missing(),
            "deskpane:vd_driver_foreign" => self.vd_driver_foreign(),
            "deskpane:vd_driver_broken" => self.vd_driver_broken(),
            "deskpane:vd_service_required" => self.vd_service_required(),
            "deskpane:vd_controller_only" => self.vd_controller_only(),
            "deskpane:vd_mode_unsupported" => self.vd_mode_unsupported(),
            "deskpane:vd_mode_failed" => self.vd_mode_failed(),
            "deskpane:vd_replace_unavailable" => self.vd_replace_unavailable(),
            "deskpane:vd_mirror_unavailable" => self.vd_mirror_unavailable(),
            "deskpane:vd_restore_failed" => self.vd_restore_failed(),
            "deskpane:vd_timeout" => self.vd_timeout(),
            "deskpane:vd_detached" => self.vd_detached(),
            "deskpane:vd_in_use" => self.vd_in_use(),
            "deskpane:vd_busy" => self.vd_busy(),
            "deskpane:vd_cleanup_pending" => self.vd_cleanup_pending(),
            "deskpane:vd_only_display" => self.vd_only_display(),
            "deskpane:vd_failed" => self.vd_failed(),
            "deskpane:portal_video" => self.portal_video(),
            "deskpane:video_unavailable_host" => self.video_unavailable_host(),
            "deskpane:network_audio_required" => self.network_audio_required(),
            "deskpane:portal_audio" => self.portal_audio(),
            "deskpane:network_audio_unsupported" => self.network_audio_unsupported(),
            "deskpane:chroma_game_mode" => self.chroma_reason_game_mode(),
            "deskpane:chroma_encoder_unsupported" => self.chroma_reason_encoder_unsupported(),
            "deskpane:chroma_converter_unsupported" => self.chroma_reason_converter_unsupported(),
            "deskpane:chroma_init_failed" => self.chroma_reason_init_failed(),
            "deskpane:chroma_client_unsupported" => self.chroma_reason_client_unsupported(),
            "deskpane:chroma_host_unsupported" => self.chroma_reason_host_unsupported(),
            "deskpane:chroma_decode_fallback" => self.chroma_reason_decode_fallback(),
            "deskpane:encoder_wrong_vendor" => self.encoder_wrong_vendor(),
            "deskpane:encoder_disabled_by_preference" => self.encoder_disabled_by_preference(),
            "deskpane:encoder_in_cooldown" => self.encoder_in_cooldown(),
            "deskpane:encoder_not_implemented" => self.encoder_not_implemented(),
            "deskpane:encoder_runtime_missing" => self.encoder_runtime_missing(),
            "deskpane:encoder_api_unsupported" => self.encoder_api_unsupported(),
            "deskpane:encoder_codec_unsupported" => self.encoder_codec_unsupported(),
            "deskpane:encoder_format_unsupported" => self.encoder_format_unsupported(),
            "deskpane:encoder_resolution_unsupported" => self.encoder_resolution_unsupported(),
            "deskpane:encoder_fps_unsupported" => self.encoder_fps_unsupported(),
            "deskpane:encoder_session_limit" => self.encoder_session_limit(),
            "deskpane:encoder_param_invalid" => self.encoder_param_invalid(),
            "deskpane:encoder_param_unsupported" => self.encoder_param_unsupported(),
            "deskpane:encoder_device_lost" => self.encoder_device_lost(),
            "deskpane:encoder_timeout" => self.encoder_timeout(),
            "deskpane:encoder_output_mismatch" => self.encoder_output_mismatch(),
            "deskpane:encoder_qp_restore_failed" => self.encoder_qp_restore_failed(),
            "deskpane:encoder_config_invalid" => self.encoder_config_invalid(),
            "deskpane:encoder_backend_failed" => self.encoder_backend_failed(),
            // These two diagnostic strings came from the previous protocol implementation.
            "deskpane:macos_screen_recording" => self.macos_screen_recording_missing(),
            "deskpane:macos_accessibility" => self.macos_accessibility_missing(),
            "video streaming requires an iroh QUIC connection" => self.network_video_required(),
            "audio streaming requires an iroh QUIC connection" => self.network_audio_required(),
            // Sent as English text, see `plain_diagnostic`.
            _ => match PLAIN.iter().find(|id| Self::English.peer_message(id) == message) {
                Some(id) if self != Self::English => self.peer_message(id),
                _ => message,
            },
        }
    }
}

/// Newer than `diagnostic_ids`, so an earlier client would show the bare ID.
/// Hosts send their English text instead, which current clients translate.
const PLAIN: [&str; 13] = [
    "deskpane:sharing_timeout",
    "deskpane:sharing_portal_error",
    "deskpane:sharing_identity_error",
    "deskpane:sharing_incomplete",
    "deskpane:sharing_busy_elsewhere",
    "deskpane:sharing_no_frame",
    "deskpane:sharing_components",
    "deskpane:sharing_old_portal",
    "deskpane:sharing_setup_failed",
    "deskpane:system_sharing_required",
    "deskpane:system_sharing_failed",
    "deskpane:system_sharing_unsupported",
    "deskpane:system_sharing_connection_code",
];

pub fn plain_diagnostic(id: &str) -> &str {
    Language::English.peer_message(id)
}

#[cfg(test)]
mod tests {
    use super::{select, Language::*};

    #[test]
    fn peer_diagnostics_preserve_unrecognized_messages() {
        assert_eq!(
            super::peer_message("deskpane:kde_denied"),
            super::kde_denied()
        );
        let legacy = super::sharing_required();
        assert_eq!(super::peer_message(legacy), legacy);
        assert_eq!(super::peer_message("deskpane:future"), "deskpane:future");
    }

    #[test]
    fn plain_system_sharing_diagnostics_translate_in_all_languages() {
        for id in super::PLAIN {
            let wire = super::plain_diagnostic(id);
            assert!(!wire.starts_with("deskpane:"), "{id}: {wire}");
            for language in [English, Simplified, Traditional] {
                assert_eq!(language.peer_message(wire), language.peer_message(id));
                assert_ne!(language.peer_message(id), id);
                if language != English {
                    assert_ne!(language.peer_message(wire), wire);
                }
            }
        }
    }

    #[test]
    fn windows_input_diagnostics_use_the_viewers_language() {
        for language in [English, Simplified, Traditional] {
            for value in [
                super::WINDOWS_INPUT_UNAVAILABLE,
                "deskpane:input_unavailable",
            ] {
                assert_eq!(language.peer_message(value), language.input_unavailable());
            }
            let legacy = Simplified.input_unavailable();
            assert_eq!(language.peer_message(legacy), legacy);
        }
    }

    #[test]
    fn localized_clients_resolve_session_ids_in_their_own_language() {
        let id = "deskpane:invalid_token";
        for language in [English, Simplified, Traditional] {
            assert_eq!(
                language.peer_message(super::session_diagnostic(id, true)),
                language.invalid_token()
            );
        }
        assert_eq!(super::session_diagnostic(id, false), English.invalid_token());
    }

    #[test]
    fn chroma_diagnostics_resolve_in_all_languages() {
        for id in [
            "deskpane:chroma_game_mode",
            "deskpane:chroma_encoder_unsupported",
            "deskpane:chroma_converter_unsupported",
            "deskpane:chroma_init_failed",
            "deskpane:chroma_client_unsupported",
            "deskpane:chroma_host_unsupported",
            "deskpane:chroma_decode_fallback",
        ] {
            for language in [English, Simplified, Traditional] {
                let text = language.peer_message(super::session_diagnostic(id, true));
                assert!(!text.is_empty() && text != id, "{language:?}: {id}");
            }
            let english = super::session_diagnostic(id, false);
            assert_eq!(english, English.peer_message(id));
        }
    }

    #[test]
    fn encoder_diagnostic_ids_resolve_in_all_three_languages() {
        for id in [
            "deskpane:encoder_wrong_vendor",
            "deskpane:encoder_disabled_by_preference",
            "deskpane:encoder_in_cooldown",
            "deskpane:encoder_not_implemented",
            "deskpane:encoder_runtime_missing",
            "deskpane:encoder_api_unsupported",
            "deskpane:encoder_codec_unsupported",
            "deskpane:encoder_format_unsupported",
            "deskpane:encoder_resolution_unsupported",
            "deskpane:encoder_fps_unsupported",
            "deskpane:encoder_session_limit",
            "deskpane:encoder_param_invalid",
            "deskpane:encoder_param_unsupported",
            "deskpane:encoder_device_lost",
            "deskpane:encoder_timeout",
            "deskpane:encoder_output_mismatch",
            "deskpane:encoder_qp_restore_failed",
            "deskpane:encoder_config_invalid",
            "deskpane:encoder_backend_failed",
        ] {
            for language in [English, Simplified, Traditional] {
                let text = language.peer_message(id);
                assert_ne!(text, id, "{language:?}: unresolved {id}");
                assert!(!text.is_empty(), "{language:?}: empty {id}");
            }
        }
    }

    #[test]
    fn pairing_messages_use_the_localized_host_term() {
        for language in [English, Simplified, Traditional] {
            for message in [
                language.pair_host_first(),
                language.pairing_save_failed(),
                language.approval_choose(),
                language.panel_closed(),
            ] {
                assert!(message.contains(language.host()), "{language:?}: {message}");
                if language != English {
                    assert!(!message.contains(English.host()), "{language:?}: {message}");
                }
            }
        }
    }

    #[test]
    fn remote_app_diagnostics_resolve_in_all_three_languages() {
        for id in [
            "deskpane:app_audio_shared_process",
            "deskpane:app_audio_service_mode",
            "deskpane:app_window_elevated",
            "deskpane:app_window_protected",
            "deskpane:app_window_closed",
            "deskpane:app_window_minimized",
            "deskpane:app_window_unavailable",
            "deskpane:app_window_occluded",
            "deskpane:app_window_unfocused",
            "deskpane:app_capture_failed",
            "deskpane:app_launch_failed",
            "deskpane:app_launch_timeout",
            "deskpane:app_not_found",
            "deskpane:app_quit_unconfirmed",
            "deskpane:app_service_user_required",
            "deskpane:app_unsupported_host",
            "deskpane:app_disabled_clipboard",
            "deskpane:app_disabled_gamepad",
            "deskpane:app_disabled_shortcuts",
            "deskpane:app_disabled_virtual_display",
            "deskpane:app_disabled_file_clipboard",
        ] {
            for language in [English, Simplified, Traditional] {
                let text = language.peer_message(id);
                assert_ne!(text, id, "{language:?}: unresolved {id}");
                assert!(!text.is_empty(), "{language:?}: empty {id}");
            }
        }
    }

    #[test]
    fn preference_order_and_fallback() {
        assert_eq!(select("en", ["zh"]), English);
        assert_eq!(select("zh-Hans", ["zh-TW"]), Simplified);
        assert_eq!(select("zh-Hant", ["en"]), Traditional);
        assert_eq!(select("", ["es", "zh_TW.UTF-8", "en"]), Traditional);
        assert_eq!(select("", ["en-GB", "zh"]), English);
        assert_eq!(select("", ["", "C", "POSIX", "fr"]), English);
        assert_eq!(select("", Vec::<String>::new()), English);
        for tag in ["zh-TW", "zh-HK", "zh-MO", "zh-Hant-CN"] {
            assert_eq!(select("", [tag]), Traditional);
        }
        for tag in ["zh", "zh-SG", "zh-Hans-TW", "zh_CN.UTF-8"] {
            assert_eq!(select("", [tag]), Simplified);
        }
    }
}
