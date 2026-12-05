//! Authenticated continuations for the current operation history query.

use crate::response::{error::WebError, WebResult};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use chrono::{DateTime, Utc};
use hmac::{Hmac, KeyInit, Mac};
use ng_gateway_contracts::management::control_history::CURSOR_TEXT_LENGTH;
use ng_gateway_domain::ports::control_history::{ControlHistoryPosition, ControlOperationSearch};
use ng_gateway_runtime::admission::DataLease;
use rand::{rngs::SysRng, TryRng};
use sha2::Sha256;
use std::{
    io::{Error as IoError, Result as StdResult},
    str as std_str,
};
use uuid::Uuid;

type HmacSha256 = Hmac<Sha256>;

const VERSION: u8 = 1;
const HEADER_LENGTH: usize = 17;
const TAG_LENGTH: usize = 32;
const BINARY_LENGTH: usize = HEADER_LENGTH + TAG_LENGTH;

/// Identity and allowed audience already established by the current authenticated request.
#[derive(Clone, Copy)]
pub(crate) struct CursorAuthority {
    /// Immutable actor checked by the session authority.
    pub(crate) user_id: i32,
    /// Current credential version checked by authentication.
    pub(crate) credential_generation: i64,
    /// Authenticated session identifier.
    pub(crate) session_id: Uuid,
    /// Policy graph revision for allowed cross-operator discovery.
    pub(crate) read_all_policy_revision: Option<i64>,
}

/// Signs history positions for one running Web server and its configured routes.
pub(crate) struct HistoryCursorCodec {
    template: HmacSha256,
}

impl HistoryCursorCodec {
    /// Generate an independent key for the lifetime of this Web server.
    pub(crate) fn generate() -> StdResult<Self> {
        let mut key = [0u8; 32];
        SysRng.try_fill_bytes(&mut key).map_err(IoError::other)?;
        let template = HmacSha256::new_from_slice(&key).map_err(IoError::other)?;
        Ok(Self { template })
    }

    /// Render only a checked storage position and charge the actual response text.
    pub(crate) fn seal(
        &self,
        position: ControlHistoryPosition,
        authority: CursorAuthority,
        query: &ControlOperationSearch<'_>,
        receiving: &DataLease,
    ) -> WebResult<String> {
        let mut cursor = [0u8; BINARY_LENGTH];
        cursor[0] = VERSION;
        cursor[1..9].copy_from_slice(&position.upper().to_be_bytes());
        cursor[9..HEADER_LENGTH].copy_from_slice(&position.before().to_be_bytes());
        let tag = self
            .bound_mac(&cursor[..HEADER_LENGTH], authority, query)
            .finalize()
            .into_bytes();
        cursor[HEADER_LENGTH..].copy_from_slice(&tag);

        let mut text = [0u8; CURSOR_TEXT_LENGTH];
        let rendered = URL_SAFE_NO_PAD
            .encode_slice(cursor, &mut text)
            .ok()
            .and_then(|length| std_str::from_utf8(&text[..length]).ok())
            .ok_or_else(|| {
                receiving
                    .format(format_args!("Control history cursor encoding failed"))
                    .map(WebError::InternalError)
                    .unwrap_or(WebError::TooManyRequests)
            })?;
        receiving
            .format(format_args!("{rendered}"))
            .map_err(|_| WebError::TooManyRequests)
    }

    /// Verify the exact active authority and effective query before yielding any cursor data.
    pub(crate) fn open(
        &self,
        token: &str,
        authority: CursorAuthority,
        query: &ControlOperationSearch<'_>,
    ) -> Option<ControlHistoryPosition> {
        if token.len() != CURSOR_TEXT_LENGTH {
            return None;
        }
        let mut cursor = [0u8; BINARY_LENGTH + 3];
        if URL_SAFE_NO_PAD.decode_slice(token, &mut cursor).ok()? != BINARY_LENGTH
            || cursor[0] != VERSION
        {
            return None;
        }
        self.bound_mac(&cursor[..HEADER_LENGTH], authority, query)
            .verify_slice(&cursor[HEADER_LENGTH..BINARY_LENGTH])
            .ok()?;
        let upper = i64::from_be_bytes(cursor[1..9].try_into().ok()?);
        let before = i64::from_be_bytes(cursor[9..HEADER_LENGTH].try_into().ok()?);
        ControlHistoryPosition::new(upper, before)
    }

    /// Bind the exact effective selection alongside the authenticated session and policy revision.
    fn bound_mac(
        &self,
        position: &[u8],
        authority: CursorAuthority,
        query: &ControlOperationSearch<'_>,
    ) -> HmacSha256 {
        let mut mac = self.template.clone();
        mac.update(b"ng-gateway/control-history\0");
        mac.update(position);
        mac.update(authority.session_id.as_bytes());
        mac.update(&authority.user_id.to_be_bytes());
        mac.update(&authority.credential_generation.to_be_bytes());
        mac.update(&[u8::from(authority.read_all_policy_revision.is_some())]);
        mac.update(
            &authority
                .read_all_policy_revision
                .unwrap_or_default()
                .to_be_bytes(),
        );
        Self::bind_text(&mut mac, query.principal.unwrap_or_default());
        mac.update(&[u8::from(query.unresolved_only)]);
        Self::bind_text(&mut mac, query.state.map_or("", |value| value.as_str()));
        mac.update(&query.channel_id.unwrap_or_default().to_be_bytes());
        mac.update(&query.device_id.unwrap_or_default().to_be_bytes());
        mac.update(
            query
                .authority_id
                .map(Uuid::from)
                .unwrap_or_else(Uuid::nil)
                .as_bytes(),
        );
        Self::bind_time(&mut mac, query.from);
        Self::bind_time(&mut mac, query.until);
        mac.update(&query.limit.to_be_bytes());
        mac
    }

    /// Prefix a variable-width field so adjacent values cannot share an encoding.
    fn bind_text(mac: &mut HmacSha256, text: &str) {
        mac.update(&(text.len() as u64).to_be_bytes());
        mac.update(text.as_bytes());
    }

    /// Bind the normalized UTC instant and its fractional field when provided.
    fn bind_time(mac: &mut HmacSha256, value: Option<DateTime<Utc>>) {
        mac.update(&[u8::from(value.is_some())]);
        if let Some(time) = value {
            mac.update(&time.timestamp().to_be_bytes());
            mac.update(&time.timestamp_subsec_nanos().to_be_bytes());
        }
    }
}
