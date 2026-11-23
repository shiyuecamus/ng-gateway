//! The original Windows WLAN XML and UTF-16 wire adapters with admitted backing.

use super::input_failure;
use ng_gateway_error::{NGError, NGResult};
use ng_gateway_models::{domain::network::WifiConnectRequest, web::input::RequestInput};
use std::{fmt, iter, mem};

/// Keep the original template bytes while admitting its complete String first.
pub(super) fn xml(request: &RequestInput<WifiConnectRequest>) -> NGResult<String> {
    struct ByteCount(usize);
    impl fmt::Write for ByteCount {
        fn write_str(&mut self, value: &str) -> fmt::Result {
            self.0 = self.0.checked_add(value.len()).ok_or(fmt::Error)?;
            Ok(())
        }
    }
    let mut size = ByteCount(0);
    let hidden = request.hidden.unwrap_or(false);
    write_xml(
        &mut size,
        &request.ssid,
        request.password.as_deref(),
        hidden,
    )
    .map_err(|_| NGError::DataAdmission)?;
    request.reserve(size.0).map_err(input_failure)?;
    let mut value = String::new();
    value
        .try_reserve_exact(size.0)
        .map_err(|_| NGError::DataAdmission)?;
    if value.capacity() != size.0 {
        return Err(NGError::DataAdmission);
    }
    write_xml(
        &mut value,
        &request.ssid,
        request.password.as_deref(),
        hidden,
    )
    .map_err(|_| NGError::DataAdmission)?;
    Ok(value)
}

/// Preserve the native terminating NUL and exact UTF-16 code units.
pub(super) fn utf16<T>(request: &RequestInput<T>, value: &str) -> NGResult<Vec<u16>> {
    let count = value
        .encode_utf16()
        .count()
        .checked_add(1)
        .ok_or(NGError::DataAdmission)?;
    let bytes = count
        .checked_mul(mem::size_of::<u16>())
        .ok_or(NGError::DataAdmission)?;
    request.reserve(bytes).map_err(input_failure)?;
    let mut output = Vec::new();
    output
        .try_reserve_exact(count)
        .map_err(|_| NGError::DataAdmission)?;
    if output.capacity() != count {
        return Err(NGError::DataAdmission);
    }
    output.extend(value.encode_utf16().chain(iter::once(0)));
    Ok(output)
}

fn write_xml(
    output: &mut impl fmt::Write,
    ssid: &str,
    password: Option<&str>,
    hidden: bool,
) -> fmt::Result {
    let connection_mode = if hidden { "manual" } else { "auto" };
    let non_broadcast = if hidden { "true" } else { "false" };

    if let Some(pw) = password {
        write!(
            output,
            r#"<?xml version="1.0"?>
<WLANProfile xmlns="http://www.microsoft.com/networking/WLAN/profile/v1">
  <name>{ssid}</name>
  <SSIDConfig>
    <SSID><name>{ssid}</name></SSID>
    <nonBroadcast>{non_broadcast}</nonBroadcast>
  </SSIDConfig>
  <connectionType>ESS</connectionType>
  <connectionMode>{connection_mode}</connectionMode>
  <MSM>
    <security>
      <authEncryption>
        <authentication>WPA2PSK</authentication>
        <encryption>AES</encryption>
        <useOneX>false</useOneX>
      </authEncryption>
      <sharedKey>
        <keyType>passPhrase</keyType>
        <protected>false</protected>
        <keyMaterial>{pw}</keyMaterial>
      </sharedKey>
    </security>
  </MSM>
</WLANProfile>"#
        )
    } else {
        write!(
            output,
            r#"<?xml version="1.0"?>
<WLANProfile xmlns="http://www.microsoft.com/networking/WLAN/profile/v1">
  <name>{ssid}</name>
  <SSIDConfig>
    <SSID><name>{ssid}</name></SSID>
    <nonBroadcast>{non_broadcast}</nonBroadcast>
  </SSIDConfig>
  <connectionType>ESS</connectionType>
  <connectionMode>{connection_mode}</connectionMode>
  <MSM>
    <security>
      <authEncryption>
        <authentication>open</authentication>
        <encryption>none</encryption>
        <useOneX>false</useOneX>
      </authEncryption>
    </security>
  </MSM>
</WLANProfile>"#
        )
    }
}

#[cfg(test)]
mod native_input_tests {
    use super::*;
    use ng_gateway_error::web::WebError;
    use ng_gateway_runtime::admission::ByteBudget;

    fn input(
        original: &ByteBudget,
        ssid: &str,
        password: Option<&str>,
        hidden: bool,
    ) -> std::io::Result<RequestInput<WifiConnectRequest>> {
        crate::request_input_fixture::input(original, || WifiConnectRequest {
            ssid: ssid.to_owned(),
            password: password.map(str::to_owned),
            bssid: None,
            hidden: Some(hidden),
            interface_name: None,
            ip_config: None,
        })
    }

    #[test]
    fn original_open_and_psk_template_bytes_are_preserved() -> Result<(), Box<dyn std::error::Error>>
    {
        let original = ByteBudget::try_new(64 * 1024)?;
        let baseline = original.used_bytes();
        for (ssid, password, hidden, expected) in [
            (
                "open<&>\"",
                None,
                false,
                include_str!("wifi_profile/legacy-open.xml"),
            ),
            (
                "厂线<&>\"",
                Some("pa&ss"),
                true,
                include_str!("wifi_profile/legacy-psk.xml"),
            ),
        ] {
            let request = input(&original, ssid, password, hidden)?;
            let before = original.used_bytes();
            let actual = xml(&request)?;
            assert_eq!(actual.as_bytes(), expected.as_bytes());
            assert_eq!(original.used_bytes(), before + actual.capacity());
            drop(actual);
            drop(request);
            assert_eq!(original.used_bytes(), baseline);
        }
        Ok(())
    }

    #[test]
    fn native_utf16_keeps_surrogates_embedded_nul_and_terminator(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = ByteBudget::try_new(64 * 1024)?;
        let baseline = original.used_bytes();
        for value in ["", "plain", "厂线😀\0尾"] {
            let request = input(&original, "", None, false)?;
            let before = original.used_bytes();
            let actual = utf16(&request, value)?;
            let expected: Vec<u16> = value.encode_utf16().chain(iter::once(0)).collect();
            assert_eq!(actual, expected);
            assert_eq!(actual.capacity(), expected.len());
            assert_eq!(
                original.used_bytes(),
                before + actual.capacity() * mem::size_of::<u16>()
            );
            drop(actual);
            drop(request);
            assert_eq!(original.used_bytes(), baseline);
        }
        Ok(())
    }

    #[test]
    fn wire_backing_refuses_zero_quota_then_recovers_in_the_same_domain(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = ByteBudget::try_new(64 * 1024)?;
        let root = original.used_bytes();
        let request = input(&original, "", None, false)?;
        let baseline = original.used_bytes();
        let pressure = original
            .reserve(original.limit() - baseline)
            .ok_or("quota fixture")?;
        assert!(matches!(
            xml(&request),
            Err(NGError::WebError(WebError::TooManyRequests))
        ));
        assert!(matches!(
            utf16(&request, "😀"),
            Err(NGError::WebError(WebError::TooManyRequests))
        ));
        assert_eq!(original.used_bytes(), original.limit());
        drop(pressure);
        assert_eq!(original.used_bytes(), baseline);
        let profile = xml(&request)?;
        let wide = utf16(&request, &profile)?;
        assert_eq!(wide.last(), Some(&0));
        drop(wide);
        drop(profile);
        drop(request);
        assert_eq!(original.used_bytes(), root);
        Ok(())
    }
}
