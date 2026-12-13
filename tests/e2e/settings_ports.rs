//! Ports is a native-only view. Drive the Settings shortcut through the Rune test harness.
use dev_console_ui_tests::Profile;

#[test]
fn general_settings_opens_ports_without_losing_unsaved_changes() {
    let profile = Profile::new("settings-ports");
    let mut library = profile.library();
    library.apply(|state| state.ports_sources.list = |_| Ok(Vec::new()));

    assert!(library.press("settings"));
    assert_eq!(
        library.label_of("settings-ports").as_deref(),
        Some("Open Ports")
    );
    assert!(library.press("autostart"));
    library.press("settings-ports");
    assert!(library.has("settings-unsaved"));
    assert!(!library.state().ports.open);

    assert!(library.press("autostart"));
    assert!(library.press("settings-ports"));
    assert!(!library.has("settings-panel"));
    assert!(library.has("ports-view"));
    assert!(library.has("ports-empty"));
}
