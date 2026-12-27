//! Part 6 string identity used by both the engineering inventory and the
//! actual client. A namespace array index other than zero is session-local.
use base64::{engine::general_purpose::STANDARD, Engine as _};
use percent_encoding::{percent_decode_str, utf8_percent_encode, AsciiSet, CONTROLS};
use std::{
    borrow::Cow,
    fmt::{Display, Formatter, Result as FmtResult},
};
use thiserror::Error;
use uuid::Uuid;

/// Namespace zero has this fixed identity in every OPC UA server.
pub const STANDARD_NAMESPACE_URI: &str = "http://opcfoundation.org/UA/";
const URI_DELIMITERS: &AsciiSet = &CONTROLS.add(b'%').add(b';');

/// A stable identity never uses a remote server selector.
#[derive(Debug, Clone, Copy, Error, PartialEq, Eq)]
pub enum InvalidReference {
    /// Session-local or remote address.
    #[error("use a namespace URI for the local server instead of a session index")]
    Namespace,
    /// URI escaped incorrectly or empty.
    #[error("invalid OPC UA namespace URI or escape")]
    Uri,
    /// Not a complete typed identifier.
    #[error("invalid or empty OPC UA identifier")]
    Identifier,
    /// Namespace-zero null targets are never addressable.
    #[error("null OPC UA node is not a target")]
    Null,
}

/// A validated, decoded namespace URI. Do not normalize case or URI paths.
pub fn check_namespace(uri: &str) -> Result<(), InvalidReference> {
    if !uri.is_ascii()
        || !uri.contains(':')
        || uri
            .bytes()
            .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
    {
        return Err(InvalidReference::Uri);
    }
    let data = uri.as_bytes();
    for (i, byte) in data.iter().enumerate() {
        if *byte == b'%'
            && !data
                .get(i + 1..i + 3)
                .is_some_and(|pair| pair.iter().all(u8::is_ascii_hexdigit))
        {
            return Err(InvalidReference::Uri);
        }
    }
    Ok(())
}

/// Component encodings use canonical escaping while keeping all URI bytes.
pub struct Namespace<'a>(pub &'a str);
impl Display for Namespace<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        if self.0 != STANDARD_NAMESPACE_URI {
            write!(f, "nsu={};", utf8_percent_encode(self.0, URI_DELIMITERS))?;
        }
        Ok(())
    }
}

/// Original typed identifier and its stable namespace, without a native session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node<'a> {
    namespace: Cow<'a, str>,
    identifier: Cow<'a, str>,
}

impl<'a> TryFrom<&'a str> for Node<'a> {
    type Error = InvalidReference;
    fn try_from(text: &'a str) -> Result<Self, Self::Error> {
        if text.chars().any(char::is_control) {
            return Err(InvalidReference::Identifier);
        }
        let local = text.strip_prefix("svr=0;").unwrap_or(text);
        let (namespace, id) = if let Some(s) = local.strip_prefix("nsu=") {
            let (raw, id) = s.split_once(';').ok_or(InvalidReference::Uri)?;
            let uri = percent_decode_str(raw)
                .decode_utf8()
                .map_err(|_| InvalidReference::Uri)?;
            check_namespace(&uri)?;
            (uri, id)
        } else {
            let id = local.strip_prefix("ns=0;").unwrap_or(local);
            if id.starts_with("ns=") || id.starts_with("svr=") || id.starts_with("svu=") {
                return Err(InvalidReference::Namespace);
            }
            (Cow::Borrowed(STANDARD_NAMESPACE_URI), id)
        };
        let (tag, value) = id.split_once('=').ok_or(InvalidReference::Identifier)?;
        let standard = namespace == STANDARD_NAMESPACE_URI;
        let identifier = match tag {
            "i" if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) => {
                let number = value
                    .parse::<u32>()
                    .map_err(|_| InvalidReference::Identifier)?;
                if standard && number == 0 {
                    return Err(InvalidReference::Null);
                }
                if value.len() > 1 && value.starts_with('0') {
                    Cow::Owned(format!("i={number}"))
                } else {
                    Cow::Borrowed(id)
                }
            }
            "s" if !value.is_empty() => Cow::Borrowed(id),
            "g" => {
                let guid = Uuid::parse_str(value).map_err(|_| InvalidReference::Identifier)?;
                if standard && guid.is_nil() {
                    return Err(InvalidReference::Null);
                }
                Cow::Owned(format!("g={guid}"))
            }
            "b" if !value.is_empty() => {
                STANDARD
                    .decode(value)
                    .map_err(|_| InvalidReference::Identifier)?;
                Cow::Borrowed(id)
            }
            _ => return Err(InvalidReference::Identifier),
        };
        Ok(Self {
            namespace,
            identifier,
        })
    }
}

impl Node<'_> {
    /// URI supplied to the session-specific namespace map.
    pub fn namespace(&self) -> &str {
        &self.namespace
    }

    /// Native conversion still validates the actual identifier representation.
    pub fn identifier(&self) -> &str {
        &self.identifier
    }
}

impl Display for Node<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
        write!(f, "{}{}", Namespace(&self.namespace), self.identifier)
    }
}

#[cfg(test)]
mod tests {
    use super::Node;
    use std::error::Error;

    #[test]
    fn session_indexes_never_alias_engineering_identity() -> Result<(), Box<dyn Error>> {
        for (source, expected) in [
            ("ns=0;i=013", "i=13"),
            ("svr=0;nsu=http://opcfoundation.org/UA/;i=13", "i=13"),
            ("nsu=urn:factory%3bA;s=V;1", "nsu=urn:factory%3BA;s=V;1"),
            (
                "nsu=urn:factory%2520B;b=YWJj",
                "nsu=urn:factory%2520B;b=YWJj",
            ),
            (
                "nsu=urn:x;g=9F68F89C-E51C-4672-BAD2-04066D23BC80",
                "nsu=urn:x;g=9f68f89c-e51c-4672-bad2-04066d23bc80",
            ),
        ] {
            let canonical = Node::try_from(source)?.to_string();
            assert_eq!(canonical, expected);
            assert_eq!(Node::try_from(canonical.as_str())?.to_string(), canonical);
        }
        for bad in [
            "i=0",
            "ns=7;i=1",
            "svr=3;s=V",
            "s=",
            "b=%%%",
            "nsu=urn:a%;i=1",
            "nsu=;s=V",
            "g=foo",
            "i=+1",
            "i=4294967296",
        ] {
            assert!(Node::try_from(bad).is_err(), "{bad}");
        }
        assert_ne!(
            Node::try_from("nsu=urn:A;s=Valve")?,
            Node::try_from("nsu=urn:B;s=Valve")?
        );
        Ok(())
    }
}
