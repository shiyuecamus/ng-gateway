//! Borrowed iw text projection; owned output is admitted before collection or text growth.

use super::{extract_channel_number, extract_frequency, iw_tokens, ApUsableChannel};
use crate::network::platform::settings_data;
use ng_gateway_domain::{
    domain::network::{WifiBand, WirelessInterfaceCapability},
    error::{NGError, NGResult},
    web::input::RequestInput,
};
use ng_gateway_runtime::{admission::ByteLease, allocation::Buffer};

/// A native phy information document is borrowed while actual output receivers own their quota.
pub(super) struct PhyInfo<'a> {
    /// Complete admitted command text; no second parser DOM or concatenated block is created.
    text: &'a str,
}

impl<'a> From<&'a str> for PhyInfo<'a> {
    fn from(text: &'a str) -> Self {
        Self { text }
    }
}

impl PhyInfo<'_> {
    /// Iterate the original contiguous supported-mode section without copying any field.
    fn mode_names(&self) -> impl Iterator<Item = &str> {
        let mut entered = false;
        self.text
            .lines()
            .map(str::trim)
            .scan((), move |_, line| {
                if line.starts_with(iw_tokens::SUPPORTED_MODES_HEADER) {
                    entered = true;
                    return Some(None);
                }
                if !entered {
                    return Some(None);
                }
                line.strip_prefix(iw_tokens::BULLET_PREFIX)
                    .map(|mode| Some(mode.trim()))
            })
            .flatten()
    }

    /// Admit the complete ordered mode array before each actual String copy.
    pub(super) fn modes(&self, receiving: &RequestInput<()>) -> NGResult<Vec<String>> {
        let mut modes = Buffer::try_with_capacity(
            receiving.origin().allocation_budget(),
            self.mode_names().count(),
        )
        .map_err(NGError::network_admission)?;
        for name in self.mode_names() {
            let name = text(receiving, name)?;
            modes
                .try_push_with(|| name)
                .map_err(NGError::network_admission)?;
        }
        modes
            .transfer(receiving.storage_credit())
            .map_err(NGError::network_admission)
    }

    /// Preserve the existing ordered 2.4/5/6GHz frequency projection with fixed bounded flags.
    pub(super) fn bands(&self, receiving: &RequestInput<()>) -> NGResult<Vec<WifiBand>> {
        let mut present = [false; 3];
        for line in self.text.lines().map(str::trim) {
            if !line.starts_with(iw_tokens::BULLET_PREFIX) || !line.contains("MHz") {
                continue;
            }
            match extract_frequency(line) {
                Some(2400..=2500) => present[0] = true,
                Some(5150..=5900) => present[1] = true,
                Some(5925..=7125) => present[2] = true,
                _ => {}
            }
        }
        let mut bands = Buffer::try_with_capacity(
            receiving.origin().allocation_budget(),
            present.iter().filter(|value| **value).count(),
        )
        .map_err(NGError::network_admission)?;
        for (index, band) in [WifiBand::Band2_4Ghz, WifiBand::Band5Ghz, WifiBand::Band6Ghz]
            .into_iter()
            .enumerate()
        {
            if present[index] {
                bands
                    .try_push_with(|| band)
                    .map_err(NGError::network_admission)?;
            }
        }
        bands
            .transfer(receiving.storage_credit())
            .map_err(NGError::network_admission)
    }

    /// Copy all public capability fields only after receiving data has been admitted.
    pub(super) fn receive(
        &self,
        receiving: &RequestInput<()>,
        interface: &str,
        phy: &str,
    ) -> NGResult<WirelessInterfaceCapability> {
        receiving.check().map_err(NGError::network_admission)?;
        Ok(WirelessInterfaceCapability {
            name: text(receiving, interface)?,
            phy: text(receiving, phy)?,
            supported_modes: self.modes(receiving)?,
            supports_sta_ap_concurrent: self.sta_ap_concurrent(),
            supported_bands: self.bands(receiving)?,
            current_mode: None,
        })
    }

    /// Each alternative must independently admit one managed interface and one exact AP type.
    pub(super) fn sta_ap_concurrent(&self) -> bool {
        let mut in_section = false;
        let mut start = None;
        let mut offset = 0;
        for line in self.text.split_inclusive('\n') {
            let position = offset;
            offset += line.len();
            let line = line.trim();
            if line == iw_tokens::COMBOS_NOT_SUPPORTED {
                return false;
            }
            if line.starts_with(iw_tokens::VALID_COMBOS_HEADER) {
                in_section = true;
                continue;
            }
            if !in_section {
                continue;
            }
            if line.starts_with('*') {
                if start
                    .is_some_and(|begin| Combination(&self.text[begin..position]).admits_sta_ap())
                {
                    return true;
                }
                start = Some(position);
            } else if start.is_some()
                && !line.is_empty()
                && !line.starts_with("#{")
                && !line.starts_with("total")
                && !line.starts_with("#channels")
                && !line.starts_with(',')
            {
                return start
                    .is_some_and(|begin| Combination(&self.text[begin..position]).admits_sta_ap());
            }
        }
        start.is_some_and(|begin| Combination(&self.text[begin..]).admits_sta_ap())
    }

    /// Filter every AP-usable channel using borrowed text and admit the complete result array.
    pub(super) fn channels(&self, receiving: &RequestInput<()>) -> NGResult<Vec<ApUsableChannel>> {
        let rows = || self.text.lines().filter_map(channel);
        let mut result =
            Buffer::try_with_capacity(receiving.origin().allocation_budget(), rows().count())
                .map_err(NGError::network_admission)?;
        for value in rows() {
            result
                .try_push_with(|| value)
                .map_err(NGError::network_admission)?;
        }
        result
            .transfer(receiving.storage_credit())
            .map_err(NGError::network_admission)
    }
}

/// One cfg80211 interface-combination alternative, not a union of independent alternatives.
struct Combination<'a>(&'a str);

impl Combination<'_> {
    /// Per-type limits and the total must both allow the two requested interface roles.
    fn admits_sta_ap(&self) -> bool {
        let mut remaining = self.0;
        let mut managed = false;
        let mut ap = false;
        while let Some(open) = remaining.find("#{") {
            let after = &remaining[open + 2..];
            let Some(close) = after.find('}') else {
                return false;
            };
            let names = &after[..close];
            let has_managed = names
                .split(',')
                .any(|mode| mode.trim().eq_ignore_ascii_case(iw_tokens::MODE_MANAGED));
            let has_ap = names
                .split(',')
                .any(|mode| mode.trim().eq_ignore_ascii_case(iw_tokens::MODE_AP));
            let Some(maximum) = limit(&after[close + 1..]) else {
                return false;
            };
            if maximum < u16::from(u8::from(has_managed)) + u16::from(u8::from(has_ap)) {
                return false;
            }
            managed |= has_managed;
            ap |= has_ap;
            remaining = &after[close + 1..];
        }
        let total = self
            .0
            .find("total")
            .and_then(|index| limit(&self.0[index + 5..]));
        let channels = self
            .0
            .find("#channels")
            .and_then(|index| limit(&self.0[index + 9..]));
        managed
            && ap
            && total.is_some_and(|total| total >= 2)
            && channels.is_some_and(|channels| channels >= 1)
    }
}

/// Kernel combination limits are u16; malformed or overflowing values do not grant capability.
fn limit(value: &str) -> Option<u16> {
    let digits = value.trim_start().strip_prefix("<=")?.trim_start();
    let end = digits
        .find(|value: char| !value.is_ascii_digit())
        .unwrap_or(digits.len());
    digits[..end].parse().ok()
}

/// A complete usable channel requires frequency, channel and absence of all original deny flags.
fn channel(line: &str) -> Option<ApUsableChannel> {
    let line = line.trim();
    if !line.starts_with(iw_tokens::BULLET_PREFIX) || !line.contains("MHz") {
        return None;
    }
    if ["disabled", "no ir", "radar", "passive"]
        .iter()
        .any(|flag| {
            line.as_bytes()
                .windows(flag.len())
                .any(|value| value.eq_ignore_ascii_case(flag.as_bytes()))
        })
    {
        return None;
    }
    let frequency = extract_frequency(line)?;
    let channel = extract_channel_number(line)?;
    let band = match frequency {
        2400..=2500 => WifiBand::Band2_4Ghz,
        5150..=5900 => WifiBand::Band5Ghz,
        5925..=7125 => WifiBand::Band6Ghz,
        _ => return None,
    };
    Some(ApUsableChannel {
        channel,
        frequency,
        band,
    })
}

/// Plain/native field copies enter the original request receipt before String allocation.
pub(super) fn text(receiving: &RequestInput<()>, value: &str) -> NGResult<String> {
    receiving
        .derive(|| {
            let mut credit = ByteLease::new(receiving.origin().allocation_budget().clone());
            let value = settings_data::text(&mut credit, value)?;
            Ok((value, credit))
        })
        .map(|value| value.into_parts().value)
        .map_err(NGError::network_admission)
}
