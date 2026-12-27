//! Schema-specific bounded decoders for locally controlled engineering changes.

use super::{Decode, Failure, Fixed, Scope};
use ng_gateway_contracts::management::{
    channel::ChannelCreateRequest,
    commissioning::{
        AttachSource, ConflictChoice, CreateDraft, DraftDevice, EditChoice, EntryFilter,
        GrantChange, InspectDelivery, InventoryRequest, ManualPoint, RestoreRequest, ReviewDraft,
        SelectEntries, SelectionIntent, StartMode, StartTask, StartVerification, SubmitChange,
        TaskOperation, TaskOperationKind, UpdateDraft,
    },
    connection::DecimalU64,
    control::ControlKind,
};
use ng_gateway_models::{
    change::{NullablePatch, Patch},
    commissioning::{Disposition, EntryKind, Protocol},
    value::data_type::DataType,
};
use ng_gateway_runtime::admission::ByteBudget;
use serde::{de::Error as DeserializeError, Deserialize, Deserializer};
use serde_json::{value::RawValue, Value};
use uuid::Uuid;

impl Fixed for Protocol {}
impl Fixed for EntryKind {}
impl Fixed for Disposition {}
impl Fixed for SelectionIntent {}

/// Borrow a raw JSON string with the pinned Serde parser. It skips escaped text
/// without a scratch copy. Only the other fields need the normal parser estimate.
fn source_scratch(original: &ByteBudget, input: &[u8]) -> Result<usize, Failure> {
    #[derive(Deserialize)]
    struct Envelope<'a> {
        #[serde(borrow)]
        project: Option<&'a RawValue>,
    }
    if input.len() <= 256 * 1024 {
        return Ok(input.len());
    }
    let _inspection = original
        .reserve(input.len().checked_mul(2).ok_or(Failure::Capacity)?)
        .ok_or(Failure::Capacity)?;
    let envelope: Envelope<'_> = serde_json::from_slice(input).map_err(|_| Failure::Malformed)?;
    match envelope.project {
        Some(raw) if raw.get().starts_with('"') => input
            .len()
            .checked_sub(raw.get().len())
            .ok_or(Failure::Capacity),
        Some(_) => Err(Failure::Malformed),
        None => Ok(input.len()),
    }
}

impl Decode for Box<RawValue> {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let raw = <&RawValue>::deserialize(deserializer)?;
        if !raw.get().starts_with('"') {
            return Err(D::Error::custom("project must be a string"));
        }
        scope.reserve::<D::Error>(raw.get().len())?;
        Ok(raw.to_owned())
    }
    fn copy_value(&self, scope: &mut Scope) -> Result<Self, Failure> {
        scope.reserve::<Failure>(self.get().len())?;
        Ok(self.clone())
    }
}

decode_json_object!(DraftDevice, true, {
    F0 / local_ref: String => "local_ref", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / device_id: Option<i32> => "device_id", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / name: String => "name", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / device_type: String => "device_type", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / driver_config: Option<Value> => "driver_config", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(RestoreRequest,true,{
    F0 / expected_revision:DecimalU64 => "expected_revision", plain, {return Err(DeserializeError::custom("missing JSON field"));}, {return Err(DeserializeError::custom("missing JSON field"));};
    F1 / from_revision:DecimalU64 => "from_revision", plain, {return Err(DeserializeError::custom("missing JSON field"));}, {return Err(DeserializeError::custom("missing JSON field"));};
    F2 / content_sha256:String => "content_sha256", plain, {return Err(DeserializeError::custom("missing JSON field"));}, {return Err(DeserializeError::custom("missing JSON field"));};
});

decode_json_object!(CreateDraft, true, {
    F6 / restore:Option<RestoreRequest> => "restore", plain, Default::default(), {return Err(DeserializeError::custom("missing JSON field"));};
    F0 / request_id: Uuid => "request_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / protocol: Protocol => "protocol", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / channel_id: Option<i32> => "channel_id", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / device_id: Option<i32> => "device_id", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / channel: Option<ChannelCreateRequest> => "channel", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F5 / devices: Vec<DraftDevice> => "devices", plain, Default::default(), Default::default();
});

decode_json_object!(UpdateDraft, true, {
    F0 / expected_draft_rev: DecimalU64 => "expected_draft_rev", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / channel: NullablePatch<ChannelCreateRequest> => "channel", plain, Default::default(), Default::default();
    F2 / devices: Patch<Vec<DraftDevice>> => "devices", plain, Default::default(), Default::default();
});

decode_json_object!(ManualPoint, true, {
    F0 / name: String => "name", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / key: String => "key", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / data_type: DataType => "data_type", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / unit: Option<String> => "unit", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / driver_config: Value => "driver_config", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F5 / access_mode: Option<i16> => "access_mode", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F6 / device: Option<String> => "device", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(AttachSource, true, {
    F0 / expected_draft_rev: DecimalU64 => "expected_draft_rev", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / label: String => "label", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / manual: Option<Vec<ManualPoint>> => "manual", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / project: Option<Box<RawValue>> => "project", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / asset_digest: Option<String> => "asset_digest", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
}, scratch = source_scratch);

decode_json_object!(InventoryRequest,true,{
    F0 / expected_draft_rev: DecimalU64 => "expected_draft_rev", plain, {return Err(DeserializeError::custom("missing JSON field"));}, {return Err(DeserializeError::custom("missing JSON field"));};
    F1 / source_id:Uuid => "source_id", plain, {return Err(DeserializeError::custom("missing JSON field"));}, {return Err(DeserializeError::custom("missing JSON field"));};
    F2 / device_ref:String => "device_ref", plain, {return Err(DeserializeError::custom("missing JSON field"));}, {return Err(DeserializeError::custom("missing JSON field"));};
});

decode_json_object!(EntryFilter, true, {
    F4 / inventory_id:Option<Uuid> => "inventory_id", plain, Default::default(), {return Err(DeserializeError::custom("missing JSON field"));};
    F5 / disposition:Option<Disposition> => "disposition", plain, Default::default(), {return Err(DeserializeError::custom("missing JSON field"));};
    F0 / parent: Option<String> => "parent", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / search: Option<String> => "search", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / purpose: Option<EntryKind> => "purpose", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / selected_only: bool => "selected_only", plain, Default::default(), Default::default();
});

decode_json_object!(EditChoice, true, {
    F0 / device_ref: String => "device_ref", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / existing_id: Option<i32> => "existing_id", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / name: Option<String> => "name", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / key: Option<String> => "key", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / data_type: Option<DataType> => "data_type", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F5 / access_mode: Option<i16> => "access_mode", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F6 / unit: NullablePatch<String> => "unit", plain, Default::default(), Default::default();
    F7 / scale: NullablePatch<f64> => "scale", plain, Default::default(), Default::default();
    F8 / offset: NullablePatch<f64> => "offset", plain, Default::default(), Default::default();
    F9 / negate: Option<bool> => "negate", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F10 / write_binding: Option<Value> => "write_binding", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F11 / feedback: Vec<Value> => "feedback", plain, Default::default(), Default::default();
    F12 / applications: Vec<i32> => "applications", plain, Default::default(), Default::default();
});

decode_json_object!(ConflictChoice, true, {
    F0 / preview_id: Uuid => "preview_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / start: u32 => "start", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / point_id: i32 => "point_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / installed: Vec<String> => "installed", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / proposed: Vec<String> => "proposed", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(SelectEntries, true, {
    F0 / expected_draft_rev: DecimalU64 => "expected_draft_rev", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / source_id: Uuid => "source_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / ordinals: Option<Vec<u32>> => "ordinals", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / filter: Option<EntryFilter> => "filter", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / except: Vec<u32> => "except", plain, Default::default(), Default::default();
    F5 / intent: SelectionIntent => "intent", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F6 / choice: Option<EditChoice> => "choice", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F7 / resolution: Option<ConflictChoice> => "resolution", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(ReviewDraft, true, {
    F0 / expected_draft_rev: DecimalU64 => "expected_draft_rev", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(SubmitChange, true, {
    F0 / change_id: Uuid => "change_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / draft_id: Uuid => "draft_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / draft_rev: DecimalU64 => "draft_rev", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / preview_id: Uuid => "preview_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / preview_digest: String => "preview_digest", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F5 / confirmed_reconnect_channels: Vec<i32> => "confirmed_reconnect_channels", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

impl Fixed for StartMode {}
impl Fixed for TaskOperationKind {}

decode_json_object!(StartTask, true, {
    F0 / expected_draft_rev: DecimalU64 => "expected_draft_rev", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / mode: StartMode => "mode", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / duration_secs: u32 => "duration_secs", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / device: Option<String> => "device", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / endpoint: Option<String> => "endpoint", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(TaskOperation, true, {
    F0 / draft_id: Uuid => "draft_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / expected_draft_rev: DecimalU64 => "expected_draft_rev", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / operation: TaskOperationKind => "operation", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / parent: Option<String> => "parent", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / ca: Option<u16> => "ca", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F5 / qualifier: Option<u8> => "qualifier", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F6 / domains: Vec<String> => "domains", domains, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(GrantChange, true, {
    F0 / channel_id: i32 => "channel_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / device_id: i32 => "device_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / operation: ControlKind => "operation", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / target_id: i32 => "target_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F4 / expected_digest: String => "expected_digest", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F5 / applications: Vec<i32> => "applications", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F6 / feedback: Option<Vec<Value>> => "feedback", plain, Default::default(), { return Err(DeserializeError::custom("missing JSON field")); };
    F7 / reason: String => "reason", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(StartVerification, true, {
    F0 / channel_id: i32 => "channel_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / revision: DecimalU64 => "revision", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / points: Vec<i32> => "points", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / applications: Vec<i32> => "applications", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});

decode_json_object!(InspectDelivery, true, {
    F0 / check_id: Uuid => "check_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F1 / delivery_id: Uuid => "delivery_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F2 / point_id: i32 => "point_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
    F3 / app_id: i32 => "app_id", plain, { return Err(DeserializeError::custom("missing JSON field")); }, { return Err(DeserializeError::custom("missing JSON field")); };
});
