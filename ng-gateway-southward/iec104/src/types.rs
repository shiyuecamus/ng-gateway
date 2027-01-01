use crate::connection::state::ConnectionConfig;
use ng_gateway_models::{
    commissioning::binding::ControlMode,
    control::method::ActionTarget,
    sample::FeedbackBasis,
    value::{data_type::DataType, range::NumericBound},
};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::{
        model::ConnectionPolicy,
        types::{AccessMode, CollectionType, DataPointType, ReportType, Status},
        DriverConfig, RuntimeAction, RuntimeChannel, RuntimeDevice, RuntimeParameter, RuntimePoint,
    },
    transform::Transform,
};
use ng_gateway_southward_transport::tcp::Endpoint;
use ng_proto_iec104::{
    asdu::{Address, TypeId},
    command::{CounterQualifier, Freeze, InterrogationQualifier},
    frame::MIN_INFORMATION_BYTES,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

/// IEC 60870-5-104 channel
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Iec104Channel {
    pub id: i32,
    pub name: String,
    pub driver_id: i32,
    pub collection_type: CollectionType,
    pub report_type: ReportType,
    pub period: Option<u32>,
    pub status: Status,
    /// Connection policy
    pub connection_policy: ConnectionPolicy,
    /// Channel configuration
    pub config: Iec104ChannelConfig,
}

/// IEC 60870-5-104 channel configuration
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Iec104ChannelConfig {
    /// Explicit CP56 interpretation; absence retains raw time without assigning UTC.
    pub source_time: Option<TimeInterpretation>,
    /// Remote host
    pub host: String,
    /// Remote port, default 2404
    #[serde(default = "Iec104ChannelConfig::default_port")]
    pub port: u16,
    /// t0 endpoint establishment timeout shared by DNS and all TCP candidates (ms)
    #[serde(default = "Iec104ChannelConfig::default_t0_ms")]
    pub t0_ms: u32,
    /// t1 I/U-frame confirmation timeout (ms)
    #[serde(default = "Iec104ChannelConfig::default_t1_ms")]
    pub t1_ms: u32,
    /// t2 s-ack aggregation timeout (ms)
    #[serde(default = "Iec104ChannelConfig::default_t2_ms")]
    pub t2_ms: u32,
    /// t3 idle test frame interval (ms)
    #[serde(default = "Iec104ChannelConfig::default_t3_ms")]
    pub t3_ms: u32,
    /// k window (max unacked i-frames)
    #[serde(default = "Iec104ChannelConfig::default_k_window")]
    pub k_window: u16,
    /// w threshold (ack aggregation)
    #[serde(default = "Iec104ChannelConfig::default_w_threshold")]
    pub w_threshold: u16,
    /// Application send queue capacity
    #[serde(default = "Iec104ChannelConfig::default_send_queue_capacity")]
    pub send_queue_capacity: usize,
    /// TCP_NODELAY flag
    #[serde(default = "Iec104ChannelConfig::default_true")]
    pub tcp_nodelay: bool,
    /// Max budget of pending ASDU bytes (hi backlog + inflight)
    #[serde(default = "Iec104ChannelConfig::default_pending_asdu_bytes")]
    pub max_pending_asdu_bytes: usize,
    /// Whether to drop low-priority when memory window full
    #[serde(default = "Iec104ChannelConfig::default_true")]
    pub discard_low_priority_when_window_full: bool,
    /// Merge low-priority ASDUs to last-seen one
    #[serde(default = "Iec104ChannelConfig::default_true")]
    pub merge_low_priority: bool,
    /// Low priority flushing max age (ms)
    #[serde(default = "Iec104ChannelConfig::default_flush_age_ms")]
    pub low_prio_flush_max_age_ms: u64,
    /// Whether to auto send Counter Interrogation on Active
    #[serde(default = "Iec104ChannelConfig::default_true")]
    pub auto_startup_counter_interrogation: bool,
    /// Whether to auto send General Interrogation on Active
    #[serde(default = "Iec104ChannelConfig::default_true")]
    pub auto_startup_general_interrogation: bool,
    /// General interrogation QOI for both startup and periodic reads (default20).
    #[serde(default = "Iec104ChannelConfig::default_interrogation_qoi")]
    pub interrogation_qoi: u8,
    /// Read-only counter group:1..=4 or5 for all counters; no FRZ input.
    #[serde(default = "Iec104ChannelConfig::default_counter_group")]
    pub counter_group: u8,
    /// Fixed-size background read jobs; no unbounded task-per-source spawning.
    #[serde(default = "Iec104ChannelConfig::default_interrogation_parallelism")]
    pub interrogation_parallelism: u16,
    /// Periodic General Interrogation interval in seconds (0 = disabled).
    ///
    /// Many RTU/PLC implementations stop spontaneous reporting after prolonged
    /// idle periods.  Sending GI periodically ensures fresh telemetry data.
    /// Typical production values: 300–900 s (5–15 min). Default: 600 (10 min).
    #[serde(default = "Iec104ChannelConfig::default_periodic_gi_secs")]
    pub periodic_gi_interval_secs: u32,
    /// Periodic Counter Interrogation interval in seconds (0 = disabled).
    ///
    /// Used to refresh accumulated/integrated totals (M_IT_*) that do not
    /// generate spontaneous events.  Typical: 900–3600 s. Default: 1800 (30 min).
    #[serde(default = "Iec104ChannelConfig::default_periodic_ci_secs")]
    pub periodic_ci_interval_secs: u32,
    /// Data silence timeout in seconds (0 = disabled).
    ///
    /// If no ASDU carrying process information is received within this window,
    /// the session is considered stale and a reconnect is requested.
    /// This catches the "link alive but application-layer dead" condition.
    /// Recommended: 2–3× the periodic GI interval. Default: 1800 (≈3× default GI).
    #[serde(default = "Iec104ChannelConfig::default_silence_timeout_secs")]
    pub data_silence_timeout_secs: u32,
}

/// UTC conversion requires an explicitly selected century and applicable seasonal offset.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum TimeInterpretation {
    Unknown {},
    Utc {
        century: i32,
    },
    Fixed {
        century: i32,
        standard_offset_minutes: i16,
        summer_offset_minutes: Option<i16>,
    },
}

impl Iec104ChannelConfig {
    pub(crate) const MAX_INTERROGATION_PARALLELISM: u16 = 64;

    pub fn validate(&self) -> DriverResult<()> {
        Endpoint::try_from((self.host.as_str(), self.port)).map_err(DriverError::from)?;
        InterrogationQualifier::try_from(self.interrogation_qoi)
            .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
        let counter = CounterQualifier::try_from(self.counter_group)
            .map_err(|error| DriverError::ConfigurationError(error.to_string()))?;
        if counter.freeze() != Freeze::Read {
            return Err(DriverError::ConfigurationError(
                "IEC104 automatic counter interrogation requires FRZ=read; freeze/reset has no governed automatic route".into(),
            ));
        }
        if let Some(time) = self.source_time {
            time.validate()?;
        }
        if self.max_pending_asdu_bytes < MIN_INFORMATION_BYTES {
            return Err(DriverError::ConfigurationError(format!(
                "IEC104 maxPendingAsduBytes must be at least the native I-frame envelope {MIN_INFORMATION_BYTES}"
            )));
        }
        if self.send_queue_capacity > ConnectionConfig::MAX_CONTROL_CAPACITY
            || self.max_pending_asdu_bytes > ConnectionConfig::MAX_CONTROL_CAPACITY
        {
            return Err(DriverError::ConfigurationError(format!(
                "IEC104 queue/byte capacities exceed the native upper bound {}",
                ConnectionConfig::MAX_CONTROL_CAPACITY
            )));
        }
        if self.interrogation_parallelism == 0
            || self.interrogation_parallelism > Self::MAX_INTERROGATION_PARALLELISM
            || usize::from(self.interrogation_parallelism) > self.send_queue_capacity
            || self.port == 0
            || self.t0_ms == 0
            || self.t1_ms == 0
            || self.t2_ms == 0
            || self.t3_ms == 0
            || self.t2_ms >= self.t1_ms
            || self.k_window == 0
            || self.k_window >= 32_768
            || self.w_threshold == 0
            || self.w_threshold > self.k_window
            || self.send_queue_capacity == 0
        {
            return Err(DriverError::ConfigurationError(
                "IEC 104 timers, k/w window, queue and byte budget are invalid".into(),
            ));
        }
        Ok(())
    }

    fn default_true() -> bool {
        true
    }

    fn default_port() -> u16 {
        2404
    }

    fn default_t0_ms() -> u32 {
        10_000
    }

    fn default_t1_ms() -> u32 {
        15_000
    }

    fn default_t2_ms() -> u32 {
        10_000
    }

    fn default_t3_ms() -> u32 {
        20_000
    }

    fn default_k_window() -> u16 {
        12
    }

    fn default_w_threshold() -> u16 {
        8
    }

    fn default_send_queue_capacity() -> usize {
        1024
    }

    fn default_pending_asdu_bytes() -> usize {
        1024 * 1024
    }

    fn default_flush_age_ms() -> u64 {
        2000
    }

    fn default_interrogation_qoi() -> u8 {
        20
    }

    fn default_counter_group() -> u8 {
        5
    }

    fn default_interrogation_parallelism() -> u16 {
        4
    }

    /// Default periodic GI: 600 s (10 min), within the common 300–900 s range.
    fn default_periodic_gi_secs() -> u32 {
        600
    }

    /// Default periodic CI: 1800 s (30 min), between typical 900–3600 s.
    fn default_periodic_ci_secs() -> u32 {
        1800
    }

    /// Default data silence before reconnect: 1800 s (≈3× default GI).
    fn default_silence_timeout_secs() -> u32 {
        1800
    }
}

impl TimeInterpretation {
    /// Bound the selected century and offsets before any sample or timed control uses them.
    pub fn validate(self) -> DriverResult<()> {
        let (century, standard, summer) = match self {
            Self::Unknown {} => return Ok(()),
            Self::Utc { century } => (century, 0, None),
            Self::Fixed {
                century,
                standard_offset_minutes,
                summer_offset_minutes,
            } => (century, standard_offset_minutes, summer_offset_minutes),
        };
        if !(1900..=9900).contains(&century)
            || century % 100 != 0
            || !(-840..=840).contains(&standard)
            || summer.is_some_and(|value| !(-840..=840).contains(&value))
        {
            return Err(DriverError::ConfigurationError(
                "IEC104 source time century/offset is outside its explicit domain".into(),
            ));
        }
        Ok(())
    }
}

impl DriverConfig for Iec104ChannelConfig {}

#[cfg(test)]
mod configuration_tests {
    use super::{Iec104ChannelConfig, TimeInterpretation};
    use std::error::Error as StdError;

    /// Removed qualifiers cannot be silently ignored, and timer magnitudes cannot
    /// overflow a runtime interval after accepting an engineering publication.
    #[test]
    fn interrogation_configuration_has_no_legacy_fields_or_unbounded_timers(
    ) -> Result<(), Box<dyn StdError>> {
        for field in ["startupQoi", "startupQcc"] {
            let mut value = serde_json::json!({"host":"127.0.0.1"});
            value[field] = serde_json::json!(5);
            assert!(serde_json::from_value::<Iec104ChannelConfig>(value).is_err());
        }
        for field in [
            "periodicGiIntervalSecs",
            "periodicCiIntervalSecs",
            "dataSilenceTimeoutSecs",
        ] {
            let mut value = serde_json::json!({"host":"127.0.0.1"});
            value[field] = serde_json::json!(u64::MAX);
            assert!(serde_json::from_value::<Iec104ChannelConfig>(value).is_err());
        }
        for parallelism in [0, 65] {
            let config: Iec104ChannelConfig = serde_json::from_value(
                serde_json::json!({"host":"127.0.0.1","interrogationParallelism":parallelism}),
            )?;
            assert!(config.validate().is_err());
        }
        let config: Iec104ChannelConfig = serde_json::from_value(
            serde_json::json!({"host":"127.0.0.1","sendQueueCapacity":1,"interrogationParallelism":2}),
        )?;
        assert!(config.validate().is_err());
        Ok(())
    }

    /// Applicability is explicit and malformed centuries/offsets cannot normalize into another calendar.
    #[test]
    fn explicit_time_configuration_rejects_invented_centuries_and_offsets(
    ) -> Result<(), Box<dyn StdError>> {
        for value in [
            serde_json::json!({"kind":"unknown"}),
            serde_json::json!({"kind":"utc","century":2000}),
            serde_json::json!({"kind":"fixed","century":2000,"standardOffsetMinutes":480,"summerOffsetMinutes":540}),
        ] {
            serde_json::from_value::<TimeInterpretation>(value)?.validate()?;
        }
        for value in [
            serde_json::json!({"kind":"utc"}),
            serde_json::json!({"kind":"unknown","century":2000}),
            serde_json::json!({"kind":"fixed","century":2000,"standardOffsetMinutes":900}),
            serde_json::json!({"kind":"utc","century":2026}),
        ] {
            let valid = serde_json::from_value::<TimeInterpretation>(value)
                .is_ok_and(|time| time.validate().is_ok());
            assert!(!valid);
        }
        Ok(())
    }

    #[test]
    fn invalid_ack_windows_and_timers_are_rejected_before_connecting(
    ) -> Result<(), Box<dyn StdError>> {
        let valid: Iec104ChannelConfig = serde_json::from_value(serde_json::json!({
            "host": "127.0.0.1"
        }))?;
        valid.validate()?;

        let mut invalid = valid.clone();
        invalid.k_window = 0;
        assert!(invalid.validate().is_err());
        invalid.k_window = 32_768;
        assert!(invalid.validate().is_err());
        invalid.k_window = 12;
        invalid.w_threshold = 13;
        assert!(invalid.validate().is_err());
        invalid.w_threshold = 8;
        invalid.t2_ms = invalid.t1_ms;
        assert!(invalid.validate().is_err());
        invalid.t2_ms = 10_000;
        invalid.send_queue_capacity = 0;
        assert!(invalid.validate().is_err());
        Ok(())
    }

    /// Automatic interrogation cannot smuggle freeze/reset into a read-only acquisition path.
    #[test]
    fn automatic_interrogation_denies_reserved_targets_and_counter_side_effects(
    ) -> Result<(), Box<dyn StdError>> {
        let valid: Iec104ChannelConfig =
            serde_json::from_value(serde_json::json!({"host":"127.0.0.1"}))?;
        for qoi in [0, 19, 37, 255] {
            let mut invalid = valid.clone();
            invalid.interrogation_qoi = qoi;
            assert!(invalid.validate().is_err());
        }
        for qcc in [0, 6, 63, 0x45, 0x85, 0xc5] {
            let mut invalid = valid.clone();
            invalid.counter_group = qcc;
            assert!(invalid.validate().is_err());
        }
        for qoi in 20..=36 {
            let mut current = valid.clone();
            current.interrogation_qoi = qoi;
            for qcc in 1..=5 {
                current.counter_group = qcc;
                current.validate()?;
            }
        }
        Ok(())
    }
}

impl RuntimeChannel for Iec104Channel {
    fn id(&self) -> i32 {
        self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn driver_id(&self) -> i32 {
        self.driver_id
    }

    fn collection_type(&self) -> CollectionType {
        self.collection_type
    }

    fn report_type(&self) -> ReportType {
        self.report_type
    }

    fn period(&self) -> Option<u32> {
        self.period
    }

    fn status(&self) -> Status {
        self.status
    }

    fn connection_policy(&self) -> &ConnectionPolicy {
        &self.connection_policy
    }

    fn config(&self) -> &dyn DriverConfig {
        &self.config
    }
}

/// IEC104 runtime device (per common address)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Iec104Device {
    pub id: i32,
    /// Channel ID
    pub channel_id: i32,
    /// Device Name
    pub device_name: String,
    /// Device Type
    pub device_type: String,
    /// Status
    pub status: Status,
    /// Common address (CA)
    pub ca: u16,
}

impl RuntimeDevice for Iec104Device {
    fn id(&self) -> i32 {
        self.id
    }
    fn device_name(&self) -> &str {
        &self.device_name
    }
    fn device_type(&self) -> &str {
        &self.device_type
    }
    fn channel_id(&self) -> i32 {
        self.channel_id
    }
    fn status(&self) -> Status {
        self.status
    }
}

/// IEC104 runtime point
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Iec104Point {
    pub id: i32,
    pub device_id: i32,
    pub name: String,
    pub key: String,
    pub r#type: DataPointType,
    pub data_type: DataType,
    pub access_mode: AccessMode,
    pub unit: Option<String>,
    pub min_value: Option<NumericBound>,
    pub max_value: Option<NumericBound>,
    #[serde(default)]
    pub transform: Transform,
    /// Exact monitoring field. Absent for a write-only point.
    pub read: Option<Monitoring>,
    /// The approved command coordinates. A monitoring TypeID cannot create these.
    pub write: Option<CommandTarget>,
}

/// A monitored information object in the configured device's CA.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Monitoring {
    #[serde(with = "information_address")]
    pub ioa: Address,
    pub type_id: u8,
}

/// A distinct command object, including its selection profile.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CommandTarget {
    #[serde(with = "information_address")]
    pub ioa: Address,
    pub type_id: u8,
    pub control_mode: ControlMode,
}

impl Iec104Point {
    /// Native monitoring identities with an actual configured point projection.
    pub(crate) const MONITORING_TYPES: [TypeId; 25] = [
        TypeId::M_SP_NA_1,
        TypeId::M_SP_TA_1,
        TypeId::M_DP_NA_1,
        TypeId::M_DP_TA_1,
        TypeId::M_ST_NA_1,
        TypeId::M_ST_TA_1,
        TypeId::M_BO_NA_1,
        TypeId::M_BO_TA_1,
        TypeId::M_ME_NA_1,
        TypeId::M_ME_TA_1,
        TypeId::M_ME_NB_1,
        TypeId::M_ME_TB_1,
        TypeId::M_ME_NC_1,
        TypeId::M_ME_TC_1,
        TypeId::M_IT_NA_1,
        TypeId::M_IT_TA_1,
        TypeId::M_ME_ND_1,
        TypeId::M_SP_TB_1,
        TypeId::M_DP_TB_1,
        TypeId::M_ST_TB_1,
        TypeId::M_BO_TB_1,
        TypeId::M_ME_TD_1,
        TypeId::M_ME_TE_1,
        TypeId::M_ME_TF_1,
        TypeId::M_IT_TB_1,
    ];
}

impl RuntimePoint for Iec104Point {
    fn feedback_basis(&self) -> Option<FeedbackBasis> {
        self.read
            .filter(|read| read.type_id != TypeId::M_ME_ND_1 as u8)
            .map(|_| FeedbackBasis::SourceGood)
    }

    fn retained_backing_bytes(&self) -> Option<usize> {
        self.name
            .capacity()
            .checked_add(self.key.capacity())?
            .checked_add(self.unit.as_ref().map_or(0, String::capacity))
    }

    fn id(&self) -> i32 {
        self.id
    }
    fn device_id(&self) -> i32 {
        self.device_id
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn key(&self) -> &str {
        &self.key
    }
    fn r#type(&self) -> DataPointType {
        self.r#type
    }
    fn data_type(&self) -> DataType {
        self.data_type
    }
    fn wire_data_type(&self) -> DataType {
        DataType::from(CommandCarrier {
            command: self
                .write
                .and_then(|target| TypeId::try_from(target.type_id).ok()),
            declared: self.data_type,
        })
    }
    fn access_mode(&self) -> AccessMode {
        self.access_mode
    }
    fn unit(&self) -> Option<&str> {
        self.unit.as_deref()
    }
    fn min_value(&self) -> Option<NumericBound> {
        self.min_value
    }
    fn max_value(&self) -> Option<NumericBound> {
        self.max_value
    }
    fn transform(&self) -> &Transform {
        &self.transform
    }
}

/// Configured IEC104 process-command Action with typed input parameters.
#[derive(Debug, Clone)]
pub struct Iec104Action {
    pub id: i32,
    pub device_id: i32,
    pub name: String,
    pub command: String,
    /// Ordered process-command inputs validated before configuration commit.
    pub input_parameters: Vec<Arc<dyn RuntimeParameter>>,
}

impl RuntimeAction for Iec104Action {
    fn target(&self) -> &ActionTarget {
        &ActionTarget::Parameters
    }

    fn id(&self) -> i32 {
        self.id
    }
    fn name(&self) -> &str {
        &self.name
    }
    fn device_id(&self) -> i32 {
        self.device_id
    }
    fn command(&self) -> &str {
        &self.command
    }
    fn input_parameters(&self) -> &[Arc<dyn RuntimeParameter>] {
        &self.input_parameters
    }
}

/// One configured process-command input with a complete IOA and explicit control mode.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Iec104Parameter {
    pub name: String,
    pub key: String,
    pub data_type: DataType,
    pub required: bool,
    pub default_value: Option<Value>,
    pub max_value: Option<NumericBound>,
    pub min_value: Option<NumericBound>,
    #[serde(default)]
    pub transform: Transform,
    #[serde(with = "information_address")]
    pub ioa: Address,
    pub type_id: u8,
    /// Each action input independently declares direct or select-before-operate semantics.
    #[serde(default)]
    pub control_mode: ControlMode,
}

impl Iec104Parameter {
    /// Process command identities admitted by the configured Action/control entry.
    pub(crate) const COMMAND_TYPES: [TypeId; 14] = [
        TypeId::C_SC_NA_1,
        TypeId::C_DC_NA_1,
        TypeId::C_RC_NA_1,
        TypeId::C_SE_NA_1,
        TypeId::C_SE_NB_1,
        TypeId::C_SE_NC_1,
        TypeId::C_BO_NA_1,
        TypeId::C_SC_TA_1,
        TypeId::C_DC_TA_1,
        TypeId::C_RC_TA_1,
        TypeId::C_SE_TA_1,
        TypeId::C_SE_TB_1,
        TypeId::C_SE_TC_1,
        TypeId::C_BO_TA_1,
    ];
}

impl RuntimeParameter for Iec104Parameter {
    fn name(&self) -> &str {
        &self.name
    }
    fn key(&self) -> &str {
        &self.key
    }
    fn data_type(&self) -> DataType {
        self.data_type
    }
    fn wire_data_type(&self) -> DataType {
        DataType::from(CommandCarrier {
            command: TypeId::try_from(self.type_id).ok(),
            declared: self.data_type,
        })
    }
    fn required(&self) -> bool {
        self.required
    }
    fn default_value(&self) -> Option<&Value> {
        self.default_value.as_ref()
    }
    fn max_value(&self) -> Option<NumericBound> {
        self.max_value
    }
    fn min_value(&self) -> Option<NumericBound> {
        self.min_value
    }

    fn transform(&self) -> &Transform {
        &self.transform
    }
}

/// Core transports protocol units, preserving fractions until native command admission.
/// Every admitted integer control domain fits exactly in this carrier; Boolean is only SCS.
struct CommandCarrier {
    command: Option<TypeId>,
    declared: DataType,
}

impl From<CommandCarrier> for DataType {
    fn from(value: CommandCarrier) -> Self {
        match value.command {
            Some(TypeId::C_SC_NA_1 | TypeId::C_SC_TA_1) if value.declared == DataType::Boolean => {
                DataType::Boolean
            }
            Some(
                TypeId::C_SC_NA_1
                | TypeId::C_SC_TA_1
                | TypeId::C_DC_NA_1
                | TypeId::C_DC_TA_1
                | TypeId::C_RC_NA_1
                | TypeId::C_RC_TA_1
                | TypeId::C_SE_NA_1
                | TypeId::C_SE_TA_1
                | TypeId::C_SE_NB_1
                | TypeId::C_SE_TB_1
                | TypeId::C_SE_NC_1
                | TypeId::C_SE_TC_1
                | TypeId::C_BO_NA_1
                | TypeId::C_BO_TA_1,
            ) => DataType::Float64,
            _ => value.declared,
        }
    }
}

mod information_address {
    use ng_proto_iec104::asdu::Address;
    use serde::{de::Error, Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(value: &Address, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_u32(u32::from(*value))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Address, D::Error> {
        Address::try_from(u32::deserialize(deserializer)?).map_err(D::Error::custom)
    }
}

#[cfg(test)]
mod information_address_tests {
    use super::Iec104Parameter;
    use ng_gateway_models::value::data_type::DataType;
    use ng_gateway_sdk::transform::Transform;
    use ng_proto_iec104::asdu::Address;
    use std::error::Error;

    /// Actual parameter serialization retains a high IOA and rejects values outside the wire domain.
    #[test]
    fn parameter_address_round_trip_preserves_full_width_and_rejects_truncation(
    ) -> Result<(), Box<dyn Error>> {
        let parameter = Iec104Parameter {
            name: "point".into(),
            key: "point".into(),
            data_type: DataType::Boolean,
            required: true,
            default_value: None,
            max_value: None,
            min_value: None,
            transform: Transform::default(),
            ioa: Address::MAX,
            type_id: 1,
            control_mode: Default::default(),
        };
        let encoded = serde_json::to_value(parameter)?;
        assert_eq!(encoded["ioa"], 16_777_215);
        let decoded: Iec104Parameter = serde_json::from_value(encoded.clone())?;
        assert_eq!(decoded.ioa, Address::MAX);
        for value in [
            serde_json::json!(16_777_216),
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::json!("65543"),
        ] {
            let mut invalid = encoded.clone();
            invalid["ioa"] = value;
            assert!(serde_json::from_value::<Iec104Parameter>(invalid).is_err());
        }
        Ok(())
    }
}
