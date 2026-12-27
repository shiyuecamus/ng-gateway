//! Authentic continuations for local, immutable source navigation.

use crate::response::{error::WebError, WebResult};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use hmac::{Hmac, KeyInit, Mac};
use ng_gateway_domain::ports::commissioning::Operator;
use rand::{rngs::SysRng, TryRng};
use serde::Serialize;
use sha2::Sha256;
use std::io::{Error as IoError, Result as StdResult};

/// A token is valid only for the requesting session, version, source, filter and page size.
pub(crate) struct DirectoryCursors(Hmac<Sha256>);

impl DirectoryCursors {
    /// Keys are never exposed or persisted. Restarting creates a fresh page authority.
    pub(crate) fn new() -> StdResult<Self> {
        let mut key = [0u8; 32];
        SysRng.try_fill_bytes(&mut key).map_err(IoError::other)?;
        Hmac::<Sha256>::new_from_slice(&key)
            .map(Self)
            .map_err(IoError::other)
    }

    /// Bind the full query to a position, independently of the filter displayed by a client.
    fn mac(
        &self,
        actor: &Operator,
        request: &impl Serialize,
        ordinal: u64,
    ) -> WebResult<Hmac<Sha256>> {
        let mut mac = self.0.clone();
        mac.update(b"ng-gateway/commissioning/page\0");
        mac.update(&actor.principal.user_id.to_be_bytes());
        mac.update(&actor.principal.credential_generation.to_be_bytes());
        mac.update(&ordinal.to_be_bytes());
        let scope = serde_json::to_vec(&(&actor.principal.claims.jti, request))
            .map_err(|_| WebError::ServiceUnavailable)?;
        mac.update(&scope);
        Ok(mac)
    }

    /// Sign an actual keyset boundary, never a row offset supplied by the client.
    pub(crate) fn seal(
        &self,
        actor: &Operator,
        request: &impl Serialize,
        ordinal: impl Into<u64>,
    ) -> WebResult<String> {
        let mut token = [0u8; 40];
        let ordinal = ordinal.into();
        token[..8].copy_from_slice(&ordinal.to_be_bytes());
        token[8..].copy_from_slice(&self.mac(actor, request, ordinal)?.finalize().into_bytes());
        Ok(URL_SAFE_NO_PAD.encode(token))
    }

    /// Authenticate before the database sees the keyset position.
    pub(crate) fn open<T: TryFrom<u64>>(
        &self,
        actor: &Operator,
        request: &impl Serialize,
        text: &str,
    ) -> WebResult<T> {
        let invalid =
            || WebError::Conflict("stale commissioning page; start from the first page".into());
        let mut token = [0u8; 40];
        if text.len() != 54
            || URL_SAFE_NO_PAD.decode_slice(text, &mut token).ok() != Some(token.len())
        {
            return Err(invalid());
        }
        let ordinal = u64::from_be_bytes(token[..8].try_into().map_err(|_| invalid())?);
        self.mac(actor, request, ordinal)?
            .verify_slice(&token[8..])
            .map_err(|_| invalid())?;
        T::try_from(ordinal).map_err(|_| invalid())
    }
}
