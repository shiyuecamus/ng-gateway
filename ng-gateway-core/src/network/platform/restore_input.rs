//! Original AP environment bytes, interface projections, and borrowed native env views.

use super::settings_data;
use crate::network::ap_config::current::CurrentApFiles;
use ng_gateway_domain::{
    error::{NGError, NGResult},
    web::input::RequestInput,
};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::{BackingOwner, Buffer},
};
use std::io::{ErrorKind as StdErrorKind, Result as StdResult};

pub(super) struct RestoreInput {
    environment: BackingOwner<String, ByteLease>,
    pub(super) sta_interface: String,
    _fields: ByteLease,
}

impl RestoreInput {
    pub(super) fn read(context: &RequestInput<()>, directory: &str) -> NGResult<Self> {
        let environment = CurrentApFiles::read_environment(context, directory)?;
        let mut credit = ByteLease::new(context.origin().allocation_budget().clone());
        let sta_interface = settings_data::text(
            &mut credit,
            Self::value(&environment, "STA_IFACE").unwrap_or_default(),
        )
        .map_err(NGError::network_admission)?;
        Ok(Self {
            environment,
            sta_interface,
            _fields: credit,
        })
    }

    fn value<'a>(text: &'a str, name: &str) -> Option<&'a str> {
        text.lines().find_map(|line| {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                return None;
            }
            let (key, value) = line.split_once('=')?;
            (key.trim() == name).then(|| value.trim().trim_matches('"'))
        })
    }

    /// Preserve original per-line env assignment behavior, including whitespace/duplicates,
    /// followed by the original final DEFER_NM_HANDOFF override.
    pub(super) fn environment<'a>(
        &'a self,
        original: &ByteBudget,
    ) -> StdResult<Buffer<(&'a str, &'a str)>> {
        if !self.environment.retained().is_admitted_by(original) {
            return Err(StdErrorKind::InvalidInput.into());
        }
        let assignments = || {
            self.environment.lines().filter_map(|line| {
                let line = line.trim();
                if line.is_empty() || line.starts_with('#') {
                    return None;
                }
                let (key, value) = line.split_once('=')?;
                Some((key, value.trim_matches('"')))
            })
        };
        let count = assignments()
            .count()
            .checked_add(1)
            .ok_or(StdErrorKind::OutOfMemory)?;
        let mut values = Buffer::try_with_capacity(original, count)?;
        for value in assignments() {
            values.try_push_with(|| value)?;
        }
        values.try_push_with(|| ("DEFER_NM_HANDOFF", "true"))?;
        Ok(values)
    }
}

#[cfg(test)]
mod native_input_tests {
    use super::*;
    use crate::{network::ap_config, request_input_fixture};
    use std::{error::Error as StdError, fs, io::ErrorKind as StdErrorKind};

    #[test]
    fn original_env_first_key_views_duplicates_and_override_are_preserved(
    ) -> Result<(), Box<dyn StdError>> {
        let original = ByteBudget::try_new(128 * 1024)?;
        let context = request_input_fixture::input(&original, || ())?;
        let before = original.used_bytes();
        let temp = tempfile::tempdir()?;
        fs::write(temp.path().join(ap_config::AP_ENV_FILE), b"# ignored\nSTA_IFACE = \" wlan0 \"\nSTA_IFACE=wlan9\nAP_IFACE=\"ap0\"\nDUP=first\nDUP=second\nA=\" spaced \"\nDEFER_NM_HANDOFF=false\nnot-an-assignment\n")?;
        let directory = temp.path().to_str().ok_or("fixture path is not UTF-8")?;
        let input = RestoreInput::read(&context, directory)?;
        assert_eq!(input.sta_interface, " wlan0 ");
        let views = input.environment(&original)?;
        assert_eq!(&views[views.len() - 1], &("DEFER_NM_HANDOFF", "true"));
        let duplicates: Vec<_> = views
            .iter()
            .filter(|(key, _)| *key == "DUP")
            .copied()
            .collect();
        assert_eq!(duplicates, vec![("DUP", "first"), ("DUP", "second")]);
        assert!(views.contains(&("A", " spaced ")));
        assert!(views.contains(&("AP_IFACE", "ap0")));
        drop(views);
        drop(input);
        assert_eq!(original.used_bytes(), before);
        Ok(())
    }

    #[test]
    fn env_receiving_refusal_preserves_source_and_same_domain_recovers(
    ) -> Result<(), Box<dyn StdError>> {
        let original = ByteBudget::try_new(128 * 1024)?;
        let context = request_input_fixture::input(&original, || ())?;
        let temp = tempfile::tempdir()?;
        fs::write(
            temp.path().join(ap_config::AP_ENV_FILE),
            b"STA_IFACE=wlan0\nAP_IFACE=ap0\n",
        )?;
        let input = RestoreInput::read(
            &context,
            temp.path().to_str().ok_or("fixture path is not UTF-8")?,
        )?;
        let pressure = original
            .reserve(original.limit() - original.used_bytes())
            .ok_or("env pressure fixture")?;
        let used = original.used_bytes();
        assert!(input.environment(&original).is_err());
        assert_eq!(input.sta_interface, "wlan0");
        assert_eq!(original.used_bytes(), used);
        drop(pressure);
        let views = input.environment(&original)?;
        assert!(views.contains(&("STA_IFACE", "wlan0")));
        let foreign = ByteBudget::try_new(128 * 1024)?;
        assert!(input
            .environment(&foreign)
            .is_err_and(|error| error.kind() == StdErrorKind::InvalidInput));
        Ok(())
    }

    #[test]
    fn missing_and_invalid_utf8_environment_keep_original_empty_defaults(
    ) -> Result<(), Box<dyn StdError>> {
        let original = ByteBudget::try_new(128 * 1024)?;
        let context = request_input_fixture::input(&original, || ())?;
        let temp = tempfile::tempdir()?;
        let directory = temp.path().to_str().ok_or("fixture path is not UTF-8")?;
        let missing = RestoreInput::read(&context, directory)?;
        assert!(missing.sta_interface.is_empty());
        assert_eq!(
            &*missing.environment(&original)?,
            &[("DEFER_NM_HANDOFF", "true")]
        );
        fs::write(temp.path().join(ap_config::AP_ENV_FILE), [0xff, 0xfe])?;
        let invalid = RestoreInput::read(&context, directory)?;
        assert!(invalid.sta_interface.is_empty());
        Ok(())
    }
}
