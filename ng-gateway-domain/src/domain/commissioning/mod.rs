//! Device onboarding data. Draft identifiers never address the installed runtime.

/// The wire carries UUIDs. Distinguish their semantic owners before any lookup.
macro_rules! identifier {
    ($(#[$doc:meta])* $id:ident,$error:literal)=>{
        $(#[$doc])*
        #[derive(Debug,Clone,Copy,PartialEq,Eq,Serialize,Deserialize)]
        #[serde(transparent)]
        pub struct $id(uuid::NonNilUuid);

        impl TryFrom<Uuid> for $id{
            type Error=crate::error::NGError;
            fn try_from(id:Uuid)->Result<Self,Self::Error>{
                uuid::NonNilUuid::new(id).map(Self).ok_or_else(||super::invalid($error))
            }
        }
        impl From<$id> for Uuid{
            fn from(id:$id)->Self{id.0.get()}
        }
        impl std::fmt::Display for $id{
            fn fmt(&self,f:&mut std::fmt::Formatter<'_>)->std::fmt::Result{std::fmt::Display::fmt(&self.0,f)}
        }
    };
}

pub mod binding;
pub mod candidate;
pub mod comparison;
pub mod history;
pub mod iec61850;
pub mod inventory;
pub mod limits;
pub mod publication;
pub mod task;
pub mod verification;

use self::candidate::{CandidateFilter, Selection};
use crate::{
    authentication::SessionProof,
    domain::channel::NewChannel,
    error::{engineering::EngineeringError, NGError, NGResult},
};
use ng_gateway_models::commissioning::{binding::Sources, Coverage, Entry, Protocol, SourceKind};
use ng_gateway_sdk::engineering::AssetDigest;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeSet, time::Instant};
use uuid::Uuid;

/// A policy decision bound to the session that will be checked inside the writer.
#[derive(Clone, Copy, Debug)]
pub struct Authority {
    /// Actual authenticated session, never accepted from a request body.
    pub session: SessionProof,
    /// One policy graph was used to evaluate all required operations.
    pub policy_revision: i64,
    /// Original admission deadline, including queueing.
    pub deadline: Option<Instant>,
}

/// Scope and optimistic lock used for every mutable operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DraftVersion {
    /// Host-assigned local identifier.
    pub draft_id: Uuid,
    /// Positive monotonic revision within this draft.
    pub revision: i64,
}

/// A new logical device or an explicitly selected installed one.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Device {
    /// Stable reference within this draft.
    pub local_ref: String,
    /// A real database ID only when adding to an existing device.
    pub device_id: Option<i32>,
    /// Engineering name, independent of the configured channel.
    pub name: String,
    /// User-reviewed model designation.
    pub device_type: String,
    /// Driver-owned, non-secret device parameters such as a common address.
    pub driver_config: Option<Value>,
}

/// A resumable target without plaintext credentials or live connection handles.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Target {
    /// Present only on a read-only reversal, never on a discovery or import draft.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restoration: Option<history::Reference>,
    /// New channels can stay incomplete while an offline source is being reviewed.
    pub channel: Option<NewChannel>,
    /// Each choice can reference a different logical device within the channel.
    pub devices: Vec<Device>,
}

/// Immutable initial scope, chosen before starting any I/O.
#[derive(Clone, Debug, Serialize)]
pub struct NewDraft {
    /// Create a frozen proposal from an independently identified earlier version.
    pub restore: Option<history::Restore>,
    /// Idempotency key for a create request, scoped to owner.
    pub request_id: Uuid,
    /// The selected, explicitly supported protocol.
    pub protocol: Protocol,
    /// Installed channel when the user enters through an existing object.
    pub channel_id: Option<i32>,
    /// Installed device used to preselect the scope.
    pub device_id: Option<i32>,
    /// Only user-confirmed, non-sensitive connection and device fields.
    pub target: Target,
}

/// The current editable or previously published draft.
#[derive(Debug, Clone)]
pub struct Draft {
    /// Snapshot identifier and revision.
    pub version: DraftVersion,
    /// Scope of all reads, candidate conversions and permissions.
    pub protocol: Protocol,
    /// Initial channel or no installed channel yet.
    pub channel_id: Option<i32>,
    /// Initial single-device scope, if any.
    pub device_id: Option<i32>,
    /// Desired revision captured when the draft was opened.
    pub base_revision: Option<i64>,
    /// Editable settings; a change invalidates any earlier preview.
    pub target: Target,
    /// Reviewed IEC 61850 proposal, independent of ordinary manual selections.
    pub engineering: Option<iec61850::MappingRef>,
    /// Published drafts reference one immutable change.
    pub change_id: Option<Uuid>,
    /// Unix milliseconds after which editing is prohibited.
    pub expires_ms: i64,
    /// Number of selected items over all sealed sources.
    pub selected: usize,
}

/// Actual provenance of a single acquisition or imported project.
#[derive(Debug, Clone)]
pub struct Source {
    /// Allocated per acquisition, even when original bytes are identical.
    pub id: Uuid,
    /// Host-selected origin of the candidate list.
    pub kind: SourceKind,
    /// File name or a sanitized acquisition label.
    pub label: String,
    /// Original bytes digest, or the digest of a frozen observation stream.
    pub digest: [u8; 32],
    /// Exact current engineering catalog reference, when used.
    pub asset: Option<AssetDigest>,
    /// Only data acquired inside the allowed scope contributes to coverage.
    pub coverage: Coverage,
    /// Number of candidates, not a count of commissioned points.
    pub entries: usize,
    /// Reconstructible rows retired after publication. The acquisition count stays immutable.
    pub retired: usize,
    /// Unix time in milliseconds at the source boundary.
    pub created_ms: i64,
}

/// An ordered page in a single immutable source.
#[derive(Debug)]
pub struct CandidatePage {
    /// Strictly increasing ordinal and the installed-independent descriptor.
    pub entries: Vec<(u32, Entry, Option<Selection>)>,
    /// Last returned ordinal if there is more in this filter.
    pub more_after: Option<u32>,
    /// Positions in a derived index, keyed by source ordinal.
    pub marks: std::collections::BTreeMap<u32, inventory::Mark>,
}

/// A bounded source lookup. Cursor scope is verified before reaching persistence.
#[derive(Debug, Clone, Serialize)]
pub struct PageRequest {
    /// Version used by the UI, including selection changes.
    pub version: DraftVersion,
    /// Sealed source in the chosen draft.
    pub source_id: Uuid,
    /// Exclusive keyset boundary, zero on the first page.
    #[serde(skip)]
    pub after: u32,
    /// Stable query and selection scope.
    pub filter: CandidateFilter,
    /// Maximum entries in this response.
    pub count: usize,
    /// Bound the total payload as well as the number of rows.
    #[serde(skip)]
    pub bytes: usize,
}

/// Every explicit mutation of existing work carries the exact reviewed version.
#[derive(Debug)]
pub enum Edit {
    /// Replace only the editable target after applying a typed patch.
    Target(Target),
    /// Start a hidden source with a known payload. No visible revision advances yet.
    BeginSource(Source),
    /// Append an ordered page to the staging area of one acquisition.
    Append {
        /// Incomplete acquisition.
        source_id: Uuid,
        /// Count of all previous rows, checked in SQL.
        after: u32,
        /// Bounded page, transferred into the write command.
        rows: Vec<Entry>,
    },
    /// Atomically expose a complete snapshot, including explicit coverage gaps.
    Seal(Uuid),
    /// Seal the host-compiled model and its normalized proposal together.
    Map {
        reference: iec61850::MappingRef,
        request: String,
        target: Target,
    },
    /// Explicitly deselect a compiled proposal while keeping the original asset browsable.
    ClearMapping,
    /// Retire an unpublished temporary source, never a published one.
    Abandon(Uuid),
    /// Add, remove or edit selected entries over a stable snapshot.
    Select(candidate::SelectionChange),
    /// Resolve overlapping edits on an immutable comparison fragment.
    Resolve(comparison::Resolve),
    /// Discard only unpublished work.
    Close,
}

/// Validate the target at both creation and edit boundaries.
impl Target {
    /// Reject ambiguous device references and nonportable credential material.
    pub fn validate(&self, channel_id: Option<i32>, device_id: Option<i32>) -> NGResult<()> {
        if let Some(snapshot) = self.restoration {
            let restore = snapshot.target;
            if snapshot.source.is_nil()
                || restore.revision <= 0
                || restore.head <= restore.revision
                || channel_id.is_none()
                || device_id.is_some()
                || self.channel.is_some()
                || !self.devices.is_empty()
            {
                return Err(invalid("historical restoration requires one complete existing channel and an older revision"));
            }
        }
        if channel_id.is_some() && self.channel.is_some() {
            return Err(invalid(
                "a draft cannot replace an installed connection implicitly",
            ));
        }
        if self.devices.len() > 1024 || device_id.is_some() && self.devices.len() > 1 {
            return Err(invalid("device selection is outside the draft scope"));
        }
        if let Some(channel) = &self.channel {
            if channel.driver_id <= 0 || !valid_text(&channel.name, 256) {
                return Err(invalid("invalid driver or channel name"));
            }
            check_public_config(&channel.driver_config)?;
        }
        let mut keys = BTreeSet::new();
        let mut existing = BTreeSet::new();
        for device in &self.devices {
            if !valid_text(&device.local_ref, 128)
                || !valid_text(&device.name, 256)
                || !valid_text(&device.device_type, 256)
                || !keys.insert(&device.local_ref)
                || device_id.is_some() && device.device_id != device_id
                || device
                    .device_id
                    .is_some_and(|id| id <= 0 || channel_id.is_none() || !existing.insert(id))
            {
                return Err(invalid("invalid or repeated draft device binding"));
            }
            if let Some(config) = &device.driver_config {
                check_public_config(config)?;
            }
        }
        Ok(())
    }
}

/// Validate one bounded printable identifier before storing it.
pub fn valid_text(text: &str, maximum: usize) -> bool {
    !text.trim().is_empty() && text.len() <= maximum && !text.chars().any(char::is_control)
}

/// Draft configuration never stores session-local credentials. A driver must also
/// validate its own configuration before it can instantiate a connection.
pub fn check_public_config(value: &Value) -> NGResult<()> {
    let mut remaining = CONFIG_MEMBERS;
    visit_config(value, 24, &mut remaining, None)
}

const CONFIG_MEMBERS: usize = 16384;

/// A compiled connection is already bounded by topology and writer bytes.
/// Check every source with the same field limit as one submitted configuration.
/// No nested field can restart the walk or reset its original depth.
pub fn published_sources(protocol: Protocol, value: &Value) -> NGResult<Option<Sources<'_>>> {
    let series = Sources::from_channel(protocol, value).map_err(|e| invalid(&e.to_string()))?;
    let mut remaining = CONFIG_MEMBERS;
    visit_config(value, 24, &mut remaining, series.map(Sources::field))?;
    Ok(series)
}

fn visit_config(
    value: &Value,
    depth: u8,
    remaining: &mut usize,
    ordered: Option<&str>,
) -> NGResult<()> {
    if depth == 0 || *remaining == 0 {
        return Err(invalid("configuration nesting or member limit exceeded"));
    }
    *remaining -= 1;
    match value {
        Value::Object(fields) => {
            for (key, child) in fields {
                let folded: String = key
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric())
                    .map(|c| c.to_ascii_lowercase())
                    .collect();
                if !child.is_null()
                    && (folded.ends_with("password")
                        || folded.ends_with("secret")
                        || folded.contains("privatekey")
                            && !(key == "privateKey"
                                && child.as_object().is_some_and(|file| {
                                    file.len() == 2
                                        && file.get("path").and_then(Value::as_str).is_some_and(
                                            |p| {
                                                p.len() <= 4096
                                                    && std::path::Path::new(p).is_absolute()
                                                    && !std::path::Path::new(p).components().any(
                                                        |part| {
                                                            part == std::path::Component::ParentDir
                                                        },
                                                    )
                                            },
                                        )
                                        && file.get("sha256").and_then(Value::as_str).is_some_and(
                                            |hash| {
                                                hash.len() == 64
                                                    && hash.bytes().all(|b| {
                                                        b.is_ascii_digit()
                                                            || (b'a'..=b'f').contains(&b)
                                                    })
                                            },
                                        )
                                }))
                        || folded.ends_with("passphrase")
                        || matches!(
                            folded.as_str(),
                            "authorization"
                                | "token"
                                | "issuedtoken"
                                | "accesstoken"
                                | "refreshtoken"
                                | "passwordhash"
                                | "apikey"
                                | "clientkey"
                        ))
                {
                    return Err(invalid(
                        "inline credentials cannot be stored in an engineering draft",
                    ));
                }
                if ordered == Some(key.as_str()) {
                    let rows = child
                        .as_array()
                        .ok_or_else(|| invalid("expected ordered engineering sources"))?;
                    for row in rows {
                        let mut budget = CONFIG_MEMBERS;
                        visit_config(row, depth - 2, &mut budget, None)?;
                    }
                } else {
                    visit_config(child, depth - 1, remaining, None)?;
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                visit_config(item, depth - 1, remaining, None)?;
            }
        }
        Value::String(text)
            if text.contains("PRIVATE KEY-----")
                || text.split_once("://").is_some_and(|(_, authority)| {
                    authority
                        .split('/')
                        .next()
                        .is_some_and(|part| part.contains('@'))
                }) =>
        {
            return Err(invalid(
                "private key material and credentials in URLs are prohibited",
            ));
        }
        _ => {}
    }
    Ok(())
}

/// Keep engineering validation errors distinct from transport and configuration conflicts.
pub fn invalid(reason: &str) -> NGError {
    EngineeringError::InvalidInput(reason.to_owned()).into()
}

#[cfg(test)]
mod compiled_channel_tests {
    use super::{check_public_config, published_sources, Protocol, CONFIG_MEMBERS};
    use serde_json::{json, Value};
    use std::error::Error;

    #[test]
    fn ordered_sources_validate_all_records_and_cannot_restart_from_a_nested_key(
    ) -> Result<(), Box<dyn Error>> {
        for (kind, field) in [("mms", "reportSources"), ("goose", "sources")] {
            let row = json!({"members":vec![0;CONFIG_MEMBERS/2]});
            let mut channel = json!({"protocol":kind,(field):[row,row]});
            assert!(check_public_config(&channel).is_err());
            assert!(published_sources(Protocol::OpcUa, &channel).is_err());
            let allowed =
                published_sources(Protocol::Iec61850, &channel)?.ok_or("no compiled sources")?;
            assert_eq!(allowed.entries().len(), 2);
            assert_eq!(allowed.field(), field);
            channel[field][1]["members"][CONFIG_MEMBERS / 2 - 1] = json!({"apiKey":"rejected"});
            let Err(reason) = published_sources(Protocol::Iec61850, &channel) else {
                return Err("hidden credential accepted".into());
            };
            assert!(reason.to_string().contains("credentials"));
            channel[field][1] = json!({(field):[row,row]});
            assert!(published_sources(Protocol::Iec61850, &channel).is_err());
            channel[field] = Value::Array(vec![json!({}); 1025]);
            assert!(published_sources(Protocol::Iec61850, &channel).is_err());
            channel[field] = json!([{"settings":vec![0;CONFIG_MEMBERS]}]);
            assert!(published_sources(Protocol::Iec61850, &channel).is_err());
            channel[field] = json!([]);
            channel["transport"] = json!({"secret":"denied"});
            assert!(published_sources(Protocol::Iec61850, &channel).is_err());
        }
        Ok(())
    }
}

/// Stable, installation-local index. Positive serials are issued by SQLite and
/// only disclosed through an authenticated keyset continuation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum List {
    Recent,
    Editable { before: Option<i64> },
}

/// A compact summary for navigation. No driver document or user credential is loaded.
#[derive(Debug)]
pub struct Brief {
    pub version: DraftVersion,
    pub change: Option<Uuid>,
    pub restored_from: Option<i64>,
    pub protocol: Protocol,
    pub channel: Option<i32>,
    pub device: Option<i32>,
    pub name: Option<String>,
    pub expires_ms: i64,
    pub selected: u32,
}

/// Each owner has an independent keyset. Later inserts cannot enter an older page.
pub struct DraftPage {
    pub items: Vec<Brief>,
    pub before: Option<i64>,
}
