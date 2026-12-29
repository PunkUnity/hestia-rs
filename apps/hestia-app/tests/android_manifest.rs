/// The value of `attribute`, up to the closing quote.
fn list<'a>(text: &'a str, attribute: &str) -> Vec<&'a str> {
    let (_, value) = text.split_once(attribute).unwrap();
    value.split('"').next().unwrap().split('|').collect()
}

/// A change that is missing there ends the stream: Android recreates the
/// activity for it.
#[test]
fn a_system_setting_does_not_recreate_the_activity() {
    let handled = list(
        include_str!("../android/AndroidManifest.xml"),
        "android:configChanges=\"",
    );
    // Every change Android 14 knows, but for the SIM card's country and network.
    for change in [
        "colorMode",
        "density",
        "fontScale",
        "fontWeightAdjustment",
        "grammaticalGender",
        "keyboard",
        "keyboardHidden",
        "layoutDirection",
        "locale",
        "navigation",
        "orientation",
        "screenLayout",
        "screenSize",
        "smallestScreenSize",
        "touchscreen",
        "uiMode",
    ] {
        assert!(handled.contains(&change), "{change}");
    }
    assert_eq!(handled, list(include_str!("../Cargo.toml"), "config_changes = \""));
}
