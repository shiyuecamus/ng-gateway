//! Isolated SystemConfiguration service selection through the actual native mapper.

use super::{service_map, CFString, SCPreferences};
use crate::request_input_fixture;
use ng_gateway_runtime::admission::ByteBudget;
use std::{error::Error, fs};

/// Both platform Boolean values come from a disposable absolute preference file.
#[test]
fn maps_only_enabled_services() -> Result<(), Box<dyn Error>> {
    const PREFERENCES: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>NetworkServices</key>
	<dict>
		<key>ng-foundation-disabled</key>
		<dict>
			<key>Interface</key>
			<dict>
				<key>DeviceName</key>
				<string>ngp01b</string>
				<key>Hardware</key>
				<string>Ethernet</string>
				<key>Type</key>
				<string>Ethernet</string>
				<key>UserDefinedName</key>
				<string>Private disabled Ethernet</string>
			</dict>
			<key>UserDefinedName</key>
			<string>Private disabled Ethernet</string>
			<key>__INACTIVE__</key>
			<true/>
		</dict>
		<key>ng-foundation-enabled</key>
		<dict>
			<key>Interface</key>
			<dict>
				<key>DeviceName</key>
				<string>ngp01a</string>
				<key>Hardware</key>
				<string>Ethernet</string>
				<key>Type</key>
				<string>Ethernet</string>
				<key>UserDefinedName</key>
				<string>私有 Ethernet 🦀</string>
			</dict>
			<key>UserDefinedName</key>
			<string>私有 Ethernet 🦀</string>
		</dict>
	</dict>
</dict>
</plist>
"#;
    let directory = tempfile::tempdir()?;
    let path = directory
        .path()
        .canonicalize()?
        .join("service-fixture.plist");
    fs::write(&path, PREFERENCES.as_bytes())?;
    let name = CFString::new("ng-gateway-private-service-regression");
    let path_text = CFString::new(path.to_str().ok_or("Non-UTF-8 fixture path")?);
    let original = ByteBudget::try_new(64 * 1024)?;
    let baseline = original.used_bytes();
    let receiving = request_input_fixture::input(&original, || ())?;
    let map = {
        let prefs = SCPreferences::group(&name, &path_text);
        service_map(&prefs, &receiving)?
    };

    assert_eq!(map.len(), 1);
    let enabled = map
        .get("ngp01a")
        .ok_or("The enabled service must enter the real native map")?;
    assert_eq!(enabled.service_name, "私有 Ethernet 🦀");
    assert!(!map.contains_key("ngp01b"));
    assert_eq!(fs::read(path)?, PREFERENCES.as_bytes());
    assert!(original.used_bytes() > baseline);
    drop(map);
    drop(receiving);
    assert_eq!(original.used_bytes(), baseline);
    Ok(())
}
