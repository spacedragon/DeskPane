//! The texts of About for release and development builds.

use deskpane_gpui::ui::theme::{build_details, date_time, format_date_time};
use deskpane_i18n as tr;

// Alone in its process, because the language belongs to all of it.
#[test]
fn build_details_in_every_language() {
    let at = 1_797_668_343; // 2026-12-19 08:19:03 UTC
    let shanghai = chrono::FixedOffset::east_opt(8 * 3600).unwrap();
    let zoned = chrono::DateTime::from_timestamp(at, 0).unwrap().with_timezone(&shanghai);
    let local = || format_date_time(at);
    for (tag, date, released, modified) in [
        ("en", "Dec 19, 2026, 16:19", "Released ", "with uncommitted changes"),
        ("zh-Hans", "2026\u{5e74}12\u{6708}19\u{65e5} 16:19", "\u{53d1}\u{5e03}\u{4e8e} ", "\u{672a}\u{63d0}\u{4ea4}"),
        ("zh-Hant", "2026\u{5e74}12\u{6708}19\u{65e5} 16:19", "\u{767c}\u{5e03}\u{65bc} ", "\u{672a}\u{63d0}\u{4ea4}"),
    ] {
        tr::apply(tag);
        assert_eq!(date_time(&zoned), date);
        // A release says only that, whatever else is known.
        assert_eq!(build_details(Some(at), Some(1), true), format!("{released}{}", local()));
        let clean = build_details(None, Some(at), false);
        let changed = build_details(None, Some(at), true);
        assert!(clean.starts_with(tr::development_build()) && clean.contains(&local()));
        assert!(changed.contains(&local()) && changed.contains(modified) && !clean.contains(modified));
        assert_eq!(build_details(None, None, true), tr::development_build());
    }
}
