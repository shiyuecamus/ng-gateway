//! Complete native identity parsing; names alone never authorize interface deletion.

use std::str as std_str;
/// Identity confirmed by the successful create acknowledgement and a complete `iw info` reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Identity {
    /// A bounded kernel ifindex is used by the route-netlink activation request.
    pub ifindex: u32,
    /// The nl80211 wireless-device identifier is used for exact native deletion.
    pub wdev: u64,
}

impl Identity {
    /// Require one exact name, AP type, phy, ifindex and wdev; reject duplicate identities.
    pub fn parse(bytes: &[u8], name: &str, phy: &str) -> Option<Self> {
        let text = std_str::from_utf8(bytes).ok()?;
        let expected_phy = phy.strip_prefix("phy")?.parse::<u32>().ok()?;
        let mut interface = None;
        let mut ifindex = None;
        let mut wdev = None;
        let mut wiphy = None;
        let mut mode = None;
        for line in text.lines().map(str::trim) {
            if let Some(value) = line.strip_prefix("Interface ") {
                if interface.replace(value).is_some() {
                    return None;
                }
            } else if let Some(value) = line.strip_prefix("ifindex ") {
                if ifindex.replace(value.parse::<u32>().ok()?).is_some() {
                    return None;
                }
            } else if let Some(value) = line.strip_prefix("wdev ") {
                let value = u64::from_str_radix(value.strip_prefix("0x")?, 16).ok()?;
                if wdev.replace(value).is_some() {
                    return None;
                }
            } else if let Some(value) = line.strip_prefix("wiphy ") {
                if wiphy.replace(value.parse::<u32>().ok()?).is_some() {
                    return None;
                }
            } else if let Some(value) = line.strip_prefix("type ") {
                if mode.replace(value).is_some() {
                    return None;
                }
            }
        }
        let ifindex = ifindex.filter(|value| *value != 0 && *value <= i32::MAX as u32)?;
        // iw parses its wdev selector with strtoll. Never send an overflowing selector that
        // could be saturated or otherwise interpreted as a different wireless device.
        let wdev = wdev.filter(|value| *value != 0 && *value <= i64::MAX as u64)?;
        (interface == Some(name) && wiphy == Some(expected_phy) && mode == Some("AP"))
            .then_some(Self { ifindex, wdev })
    }
}
