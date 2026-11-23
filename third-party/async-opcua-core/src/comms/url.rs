// OPCUA for Rust
// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2017-2024 Adam Lock

//! Provides functions for parsing Urls from strings.

use std::{error::Error as StdError, fmt};

use tracing::error;
use url::Url;

use opcua_types::status_code::StatusCode;

/// Scheme for OPC-UA TCP.
pub const OPC_TCP_SCHEME: &str = "opc.tcp";

/// Creates a `Url` from the input string, supplying a default port if necessary.
fn opc_url_from_str(s: &str) -> Result<Url, url::ParseError> {
    Url::parse(s)
        .map(|mut url| {
            if url.port().is_none() {
                // If no port is supplied, then treat it as the default port 4840
                let _ = url.set_port(Some(crate::constants::DEFAULT_OPC_UA_SERVER_PORT));
            }
            url
        })
        .inspect_err(|err| {
            error!("Cannot parse url \"{}\", error = {:?}", s, err);
        })
}

/// Replace the hostname in the supplied url and return a new url
pub fn url_with_replaced_hostname(url: &str, hostname: &str) -> Result<String, url::ParseError> {
    let mut url = opc_url_from_str(url)?;
    url.set_host(Some(hostname))?;
    Ok(url.into())
}

/// Test if the two urls match except for the hostname. Can be used by a server whose endpoint doesn't
/// exactly match the incoming connection, e.g. 127.0.0.1 vs localhost.
pub fn url_matches_except_host(url1: &str, url2: &str) -> bool {
    if let Ok(url1) = opc_url_from_str(url1) {
        if let Ok(url2) = opc_url_from_str(url2) {
            return url1.scheme() == url2.scheme() // Scheme must match
                && url1.path().trim_end_matches("/") == url2.path().trim_end_matches("/") // Path must match, except for trailing /
                && url1.query() == url2.query() // Scheme and query must match, most OPC-UA endpoints won't have these.
                && url1.fragment() == url2.fragment();
        } else {
            error!("Cannot parse url \"{}\"", url2);
        }
    } else {
        error!("Cannot parse url \"{}\"", url1);
    }
    false
}

/// Takes an endpoint url and strips off the path and args to leave just the protocol, host & port.
pub fn server_url_from_endpoint_url(
    endpoint_url: &str,
) -> std::result::Result<String, url::ParseError> {
    opc_url_from_str(endpoint_url).map(|mut url| {
        url.set_query(None);
        if let Some(port) = url.port() {
            // If the port is the default, strip it so the url string omits it.
            if port == crate::constants::DEFAULT_OPC_UA_SERVER_PORT {
                let _ = url.set_port(None);
            }
        }
        url.into()
    })
}

/// Check if this is an OPC-UA TCP URL.
pub fn is_opc_ua_binary_url(url: &str) -> bool {
    if let Ok(url) = opc_url_from_str(url) {
        url.scheme() == OPC_TCP_SCHEME
    } else {
        false
    }
}

/// Error returned when getting host name from URL.
#[derive(Debug)]
pub enum HostnameFromUrlError {
    /// URL failed to parse.
    Parse(url::ParseError),
    /// Host is not present in URL.
    MissingHost,
}

impl fmt::Display for HostnameFromUrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse(error) => write!(f, "Failed to parse URL: {error}"),
            Self::MissingHost => f.write_str("URL missing host"),
        }
    }
}
impl StdError for HostnameFromUrlError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Parse(error) => Some(error),
            Self::MissingHost => None,
        }
    }
}

impl From<url::ParseError> for HostnameFromUrlError {
    fn from(value: url::ParseError) -> Self {
        Self::Parse(value)
    }
}

/// Get the hostname from the given URL.
pub fn hostname_from_url(url: &str) -> Result<String, HostnameFromUrlError> {
    // Validate and split out the endpoint we have
    let url = Url::parse(url)?;
    if let Some(host) = url.host_str() {
        Ok(host.to_string())
    } else {
        Err(HostnameFromUrlError::MissingHost)
    }
}

/// Get the hostname and port from the given URL, defaulting to `default_port`.
pub fn hostname_port_from_url(url: &str, default_port: u16) -> Result<(String, u16), StatusCode> {
    // Validate and split out the endpoint we have
    let url = Url::parse(url).map_err(|_| StatusCode::BadTcpEndpointUrlInvalid)?;

    if url.scheme() != OPC_TCP_SCHEME || !url.has_host() {
        Err(StatusCode::BadTcpEndpointUrlInvalid)
    } else {
        let host = url.host_str().ok_or(StatusCode::BadTcpEndpointUrlInvalid)?;
        let port = url.port().unwrap_or(default_port);
        Ok((host.to_string(), port))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_scheme() {
        assert!(is_opc_ua_binary_url("opc.tcp://foo/xyz"));
        assert!(is_opc_ua_binary_url(
            "opc.tcp://[FEDC:BA98:7654:3210:FEDC:BA98:7654:3210]:80/xyz"
        ));
        assert!(!is_opc_ua_binary_url("http://foo/xyz"));
    }

    #[test]
    fn url_matches_test() {
        assert!(url_matches_except_host(
            "opc.tcp://localhost/xyz",
            "opc.tcp://127.0.0.1/xyz"
        ));
        assert!(!url_matches_except_host(
            "opc.tcp://localhost/xyz",
            "opc.tcp://127.0.0.1/abc"
        ));
    }

    #[test]
    fn server_url_from_endpoint_url_test() {
        assert_eq!(
            "opc.tcp://localhost",
            server_url_from_endpoint_url("opc.tcp://localhost").unwrap()
        );
        assert_eq!(
            "opc.tcp://localhost",
            server_url_from_endpoint_url("opc.tcp://localhost:4840").unwrap()
        );
        assert_eq!(
            "opc.tcp://localhost:4841",
            server_url_from_endpoint_url("opc.tcp://localhost:4841").unwrap()
        );
        assert_eq!(
            "opc.tcp://localhost/xyz/abc",
            server_url_from_endpoint_url("opc.tcp://localhost/xyz/abc?1").unwrap()
        );
        assert_eq!(
            "opc.tcp://localhost:999/xyz/abc",
            server_url_from_endpoint_url("opc.tcp://localhost:999/xyz/abc?1").unwrap()
        );
    }

    #[test]
    fn url_with_replaced_hostname_test() {
        assert_eq!(
            url_with_replaced_hostname("opc.tcp://foo:123/x", "foo").unwrap(),
            "opc.tcp://foo:123/x"
        );
        assert_eq!(
            url_with_replaced_hostname("opc.tcp://foo:123/x", "bar").unwrap(),
            "opc.tcp://bar:123/x"
        );
        assert_eq!(
            url_with_replaced_hostname("opc.tcp://localhost:123/x", "127.0.0.1").unwrap(),
            "opc.tcp://127.0.0.1:123/x"
        );
    }
    /// Endpoint host replacement must reject invalid host input rather than silently keep the old target.
    #[test]
    fn invalid_replacement_hostname_returns_actual_parse_error() {
        assert!(
            url_with_replaced_hostname("opc.tcp://original:4840/path", "invalid host").is_err()
        );
    }
    /// URL errors preserve typed causes while transport-specific host/port projection stays fail-closed.
    #[test]
    fn hostname_error_preserves_typed_parse_cause_and_existing_status_projection(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let error = hostname_from_url("not a URL").expect_err("malformed endpoint");
        assert!(std::error::Error::source(&error).is_some());
        assert!(error.to_string().starts_with("Failed to parse URL:"));
        let missing =
            hostname_from_url("urn:ng:no-host").expect_err("non-hierarchical URI has no host");
        assert!(matches!(missing, HostnameFromUrlError::MissingHost));
        assert!(std::error::Error::source(&missing).is_none());
        assert_eq!(
            hostname_port_from_url("urn:ng:no-host", 4840),
            Err(StatusCode::BadTcpEndpointUrlInvalid)
        );
        assert_eq!(
            hostname_port_from_url("opc.tcp://gateway/path", 4840)?,
            ("gateway".to_owned(), 4840)
        );
        Ok(())
    }
}

/// Endpoint text retains its actual original owner, including a projected immutable endpoint.
/// Transport/verifier logic retains responsibility for accepting the URL's protocol semantics.
#[derive(Clone)]
pub struct EndpointUrl {
    value: EndpointUrlValue,
}

#[derive(Clone)]
enum EndpointUrlValue {
    Static(&'static str),
    Text(opcua_types::admission::shared::SharedDecoded<opcua_types::UAString>),
    Endpoint(opcua_types::admission::shared::SharedDecoded<opcua_types::EndpointDescription>),
}

impl EndpointUrl {
    /// Copy text only after admitting its exact backing and shared owner in the supplied domain.
    pub fn new(
        text: &str,
        scope: opcua_types::admission::DecodeScope,
    ) -> opcua_types::EncodingResult<Self> {
        let value = opcua_types::admission::shared::SharedDecoded::build(scope, |scope| {
            opcua_types::UAString::copy_from(text, scope)
        })?;
        Ok(Self {
            value: EndpointUrlValue::Text(value),
        })
    }

    /// Check original owned-byte authority; immutable static text has no independent allocation.
    pub fn is_admitted_by(&self, budget: &ng_gateway_runtime::admission::ByteBudget) -> bool {
        match &self.value {
            EndpointUrlValue::Static(_) => true,
            EndpointUrlValue::Text(value) => value.is_admitted_by(budget),
            EndpointUrlValue::Endpoint(value) => value.is_admitted_by(budget),
        }
    }
}

impl From<&'static str> for EndpointUrl {
    fn from(value: &'static str) -> Self {
        Self {
            value: EndpointUrlValue::Static(value),
        }
    }
}

impl From<opcua_types::admission::shared::SharedDecoded<opcua_types::EndpointDescription>>
    for EndpointUrl
{
    fn from(
        value: opcua_types::admission::shared::SharedDecoded<opcua_types::EndpointDescription>,
    ) -> Self {
        Self {
            value: EndpointUrlValue::Endpoint(value),
        }
    }
}

impl From<opcua_types::admission::Decoded<opcua_types::UAString>> for EndpointUrl {
    fn from(value: opcua_types::admission::Decoded<opcua_types::UAString>) -> Self {
        Self {
            value: EndpointUrlValue::Text(opcua_types::admission::shared::SharedDecoded::from(
                value,
            )),
        }
    }
}

impl AsRef<str> for EndpointUrl {
    fn as_ref(&self) -> &str {
        match &self.value {
            EndpointUrlValue::Static(value) => value,
            EndpointUrlValue::Text(value) => value.as_ref().as_ref(),
            EndpointUrlValue::Endpoint(value) => value.endpoint_url.as_ref(),
        }
    }
}

impl std::fmt::Debug for EndpointUrl {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("EndpointUrl")
            .finish_non_exhaustive()
    }
}

impl std::fmt::Display for EndpointUrl {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.as_ref())
    }
}

#[cfg(test)]
mod endpoint_owner_tests {
    use super::*;
    use opcua_types::{
        admission::{shared::SharedDecoded, DecodeScope, Decoded},
        EndpointDescription,
    };

    #[test]
    fn endpoint_projection_clones_at_full_quota_without_copying_any_retained_field(
    ) -> opcua_types::EncodingResult<()> {
        let budget = {
            let root = ng_gateway_runtime::admission::ByteBudget::control_bytes()
                .expect("test root layout");
            ng_gateway_runtime::admission::ByteBudget::try_new(
                root.checked_add(65536).expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let mut source = EndpointDescription::from("opc.tcp://127.0.0.1:4840/");
        source.server_certificate = opcua_types::ByteString::from(vec![7; 32768]);
        let owned = SharedDecoded::from(Decoded::cloned(&source, DecodeScope::new(&budget))?);
        let original = owned.endpoint_url.as_ref().as_ptr();
        let retained = budget.used_bytes();
        let full = budget
            .reserve(budget.limit() - retained)
            .ok_or(opcua_types::StatusCode::BadInternalError)?;
        let url = EndpointUrl::from(owned);
        let observer = url.clone();
        assert_eq!(url.as_ref().as_ptr(), original);
        assert_eq!(budget.used_bytes(), budget.limit());
        drop(url);
        drop(full);
        assert_eq!(budget.used_bytes(), retained);
        drop(observer);
        assert_eq!(
            budget.used_bytes(),
            ng_gateway_runtime::admission::ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
