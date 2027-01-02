use deskpane_i18n as tr;
use chrono::{Local, TimeZone};
use gpui_kit::component::{Theme, ThemeMode};
use gpui_kit::*;

/// Exact design tokens from `docs/ui/README.md` §3.
pub mod tokens {
    use gpui_kit::{Hsla, Rgba, rgb, rgba};

    pub const BG: u32 = 0xFFFFFF;
    pub const SIDEBAR: u32 = 0xFAFAFA;
    pub const TITLEBAR_SESSION: u32 = 0xF4F4F5;
    pub const BORDER: u32 = 0xE4E4E7;
    pub const BORDER_SUBTLE: u32 = 0xF4F4F5;
    pub const FG: u32 = 0x18181B;
    pub const MUTED_FG: u32 = 0x71717A;
    pub const SECONDARY_FG: u32 = 0x52525B;
    pub const LIST_ACTIVE: u32 = 0xF0F0F2;

    pub const PRIMARY: u32 = 0x2563EB;
    pub const PRIMARY_HOVER: u32 = 0x1D4ED8;
    pub const PRIMARY_SOFT_BG: u32 = 0xEFF6FF;
    pub const PRIMARY_SOFT_BORDER: u32 = 0xBFDBFE;
    pub const CONTROL_TAG_BG: u32 = 0xDBEAFE;
    pub const CONTROL_TAG_FG: u32 = 0x1E40AF;

    pub const SUCCESS: u32 = 0x16A34A;
    pub const SUCCESS_BRIGHT: u32 = 0x4ADE80;
    pub const SUCCESS_TAG_BG: u32 = 0xDCFCE7;
    pub const SUCCESS_TAG_FG: u32 = 0x166534;

    pub const WARNING: u32 = 0xD97706;
    pub const WARNING_BRIGHT: u32 = 0xFBBF24;
    pub const WARNING_BG: u32 = 0xFFFBEB;
    pub const WARNING_BORDER: u32 = 0xFDE68A;
    pub const WARNING_FG: u32 = 0x92400E;

    pub const DANGER: u32 = 0xDC2626;
    pub const DANGER_FG: u32 = 0xB91C1C;
    pub const DANGER_BORDER: u32 = 0xFECACA;

    pub const VIDEO_SURFACE: u32 = 0x0F1420;
    pub const VIDEO_BLACK: u32 = 0x000000;

    pub fn c(hex: u32) -> Rgba {
        rgb(hex)
    }

    pub fn hud_bg() -> Rgba {
        rgba(0x18181BD1) // rgba(24, 24, 27, 0.82)
    }

    pub fn hud_pill_bg() -> Rgba {
        rgba(0x18181BC7) // rgba(24, 24, 27, 0.78)
    }

    pub fn hud_border() -> Rgba {
        rgba(0xFFFFFF1F) // rgba(255, 255, 255, 0.12)
    }

    pub fn hero_scrim() -> Rgba {
        rgba(0x090B106B) // rgba(9, 11, 16, 0.42) — lets lightly-frosted preview read clearly
    }

    pub fn primary_hsla() -> Hsla {
        rgb(PRIMARY).into()
    }
}

/// Applies the DeskPane light theme tokens onto `gpui-kit`'s global `Theme`.
pub fn apply_deskpane_theme(cx: &mut App) {
    Theme::change(ThemeMode::Light, None, cx);
    let theme = Theme::global_mut(cx);
    theme.colors.background = rgb(tokens::BG).into();
    theme.colors.foreground = rgb(tokens::FG).into();
    theme.colors.sidebar = rgb(tokens::SIDEBAR).into();
    theme.colors.border = rgb(tokens::BORDER).into();
    theme.colors.muted_foreground = rgb(tokens::MUTED_FG).into();
    theme.colors.secondary_foreground = rgb(tokens::SECONDARY_FG).into();
    theme.colors.list_active = rgb(tokens::LIST_ACTIVE).into();
    theme.colors.primary = rgb(tokens::PRIMARY).into();
    theme.colors.primary_hover = rgb(tokens::PRIMARY_HOVER).into();
    theme.colors.primary_foreground = rgb(0xFFFFFF).into();
    theme.colors.success = rgb(tokens::SUCCESS).into();
    theme.colors.danger = rgb(tokens::DANGER).into();
    theme.colors.danger_foreground = rgb(0xFFFFFF).into();
}

/// Renders the DeskPane logo: two offset rounded rectangles (`#2563EB` + `#18181B`) per spec §6.
pub fn deskpane_logo(size_px: f32) -> impl IntoElement {
    let scale = size_px / 26.0;
    div()
        .relative()
        .w(px(size_px))
        .h(px(size_px))
        .flex_shrink_0()
        .child(
            div()
                .absolute()
                .left(px(1.0 * scale))
                .top(px(4.0 * scale))
                .w(px(17.0 * scale))
                .h(px(13.0 * scale))
                .rounded(px(3.0 * scale))
                .bg(rgb(tokens::PRIMARY)),
        )
        .child(
            div()
                .absolute()
                .left(px(8.0 * scale))
                .top(px(9.0 * scale))
                .w(px(17.0 * scale))
                .h(px(13.0 * scale))
                .rounded(px(3.0 * scale))
                .bg(rgb(tokens::FG)),
        )
}

pub fn status_dot(hex: u32, size_px: f32) -> impl IntoElement {
    div()
        .w(px(size_px))
        .h(px(size_px))
        .rounded(px(size_px * 0.5))
        .bg(rgb(hex))
        .flex_shrink_0()
}

pub fn format_duration_hms(total_secs: u64) -> String {
    let h = total_secs / 3600;
    let m = (total_secs % 3600) / 60;
    let s = total_secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

/// Formats session duration per spec §11: hours and minutes, minutes only, or less than one minute.
pub fn format_duration(total_secs: u64) -> String {
    let mins = total_secs / 60;
    if mins == 0 {
        return tr::seconds(total_secs.max(1));
    }
    let hours = mins / 60;
    let rem_mins = mins % 60;
    if hours > 0 {
        if rem_mins > 0 {
            tr::hours_minutes(hours, rem_mins)
        } else {
            tr::hours(hours)
        }
    } else {
        tr::minutes(rem_mins)
    }
}

/// Formats relative timestamp per spec §11: today or yesterday with the time, otherwise `12-12 20:31`.
pub fn format_relative_time(unix_secs: i64) -> String {
    let Some(dt) = Local.timestamp_opt(unix_secs, 0).single() else {
        return tr::just_now().to_string();
    };
    let now = Local::now();
    let days = (now.date_naive() - dt.date_naive()).num_days();
    if days == 0 {
        tr::today(dt.format("%H:%M"))
    } else if days == 1 {
        tr::yesterday(dt.format("%H:%M"))
    } else {
        dt.format("%m-%d %H:%M").to_string()
    }
}

/// Date and time in the time zone of this computer and the chosen language.
pub fn format_date_time(unix_secs: i64) -> String {
    Local
        .timestamp_opt(unix_secs, 0)
        .single()
        .map_or_else(String::new, |at| date_time(&at))
}

pub fn date_time<Z: TimeZone>(at: &chrono::DateTime<Z>) -> String
where
    Z::Offset: std::fmt::Display,
{
    // English names the month, Chinese numbers it.
    let month = if tr::current() == tr::Language::English { "%b" } else { "%-m" };
    tr::date_time(at.format("%Y"), at.format(month), at.format("%-d"), at.format("%H:%M"))
}

/// What stands behind the version in About.
pub fn build_details(released: Option<i64>, committed: Option<i64>, modified: bool) -> String {
    let when = |at: i64| format_date_time(at);
    match (released, committed) {
        (Some(at), _) => tr::released_at(when(at)),
        (None, Some(at)) if modified => tr::development_modified(when(at)),
        (None, Some(at)) => tr::development_committed(when(at)),
        (None, None) => tr::development_build().into(),
    }
}
