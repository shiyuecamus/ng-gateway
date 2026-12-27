//! Private, bounded readback of a recorded output. No public capability endpoint
//! accepts these requests. The host supplies a deployment profile and a stored locator.

use crate::{
    capability::Definition,
    error::{NorthwardError, NorthwardResult},
};
use ng_gateway_models::artifact_platform::BinaryOsType;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, fs::File, io::Read, path::PathBuf};
use uuid::Uuid;

/// Classification of one authorized independent reader.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Sink {
    /// A consumer manually assigned one partition and offset.
    Kafka,
    /// A non-durable reader of a producer-assigned message.
    Pulsar,
    /// A local, independent UA client.
    Opcua,
    /// Actual platform history, independently of the MQTT session.
    ThingsBoard,
}

impl Sink {
    /// Exact internal capability, unavailable through user-supplied capability requests.
    pub const fn id(self) -> &'static str {
        match self {
            Self::Kafka => "ng:northward:kafka:readback:boot",
            Self::Pulsar => "ng:northward:pulsar:readback:boot",
            Self::Opcua => "ng:northward:opcua-server:readback:boot",
            Self::ThingsBoard => "ng:northward:thingsboard:readback:boot",
        }
    }

    /// Host checks this separately from the public inventory and caller's publish authority.
    pub fn private(id: &str) -> bool {
        [Self::Kafka, Self::Pulsar, Self::Opcua, Self::ThingsBoard]
            .iter()
            .any(|sink| sink.id() == id)
    }

    /// A single reader is always subject to the original execution and response admission.
    pub const fn definition(self) -> Definition {
        Definition {
            id: self.id(),
            permission_scope: "engineering:verify",
            resource_permission: None,
            platforms: &[
                BinaryOsType::Linux,
                BinaryOsType::Mac,
                BinaryOsType::Windows,
            ],
            request_schema: r#"{"type":"object","required":["reader","locator"],"additionalProperties":false,"properties":{"reader":{"type":"object"},"locator":{"type":"object"}}}"#,
            response_schema: r#"{"type":"object"}"#,
            max_request_bytes: 32768,
            max_response_bytes: 262144,
            timeout_ms: 15000,
            requires_ready: true,
        }
    }
}

/// The installed configuration is the only source of target addresses and material paths.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reader {
    /// Auditable source identity. No credentials in names or URLs.
    pub identity: String,
    /// Bound application instance selector.
    pub app_id: i32,
    /// A later configuration cannot reuse this authorization.
    pub revision: u64,
    /// Original installed output kind.
    pub sink: Sink,
    /// Exact approved listener or broker. The plugin checks the installed endpoint as well.
    pub endpoint: String,
    /// Optional device restriction. Required when mapping one platform entity.
    pub device_id: Option<i32>,
    /// The platform device UUID; never inferred from an ambiguous name.
    pub entity: Option<Uuid>,
    /// Local, read-only credential material. Never supplied by an operator's browser.
    pub credential_file: Option<PathBuf>,
    /// Maximum original message or platform page.
    pub max_bytes: u32,
    /// Includes dispatch, waiting and decoding.
    pub timeout_ms: u32,
}

impl Reader {
    /// Reject ambiguous grants before a runtime can be published.
    pub fn valid(&self) -> bool {
        self.app_id > 0
            && (1..=i64::MAX as u64).contains(&self.revision)
            && (1..=128).contains(&self.identity.len())
            && self
                .identity
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
            && (1..=2048).contains(&self.endpoint.len())
            && !self
                .endpoint
                .chars()
                .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '@' | '?' | '#'))
            && self.device_id.is_none_or(|id| id > 0)
            && (1024..=1024 * 1024).contains(&self.max_bytes)
            && (100..=15000).contains(&self.timeout_ms)
            && self
                .credential_file
                .as_ref()
                .is_none_or(|file| file.is_absolute() && file.as_os_str().len() <= 4096)
            && match self.sink {
                Sink::ThingsBoard => {
                    self.device_id.is_some()
                        && self.entity.is_some_and(|v| !v.is_nil())
                        && self.credential_file.is_some()
                }
                _ => self.entity.is_none(),
            }
    }

    /// Read one regular material file under the bounded worker. Never include content or
    /// locally identifying paths in errors or responses.
    pub fn credential(&self) -> NorthwardResult<Option<Vec<u8>>> {
        let Some(path) = &self.credential_file else {
            return Ok(None);
        };
        let file = File::open(path).map_err(|_| unavailable())?;
        let metadata = file.metadata().map_err(|_| unavailable())?;
        if !metadata.is_file() || !(1..=65536).contains(&metadata.len()) {
            return Err(unavailable());
        }
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.take(65537)
            .read_to_end(&mut bytes)
            .map_err(|_| unavailable())?;
        if bytes.len() as u64 != metadata.len() {
            return Err(unavailable());
        }
        Ok(Some(bytes))
    }
}

/// One output location, reconstructed exclusively from a confirmed delivery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Locator {
    /// One producer position, no subscription or offset commit.
    Kafka {
        topic: String,
        partition: i32,
        offset: i64,
    },
    /// Exact physical topic and message ID.
    Pulsar {
        topic: String,
        ledger: u64,
        entry: u64,
        partition: Option<i32>,
        batch: Option<i32>,
    },
    /// The applied node, together with its source metadata.
    Opcua { namespace: String, node: String },
    /// One historical telemetry key at the exact encoded timestamp.
    ThingsBoard { key: String, ts: i64 },
}

impl Locator {
    /// Physical positions are meaningful only in the requested transport.
    /// Pulsar's proto2 default for an absent partition or batch is -1.
    pub fn valid_for(&self, sink: Sink) -> bool {
        let text = |s: &str, max: usize| !s.is_empty() && s.len() <= max && !s.contains('\0');
        match (self, sink) {
            (
                Self::Kafka {
                    topic,
                    partition,
                    offset,
                },
                Sink::Kafka,
            ) => text(topic, 249) && *partition >= 0 && *offset >= 0,
            (
                Self::Pulsar {
                    topic,
                    partition,
                    batch,
                    ..
                },
                Sink::Pulsar,
            ) => {
                text(topic, 4096)
                    && partition.is_none_or(|value| value >= -1)
                    && batch.is_none_or(|value| value >= -1)
            }
            (Self::Opcua { namespace, node }, Sink::Opcua) => {
                text(namespace, 4096) && text(node, 4096)
            }
            (Self::ThingsBoard { key, .. }, Sink::ThingsBoard) => {
                text(key, 256) && !key.contains(',')
            }
            _ => false,
        }
    }

    /// Compare the observed position without conflating invalid negative values with absence.
    pub fn same_position(&self, actual: &Self) -> bool {
        match (self, actual) {
            (
                Self::Pulsar {
                    topic,
                    ledger,
                    entry,
                    partition,
                    batch,
                },
                Self::Pulsar {
                    topic: t,
                    ledger: l,
                    entry: e,
                    partition: p,
                    batch: b,
                },
            ) => {
                self.valid_for(Sink::Pulsar)
                    && actual.valid_for(Sink::Pulsar)
                    && topic == t
                    && ledger == l
                    && entry == e
                    && partition.unwrap_or(-1) == p.unwrap_or(-1)
                    && batch.unwrap_or(-1) == b.unwrap_or(-1)
            }
            _ => self == actual,
        }
    }
}

/// All challenge data is generated by the installed host.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// One authorization profile.
    pub reader: Reader,
    /// No upload of expected values, hashes or positive results.
    pub locator: Locator,
}

impl Request {
    /// An arbitrary request cannot rebind the target, key, image or limits.
    pub fn decode(data: &[u8], sink: Sink, app: i32) -> NorthwardResult<Self> {
        let parsed: Self = serde_json::from_slice(data).map_err(|_| unavailable())?;
        if !parsed.reader.valid()
            || parsed.reader.app_id != app
            || parsed.reader.sink != sink
            || !parsed.locator.valid_for(sink)
        {
            return Err(unavailable());
        }
        Ok(parsed)
    }
}

/// Values that an independent reader actually obtained, not its interpretation of success.
#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Observation {
    /// Coordinates already matched in the native reader. These digests are computed from its bytes.
    Record {
        location: Locator,
        payload: String,
        key: String,
        properties: String,
        event_ms: i64,
    },
    /// Actual value, device status and source metadata read from a UA session.
    Node {
        namespace: String,
        node: String,
        value: Value,
        status: u32,
        metadata: Value,
        source: Option<i64>,
        server: Option<i64>,
    },
    /// One unaggregated platform row.
    Telemetry {
        key: String,
        time: i64,
        value: Value,
    },
    /// Identity has advanced or the original has left retention.
    Absent,
    /// An independent reader could not choose a single matching original.
    Ambiguous,
    /// The configured source rejected this operation.
    Forbidden,
}

impl Observation {
    /// Compare every producer property and retain only fixed-size digests across the bridge.
    pub fn record(
        location: Locator,
        payload: &[u8],
        key: &[u8],
        properties: &BTreeMap<&str, &str>,
        event_ms: i64,
    ) -> NorthwardResult<Self> {
        let fingerprint = |data: &[u8]| hex::encode(Sha256::digest(data));
        Ok(Self::Record {
            location,
            payload: fingerprint(payload),
            key: fingerprint(key),
            properties: fingerprint(&serde_json::to_vec(properties).map_err(|_| unavailable())?),
            event_ms,
        })
    }
}

/// Use one non-sensitive refusal for private material, source identity and malformed challenges.
pub fn unavailable() -> NorthwardError {
    NorthwardError::ConfigurationError {
        message: "independent output reader is unavailable".into(),
    }
}
