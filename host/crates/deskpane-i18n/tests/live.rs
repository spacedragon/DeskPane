//! Keep the process-wide language isolated from tests that assume English.
use deskpane_i18n::{self as tr, Language};

#[test]
fn live_changes_replace_the_startup_language_and_follow_system_again() {
    tr::initialize("");
    let system = tr::current();
    tr::apply("en");
    let english = tr::app_settings();
    assert_eq!(tr::current(), Language::English);
    tr::apply("zh-Hans");
    assert_eq!(tr::current(), Language::Simplified);
    let simplified = tr::app_settings();
    assert_ne!(simplified, english);
    tr::apply("zh-Hant");
    assert_eq!(tr::current(), Language::Traditional);
    assert_ne!(tr::app_settings(), simplified);
    assert_ne!(tr::app_settings(), english);
    tr::apply("");
    assert_eq!(tr::current(), system);
}
