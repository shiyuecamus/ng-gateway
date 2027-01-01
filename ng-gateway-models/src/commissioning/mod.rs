//! Immutable, device-scoped engineering observations. They carry no execution grants.

pub mod binding;
pub mod opcua;

use crate::{
    sample::{SampleOrigin, SourceQuality},
    value::data_type::DataType,
};
use serde::{de::Error as _, Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::{
    cmp::Ordering,
    fmt::{Display, Formatter, Result as FmtResult},
    net::SocketAddr,
    str::FromStr,
};
use thiserror::Error;

// Review transcripts use SQLite's binary ordering of the stored tags.
// Variant declaration order must not change their durable byte sequence.
impl Ord for ComparisonClass {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_str().cmp(other.as_str())
    }
}
impl PartialOrd for ComparisonClass {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Disposition {
    fn cmp(&self, other: &Self) -> Ordering {
        self.as_str().cmp(other.as_str())
    }
}
impl PartialOrd for Disposition {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Unknown tags are never interpreted as an offline or a read-only operation.
#[derive(Debug, Clone, Copy, Error, PartialEq, Eq)]
#[error("unknown commissioning tag for {0}")]
pub struct InvalidTag(&'static str);

/// Give storage, the native bridge and management the same closed discriminator.
macro_rules! tags {
    ($(#[$meta:meta])* $name:ident { $($(#[$doc:meta])* $variant:ident => $tag:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        pub enum $name {
            $($(#[$doc])* #[serde(rename = $tag)] $variant),+
        }

        impl $name {
            /// Stable, case-sensitive stored name.
            pub const fn as_str(self) -> &'static str {
                match self { $(Self::$variant => $tag),+ }
            }
        }

        impl FromStr for $name {
            type Err = InvalidTag;

            fn from_str(s: &str) -> Result<Self, Self::Err> {
                match s { $($tag => Ok(Self::$variant),)+ _ => Err(InvalidTag(stringify!($name))) }
            }
        }

        impl Display for $name {
            fn fmt(&self, f: &mut Formatter<'_>) -> FmtResult {
                f.write_str(self.as_str())
            }
        }
    };
}

tags! {
    /// Protocols with a reviewed commissioning workflow.
    Protocol {
        /// OPC UA discovery, variable and method directory.
        OpcUa => "opcua",
        /// IEC 60870-5-104 station traffic and engineering tables.
        Iec104 => "iec104",
        /// IEC 61850 substation engineering and MMS.
        Iec61850 => "iec61850",
    }
}

tags! {
    /// How the host actually obtained a frozen set of candidates.
    SourceKind {
        /// Individually entered, unobserved coordinates.
        Manual => "manual",
        /// Validated driver template rows.
        Workbook => "workbook",
        /// Imported project definition, without on-line evidence.
        Engineering => "engineering",
        /// SCL document with an engineering service identity.
        Scl => "scl",
        /// Engineering-owned MMS model.
        Mms => "mms",
        /// Existing traffic received during an explicit window.
        Observation => "observation",
        /// Results obtained from a restricted temporary association.
        Isolated => "isolated",
        /// Frozen configuration from this installation, never live traffic.
        Revision=>"revision",
    }
}

tags! {
    /// Independent stable pages in the operator's immutable impact review.
    ComparisonClass {
        /// Proposed additional objects.
        Added => "added",
        /// Edits to existing objects.
        Changed => "changed",
        /// Explicit selection with no projected business edit.
        Retained => "retained",
        /// Objects outside this selection.
        Outside => "outside",
        /// Existing objects absent from the supplied candidate coverage.
        Unseen => "unseen",
        /// Explicit retirement.
        Removed => "removed",
        /// Conflicting declarations or unresolved choices.
        Conflict => "conflict",
        /// Channel, device and application context.
        Scope => "scope",
    }
}

tags! {
    /// Navigation entries and publishable items have distinct semantics.
    EntryKind {
        /// Candidate physical or logical equipment.
        Device => "device",
        /// Service or endpoint, subject to its own trust check.
        Service => "service",
        /// Navigable folder with no intrinsic equipment identity.
        Branch => "branch",
        /// Measurement or explicitly identified parameter.
        Point => "point",
        /// Named operation requiring a separate grant.
        Action => "action",
    }
}

/// A frozen directory item. Origin, installation and window belong to its host source.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    /// Stable native coordinate in the selected target, independent of display text.
    pub native_id: String,
    /// Traversal parent. Distinct paths may refer to the same native object.
    pub parent: String,
    /// Best available engineering label.
    pub label: String,
    /// Role advertised by the native model or project document.
    pub purpose: EntryKind,
    /// Suggested business key, never used to infer a physical rebind.
    pub key: Option<String>,
    /// Native value type if the conversion is lossless.
    pub data_type: Option<DataType>,
    /// Declared engineering unit, when available.
    pub unit: Option<String>,
    /// Evidence that the coordinate can be read as a normal process value.
    pub readable: bool,
    /// Separate evidence of write capability, never a grant.
    pub writable: bool,
    /// Driver-owned typed configuration encoded in the driver's declared schema.
    pub configuration: Value,
    /// A bounded observation, with quality and source time when provided.
    pub sample: Option<ObservedValue>,
    /// Explanation if the coordinate cannot be used in its present form.
    pub unavailable: Option<String>,
}

/// Acquisition facts are part of one observation, never a writable point setting.
/// A revised publishing interval is not evidence of notification frequency.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Acquisition {
    /// A direct UA Read from the installed collector.
    OpcuaRead,
    /// Values from one MonitoredItem and its own negotiated Subscription.
    OpcuaSubscription {
        /// Requested sampling interval, in milliseconds. Zero requests the fastest rate.
        requested_sampling_ms: u32,
        /// Requested publishing interval in milliseconds.
        requested_publishing_ms: u32,
        /// Requested number of retained notifications.
        requested_queue_size: u32,
        /// Server revision. Zero denotes exception-based sampling.
        revised_sampling_ms: f64,
        /// Server revision in milliseconds, without truncation to whole milliseconds.
        revised_publishing_ms: f64,
        /// Server revision for this monitored item.
        revised_queue_size: u32,
        /// Ignored by the server for a single-slot queue.
        discard_oldest: bool,
    },
    /// Monitoring ASDU. The test flag is part of the retained source quality.
    Iec104 {
        /// Six-bit cause of transmission, independent of test and negative flags.
        cause: u8,
        /// Originator address in the second COT octet.
        originator: u8,
        /// Negative indicator from the original ASDU.
        negative: bool,
    },
    /// A scheduled read from the installed MMS association.
    MmsRead,
    /// The fields present in one received MMS report, without a cached baseline.
    MmsReport,
    /// An accepted frame for an installed GOOSE binding.
    Goose,
}

// Internally tagged deserialization buffers numbers through deserialize_any.
// With arbitrary_precision that turns decimal intervals into maps. Decode each
// field at its declared type before matching the tag, including when it is last.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AcquisitionFields {
    kind: String,
    #[serde(default, deserialize_with = "present")]
    requested_sampling_ms: Option<u32>,
    #[serde(default, deserialize_with = "present")]
    requested_publishing_ms: Option<u32>,
    #[serde(default, deserialize_with = "present")]
    requested_queue_size: Option<u32>,
    #[serde(default, deserialize_with = "present")]
    revised_sampling_ms: Option<f64>,
    #[serde(default, deserialize_with = "present")]
    revised_publishing_ms: Option<f64>,
    #[serde(default, deserialize_with = "present")]
    revised_queue_size: Option<u32>,
    #[serde(default, deserialize_with = "present")]
    discard_oldest: Option<bool>,
    #[serde(default, deserialize_with = "present")]
    cause: Option<u8>,
    #[serde(default, deserialize_with = "present")]
    originator: Option<u8>,
    #[serde(default, deserialize_with = "present")]
    negative: Option<bool>,
}

/// A present field must have a value. Null cannot mean that a foreign field was absent.
fn present<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    decoder: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(decoder).map(Some)
}

impl<'de> Deserialize<'de> for Acquisition {
    fn deserialize<D: Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        let input = AcquisitionFields::deserialize(decoder)?;
        let subscription = (
            input.requested_sampling_ms,
            input.requested_publishing_ms,
            input.requested_queue_size,
            input.revised_sampling_ms,
            input.revised_publishing_ms,
            input.revised_queue_size,
            input.discard_oldest,
        );
        let asdu = (input.cause, input.originator, input.negative);
        let empty = subscription == Default::default() && asdu == Default::default();
        match input.kind.as_str() {
            "opcua_read" if empty => Ok(Self::OpcuaRead),
            "mms_read" if empty => Ok(Self::MmsRead),
            "mms_report" if empty => Ok(Self::MmsReport),
            "goose" if empty => Ok(Self::Goose),
            "iec104" if subscription == Default::default() => {
                let (Some(cause), Some(originator), Some(negative)) = asdu else {
                    return Err(D::Error::custom("incomplete IEC 104 acquisition"));
                };
                Ok(Self::Iec104 {
                    cause,
                    originator,
                    negative,
                })
            }
            "opcua_subscription" if asdu == Default::default() => {
                let (
                    Some(requested_sampling_ms),
                    Some(requested_publishing_ms),
                    Some(requested_queue_size),
                    Some(revised_sampling_ms),
                    Some(revised_publishing_ms),
                    Some(revised_queue_size),
                    Some(discard_oldest),
                ) = subscription
                else {
                    return Err(D::Error::custom("incomplete OPC UA subscription"));
                };
                Ok(Self::OpcuaSubscription {
                    requested_sampling_ms,
                    requested_publishing_ms,
                    requested_queue_size,
                    revised_sampling_ms,
                    revised_publishing_ms,
                    revised_queue_size,
                    discard_oldest,
                })
            }
            _ => Err(D::Error::custom(
                "acquisition fields do not match the protocol",
            )),
        }
    }
}

impl Acquisition {
    /// A native page cannot present another driver's evidence as its own.
    pub fn protocol(self) -> Protocol {
        match self {
            Self::OpcuaRead | Self::OpcuaSubscription { .. } => Protocol::OpcUa,
            Self::Iec104 { .. } => Protocol::Iec104,
            Self::MmsRead | Self::MmsReport | Self::Goose => Protocol::Iec61850,
        }
    }
}

/// The engineering UI may display this value but cannot publish it as production data.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObservedValue {
    /// The original path negotiated or received by the driver.
    pub acquisition: Acquisition,
    /// A quality-only or timestamp-only report does not assert a process value.
    pub value_present: bool,
    /// The exact runtime source and generation, when captured by the driver.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<SampleOrigin>,
    /// Lossless display representation. Wide integers are decimal strings.
    pub value: Value,
    /// Native quality as recorded by the driver, without a synthesized good state.
    pub quality: Option<SourceQuality>,
    /// Original source timestamp with explicit clock interpretation.
    pub source_time: Option<String>,
    /// Host reception time in Unix milliseconds.
    pub received_ms: u64,
}

/// Scope of a frozen observation. A successful service never implies a complete station.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Coverage {
    /// True only after the producer and every admitted page have drained.
    pub complete: bool,
    /// Observations or batches the source could not retain.
    pub gaps: u32,
    /// Precise reason for interruption or a narrower than requested scope.
    pub reason: Option<String>,
    /// Session or acquisition generation, when applicable.
    pub generation: Option<String>,
    /// First admitted sequence within the observation window.
    pub first: Option<String>,
    /// Last admitted sequence, including the boundary of a failed final batch.
    pub last: Option<String>,
    /// Deployment-approved isolated destination, stamped by the host and never supplied by a browser.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<SocketAddr>,
    /// Wire facts tied to this one isolated interrogation, including negative ACTCON.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interrogation: Option<Interrogation>,
}

/// Application confirmation and end are distinct from local queue coverage.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Interrogation {
    /// Non-broadcast common address.
    pub ca: u16,
    /// True for C_CI_NA_1 read requests and false for C_IC_NA_1.
    pub counter: bool,
    /// Exact native QOI or read-only QCC.
    pub qualifier: u8,
    /// Native COT, N(S), N(R) on the accepting reply, if received.
    pub acceptance: Option<(u8, u16, u16)>,
    /// Native COT, N(S), N(R) on the terminal reply.
    pub termination: (u8, u16, u16),
    /// The original transaction received a matching positive ACTTERM.
    pub completed: bool,
}

tags! {
    /// The only site overrides that may be reconciled independently of the native binding.
    SiteField{
        /// Site label.
        Name => "name",
        /// Measurement unit.
        Unit => "unit",
        /// Affine multiplier.
        TransformScale => "transform_scale",
        /// Affine bias.
        TransformOffset => "transform_offset",
        /// Sign or logical inversion.
        TransformNegate => "transform_negate",
    }
}

tags! {
    /// Operator-safe service failures. Drivers never return peer text or private paths here.
    Problem{
        /// Cannot read OPC UA endpoints. Check the address, interface and service.
        Connection=>"ua_connection_failed",
        /// No unique endpoint matches the server URI, policy, security mode and identity type.
        Endpoint=>"ua_endpoint_unavailable",
        /// Endpoint details changed after discovery. Review the service and certificates again.
        EndpointChanged=>"ua_endpoint_changed",
        /// Server certificate rejected. Check trust, host, application URI, usage and validity.
        ServerTrust=>"ua_server_trust",
        /// The local application certificate is unavailable or changed. Check its URI and fingerprint.
        ClientIdentity=>"ua_client_identity",
        /// Local credential unavailable. Check the reference, file permissions and allowed destination.
        Credential=>"ua_credential_unavailable",
        /// The server rejected the user identity. Check credentials and account permissions.
        UserDenied=>"ua_identity_rejected",
        /// Endpoint is reachable, but the session could not be activated. Check security and server diagnostics.
        Session=>"ua_session_failed",
        /// The current identity cannot read the selected directory.
        Access=>"ua_directory_denied",
        /// Directory read incomplete. Check node references, namespace and server limits.
        Directory=>"ua_directory_incomplete",
    }
}

tags! {
    /// An inventory classification is advisory and never a publication decision.
    Disposition{
        /// New native address with no current binding.
        New=>"new",
        /// Same address, role and effective fields.
        Same=>"same",
        /// Current configured fields differ from a compatible source.
        Site=>"site",
        /// Native semantics or upstream declarations changed.
        Changed=>"changed",
        /// Ambiguous address, binding or business key.
        Conflict=>"conflict",
        /// A missing type or recognized unsupported capability.
        Unavailable=>"unavailable",
        /// Other station, device, directory branch or service.
        Outside=>"outside",
    }
}

tags! {
    /// Exact reason displayed in a comparison or inventory. It is independent
    /// of the classification, and never used to infer write authority.
    ReviewReason{
        /// Read or write capability changed.
        AccessChanged => "access_changed",
        /// New, awaiting first sample.
        AddAwaitingFirstSample => "add_awaiting_first_sample",
        /// Add native Method.
        AddNativeMethod => "add_native_method",
        /// Add observed point.
        AddObserved => "add_observed",
        /// Address is occupied.
        AddressAlreadyInUse => "address_already_in_use",
        /// Multiple objects at this address.
        AmbiguousInstalledAddress => "ambiguous_installed_address",
        /// Choose a readable point on the same device.
        AssociationRequiresSameDeviceAndReadAccess => "association_requires_same_device_and_read_access",
        /// Installed key cannot be replaced.
        BusinessKeyIsStable => "business_key_is_stable",
        /// Key in use at another address.
        BusinessKeyTakenAddressIsDistinct => "business_key_taken_address_is_distinct",
        /// Channel configuration changed.
        ChannelChanged => "channel_changed",
        /// The binding changed since this draft was opened. Start from the current device.
        ConcurrentBindingConflict => "concurrent_binding_conflict",
        /// Review the control against the latest version.
        ConcurrentControlConflict => "concurrent_control_conflict",
        /// Concurrent edits require a choice for each field.
        ConcurrentFieldConflict => "concurrent_field_conflict",
        /// Confirm the server application URI.
        ConfirmServerApplicationUri => "confirm_server_application_uri",
        /// Native address mismatch.
        CoordinateMismatch => "coordinate_mismatch",
        /// Declare Method effects.
        DeclareMethodEffect => "declare_method_effect",
        /// Method effects or output bound differ from the declaration.
        DeclaredMethodBindingChanged => "declared_method_binding_changed",
        /// Restore device binding.
        DeviceChanged => "device_changed",
        /// Action target or grant mismatch.
        DifferentActionTargetOrPermissions => "different_action_target_or_permissions",
        /// Command address differs from declaration.
        DifferentCommandAddress => "different_command_address",
        /// Discovery endpoint mismatch.
        DifferentDiscoveryEndpoint => "different_discovery_endpoint",
        /// Logical device domain mismatch.
        DifferentLogicalDevice => "different_logical_device",
        /// Common address mismatch.
        DifferentStation => "different_station",
        /// Service, directory or device.
        DirectoryContext => "directory_context",
        /// Multiple candidates propose the same business key.
        DuplicateProposedKey => "duplicate_proposed_key",
        /// Specify a command address.
        ExplicitCommandRequired => "explicit_command_required",
        /// Specify a control binding.
        ExplicitControlBindingRequired => "explicit_control_binding_required",
        /// Existing feedback will be removed or replaced.
        FeedbackReplaced => "feedback_replaced",
        /// Feedback binding needs confirmation after this change.
        FeedbackStale => "feedback_stale",
        /// Change site fields.
        FieldOverride => "field_override",
        /// Application execution grant will be enabled.
        GrantAdded => "grant_added",
        /// Existing application execution grant will be retired.
        GrantRetired => "grant_retired",
        /// Method identity or conditions missing.
        InvalidMethodSelection => "invalid_method_selection",
        /// Keep site fields.
        KeptSiteFields => "kept_site_fields",
        /// Method owner or signature changed.
        MethodSignatureChanged => "method_signature_changed",
        /// Business key required.
        MissingBusinessKey => "missing_business_key",
        /// Command required.
        MissingCommand => "missing_command",
        /// Data type required.
        MissingDataType => "missing_data_type",
        /// Device required.
        MissingDevice => "missing_device",
        /// Multiple candidates at one address.
        MultipleCandidatesForOneAddress => "multiple_candidates_for_one_address",
        /// Multiple candidates for one point.
        MultipleCandidatesForOneBusinessPoint => "multiple_candidates_for_one_business_point",
        /// Native settings changed.
        NativeConfigurationChanged => "native_configuration_changed",
        /// Create channel.
        NewChannel => "new_channel",
        /// Unbound native address.
        NewCoordinate => "new_coordinate",
        /// Create device.
        NewDevice => "new_device",
        /// Unseen, retained.
        NotSeen => "not_seen",
        /// Observation belongs to the installed point.
        ObservationIsBoundToTheInstalledTarget => "observation_is_bound_to_the_installed_target",
        /// Outside selection.
        OutsideSelection => "outside_selection",
        /// Change read address and revoke control.
        ReadAddressChangedGrantsRemoved => "read_address_changed_grants_removed",
        /// Review controls separately after rebinding.
        RebindRequiresANewSeparateControlConfirmation => "rebind_requires_a_new_separate_control_confirmation",
        /// Exact match required for removal.
        RemovalRequiresExactInstalledMatch => "removal_requires_exact_installed_match",
        /// Remove original point.
        Remove => "remove",
        /// Reserved point command.
        ReservedPointCommand => "reserved_point_command",
        /// Restore archived device.
        RestoreDevice => "restore_device",
        /// Restore archived fields.
        RestoreMember => "restore_member",
        /// Unchanged.
        Retained => "retained",
        /// Retire added device.
        RetireDevice => "retire_device",
        /// Remove object added after this revision.
        RetireMember => "retire_member",
        /// Retain channel settings.
        SameChannel => "same_channel",
        /// Retain device.
        SameDevice => "same_device",
        /// Source fields differ from the last accepted declaration.
        SourceFieldsChanged => "source_fields_changed",
        /// Type mismatch.
        TypeConflict => "type_conflict",
        /// Object unavailable as a point.
        UnavailableOrNonPoint => "unavailable_or_non_point",
        /// Association target missing.
        UnknownAssociation => "unknown_association",
        /// Read unsupported.
        UnsupportedReadAccess => "unsupported_read_access",
        /// Write mode unsupported.
        UnsupportedWriteAccess => "unsupported_write_access",
        /// Unconfirmed control binding.
        UnverifiedControlBinding => "unverified_control_binding",
        /// Write-only point requires command source.
        WriteOnlyRequiresACommandSource => "write_only_requires_a_command_source",
        /// Method owner or server mismatch.
        WrongMethodOwner => "wrong_method_owner",
    }
}

tags! {
    /// A successful local receipt cannot be promoted to external evidence.
    EvidenceKind {
        /// Earliest retained observation, with any quality.
        First => "first",
        /// First admissible sample when the first observation was not qualified.
        Qualified => "qualified",
        /// Accepted by the plugin or its transport, with the exact boundary.
        Delivery => "delivery",
        /// A separately authorized reader observed the target.
        Observed => "observed",
        /// The target returned conflicting evidence.
        Conflict => "conflict",
        /// Retention failed for a specific path.
        Gap => "gap",
    }
}

tags! {
    /// Outcome for a sample window, independent of any delivery status.
    VerificationState {
        /// More facts may be admitted.
        Active => "active",
        /// Every eligible point has qualified, with no missing frames.
        Complete => "complete",
        /// The deadline expired or a frame was dropped.
        Partial => "partial",
        /// Shutdown, activation failure or lost proof owner.
        Interrupted => "interrupted",
    }
}

tags! {
    /// A platform record or broker record is distinct from customer application usage.
    Finding {
        /// Exact independent record matches the retained producer identity.
        Matched => "matched",
        /// Exact message matched. Dependencies of a custom expression remain unresolved.
        OriginalOnly => "original_only",
        /// Same target record carries different contents.
        Conflict => "conflict",
        /// No trusted source was configured for this output and revision.
        Unconfigured => "unconfigured",
        /// No exact retained original at the recorded location.
        NotFound => "not_found",
        /// Today's address space has advanced to another sample.
        Superseded => "superseded",
        /// An unambiguous comparison cannot be made.
        Ambiguous => "ambiguous",
        /// Source withheld read access.
        Forbidden => "forbidden",
        /// The authorized source is currently unavailable.
        Unavailable => "unavailable",
    }
}

impl From<Finding> for EvidenceKind {
    fn from(finding: Finding) -> Self {
        match finding {
            Finding::Matched | Finding::OriginalOnly => Self::Observed,
            Finding::Conflict => Self::Conflict,
            Finding::Unconfigured
            | Finding::NotFound
            | Finding::Superseded
            | Finding::Ambiguous
            | Finding::Forbidden
            | Finding::Unavailable => Self::Gap,
        }
    }
}

#[cfg(test)]
mod acquisition_tests {
    use super::Acquisition;
    use std::error::Error;

    #[test]
    fn subscription_intervals_are_typed_numbers_inside_the_tagged_acquisition(
    ) -> Result<(), Box<dyn Error>> {
        let base = r#"{"requested_sampling_ms":75,"requested_publishing_ms":250,"requested_queue_size":4,"revised_sampling_ms":0.5,"revised_publishing_ms":250.0,"revised_queue_size":4,"discard_oldest":true,"kind":"opcua_subscription"}"#;
        let expected = Acquisition::OpcuaSubscription {
            requested_sampling_ms: 75,
            requested_publishing_ms: 250,
            requested_queue_size: 4,
            revised_sampling_ms: 0.5,
            revised_publishing_ms: 250.0,
            revised_queue_size: 4,
            discard_oldest: true,
        };
        assert_eq!(serde_json::from_str::<Acquisition>(base)?, expected);
        assert_eq!(
            serde_json::from_slice::<Acquisition>(&serde_json::to_vec(&expected)?)?,
            expected
        );
        for invalid in [
            base.replace("0.5", r#""0.5""#),
            base.replace("0.5", r#"{"$serde_json::private::Number":"0.5"}"#),
            base.replace("0.5", "null"),
            base.replace("0.5", "1e999"),
            base.replace("0.5", r#"0.5,"revised_sampling_ms":1.0"#),
            base.replace("opcua_subscription", "opcua_read"),
            base.replace(r#""discard_oldest":true,"#, ""),
            base.replace(r#""kind":"#, r#""extra":null,"kind":"#),
        ] {
            assert!(
                serde_json::from_str::<Acquisition>(&invalid).is_err(),
                "{invalid}"
            );
        }
        for value in [
            Acquisition::MmsRead,
            Acquisition::MmsReport,
            Acquisition::Goose,
            Acquisition::OpcuaRead,
            Acquisition::Iec104 {
                cause: 3,
                originator: 1,
                negative: false,
            },
        ] {
            assert_eq!(
                serde_json::from_slice::<Acquisition>(&serde_json::to_vec(&value)?)?,
                value
            );
        }
        Ok(())
    }
}
