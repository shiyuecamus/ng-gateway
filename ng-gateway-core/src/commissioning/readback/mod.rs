//! Independently query exactly one previously confirmed destination. No active
//! southward service, resending, or caller-supplied network target can enter here.

use super::{CommissioningService, Right};
use bytes::Bytes;
use chrono::Utc;
use ng_gateway_domain::{
    domain::{
        capability::CapabilityTarget,
        commissioning::{
            invalid,
            verification::{
                record::{
                    ContentDigest, ObservationDigest, Output, Position, Proof, Receipt,
                    ReceiptDigest,
                },
                Inspection, Query, Readback, Row,
            },
        },
        configuration::ConfigurationRevision,
    },
    error::{auth::AuthError, engineering::EngineeringError, NGError, NGResult},
    ports::commissioning::Operator,
};
use ng_gateway_models::{
    commissioning::{EvidenceKind, Finding},
    sample::PointSample,
};
use ng_gateway_sdk::delivery::readback::{Locator, Observation, Reader, Request};
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

/// ThingsBoard can omit null-valued optional members. A typed value must
/// round-trip to the entire registered sample and cannot introduce extra keys.
fn contains_original(expected: &Value, actual: &Value) -> bool {
    match (expected, actual) {
        (Value::Object(left), Value::Object(right)) => right
            .iter()
            .all(|(key, value)| left.get(key).is_some_and(|v| contains_original(v, value))),
        _ => expected == actual,
    }
}

fn compare_telemetry(sample: &PointSample, key: &str, time: i64, value: Value) -> Finding {
    if key != sample.point_key.as_ref() {
        return Finding::Conflict;
    }
    if Some(time) != sample.data_time().map(|d| d.time.timestamp_millis()) {
        return Finding::NotFound;
    }
    let Ok(observed) = PointSample::deserialize(&value) else {
        return Finding::Conflict;
    };
    if observed == *sample
        && serde_json::to_value(sample).is_ok_and(|expected| contains_original(&expected, &value))
    {
        Finding::Matched
    } else {
        Finding::Conflict
    }
}

fn compare(registered: &Receipt, expected: &Locator, source: Observation) -> NGResult<Finding> {
    let sample = &registered.sample;
    Ok(match source {
        Observation::Absent => Finding::NotFound,
        Observation::Forbidden => Finding::Forbidden,
        Observation::Ambiguous => Finding::Ambiguous,
        Observation::Record {
            location,
            payload,
            key,
            properties,
            event_ms,
        } => {
            if !expected.same_position(&location) {
                return Ok(Finding::Conflict);
            }
            let (message, success) = match &registered.output {
                Output::EncodedSample(v) => (v, Finding::Matched),
                Output::CanonicalOnlyMappingUnverified(v) => (v, Finding::OriginalOnly),
                _ => return Ok(Finding::Conflict),
            };
            let (time, headers) = match &message.position {
                Position::Kafka {
                    event_ms,
                    properties_sha256,
                    ..
                }
                | Position::Pulsar {
                    event_ms,
                    properties_sha256,
                    ..
                } => (*event_ms, *properties_sha256),
                Position::Mqtt { .. } => return Ok(Finding::Conflict),
            };
            if ContentDigest::try_from(payload)? == message.payload_sha256
                && Some(ContentDigest::try_from(key)?) == message.key_sha256
                && ContentDigest::try_from(properties)? == headers
                && event_ms == time
            {
                success
            } else {
                Finding::Conflict
            }
        }
        Observation::Telemetry { key, time, value } => {
            if !matches!(expected, Locator::ThingsBoard { .. }) {
                return Ok(Finding::Conflict);
            }
            compare_telemetry(sample, &key, time, value)
        }
        Observation::Node {
            namespace,
            node,
            value,
            status,
            metadata,
            source,
            server,
        } => {
            if !expected.same_position(&Locator::Opcua { namespace, node }) {
                return Ok(Finding::Conflict);
            }
            let mut canonical = serde_json::to_value(sample)?;
            let fields = canonical
                .as_object_mut()
                .ok_or(EngineeringError::Integrity("invalid retained UA sample"))?;
            let original_value = fields
                .remove("value")
                .ok_or(EngineeringError::Integrity("missing retained UA value"))?;
            fields.remove("pointId");
            fields.remove("pointKey");
            let Some(actual) = metadata.as_object() else {
                return Ok(Finding::Conflict);
            };
            if actual.get("origin").is_none() || actual.get("receivedTime").is_none() {
                Finding::Conflict
            } else if fields.get("origin") != actual.get("origin")
                || fields.get("receivedTime") != actual.get("receivedTime")
            {
                Finding::Superseded
            } else if status == 0
                && original_value == value
                && source == sample.source_time.map(|time| time.timestamp_millis())
                && server == sample.received_time.map(|time| time.timestamp_millis())
                && fields == actual
            {
                Finding::Matched
            } else {
                Finding::Conflict
            }
        }
    })
}

/// Validate all paths before returning a prior result. A corrupt later row may
/// not be hidden by the first matching idempotency key.
fn evidence(
    row: &Row,
    target: Readback,
) -> NGResult<(Box<Receipt>, ReceiptDigest, Option<Inspection>)> {
    let invalid = || EngineeringError::Integrity("inconsistent inspection history");
    let mut delivery = None;
    let mut existing = None;
    if row.more_outputs || row.point_id != target.point_id {
        return Err(invalid().into());
    }
    for output in &row.outputs {
        if output.app_id != target.app_id {
            return Err(invalid().into());
        }
        match output.proof(target.run_id, row.point_id, &row.key)? {
            Proof::Producer(proof)
                if proof.delivery_id == target.delivery_id
                    && output.kind == EvidenceKind::Delivery =>
            {
                let digest = ReceiptDigest(
                    <[u8; 32]>::from(Sha256::digest(output.original.get().as_bytes())).into(),
                );
                if delivery.replace((proof, digest)).is_some() {
                    return Err(invalid().into());
                }
            }
            Proof::Reader(previous) if previous.target.check_id == target.check_id => {
                if previous.target != target {
                    return Err(NGError::ConfigurationConflict(
                        "inspection id was already used".into(),
                    ));
                }
                if existing.replace((*previous, &output.field)).is_some() {
                    return Err(invalid().into());
                }
            }
            Proof::Producer(_) | Proof::Reader(_) => {}
        }
    }
    let (receipt, digest) = delivery.ok_or(EngineeringError::NotFound("delivery evidence"))?;
    if existing.as_ref().is_some_and(|(check, field)| {
        check.receipt_sha256 != digest || field.as_str() != receipt.output.field()
    }) {
        return Err(invalid().into());
    }
    Ok((receipt, digest, existing.map(|(result, _)| result)))
}

impl CommissioningService {
    pub(super) async fn inspect_destination(
        &self,
        actor: Operator,
        target: Readback,
    ) -> NGResult<Inspection> {
        if target.delivery_id.is_nil() || target.app_id < 1 || target.point_id < 1 {
            return Err(invalid("invalid delivery inspection"));
        }
        let access = self.access(&actor, Right::Verify).await?;
        let _permit = Arc::clone(&self.jobs)
            .try_acquire_owned()
            .map_err(|_| EngineeringError::Capacity("output readers"))?;
        let _credit = self
            .budget
            .reserve(4 * 1024 * 1024)
            .ok_or(EngineeringError::Capacity("output verification"))?;
        let page = self
            .store
            .verification(
                access,
                Query {
                    run_id: target.run_id,
                    point_id: Some(target.point_id),
                    app_id: Some(target.app_id),
                    limit: 1,
                    after: 0,
                },
                self.browse_bytes,
            )
            .await?;
        if !page.summary.activated {
            return Err(invalid("the original activation did not succeed"));
        }
        let row = page
            .rows
            .into_iter()
            .next()
            .ok_or(EngineeringError::NotFound("delivery evidence"))?;
        let (record, receipt_sha256, prior) = evidence(&row, target)?;
        if let Some(saved) = prior {
            return Ok(saved);
        }
        let revision = u64::from(record.application_revision);
        let selected = self
            .limits
            .readers
            .iter()
            .filter(|r| {
                r.app_id == target.app_id
                    && r.revision == revision
                    && r.device_id.is_none_or(|id| id == row.device_id)
            })
            .max_by_key(|reader| reader.device_id.is_some());
        let (finding, observed_sha256) = if let Some(reader) = selected {
            if let Some(locator) = record.locator(reader.sink) {
                match self.observe_output(&actor, reader, locator.clone()).await {
                    Ok((observed, digest)) => (compare(&record, &locator, observed)?, Some(digest)),
                    Err(NGError::Authentication(_)) => (Finding::Forbidden, None),
                    Err(cause) => {
                        let category = match cause {
                            NGError::ServiceUnavailable => "not_ready",
                            NGError::ConfigurationError(_) => "configuration",
                            NGError::ConfigurationConflict(_) => "revision_changed",
                            NGError::ResourceExhausted(_) => "capacity",
                            NGError::Timeout(_) => "deadline",
                            NGError::Json(_) => "invalid_reader_response",
                            _ => "reader_failed",
                        };
                        tracing::warn!(
                            category,
                            app_id = target.app_id,
                            point_id = target.point_id,
                            elapsed_ms = actor.received_at.elapsed().as_millis(),
                            "Output readback unavailable"
                        );
                        (Finding::Unavailable, None)
                    }
                }
            } else {
                (Finding::Ambiguous, None)
            }
        } else {
            (Finding::Unconfigured, None)
        };
        let receipt = Inspection {
            target,
            reader: selected.map(|reader| reader.identity.clone()),
            finding,
            observed_sha256,
            receipt_sha256,
            finished_ms: Utc::now().timestamp_millis(),
        };
        let current = self.access(&actor, Right::Verify).await?;
        if current.policy_revision != access.policy_revision {
            return Err(AuthError::Forbidden.into());
        }
        self.store.inspection(current, receipt.clone()).await?;
        Ok(receipt)
    }

    async fn observe_output(
        &self,
        actor: &Operator,
        reader: &Reader,
        locator: Locator,
    ) -> NGResult<(Observation, ObservationDigest)> {
        let timeout = Duration::from_millis(u64::from(reader.timeout_ms)).min(self.timeout);
        let deadline = actor
            .received_at
            .checked_add(timeout)
            .ok_or(EngineeringError::Deadline)?;
        let id = reader.sink.id();
        let cancel = CancellationToken::new();
        let _retire = cancel.clone().drop_guard();
        let revision = ConfigurationRevision::try_from(i64::try_from(reader.revision)?)
            .map_err(|_| invalid("invalid reader revision"))?;
        let binding = self
            .capabilities
            .bind(
                CapabilityTarget::App(reader.app_id),
                vec![id.into()],
                revision,
                actor.principal.clone(),
                deadline,
                cancel,
            )
            .await?;
        let accepted = binding.admit(id.into()).await?;
        let data = serde_json::to_vec(&Request {
            reader: reader.clone(),
            locator,
        })?;
        if data.len() > accepted.max_request_bytes() {
            return Err(EngineeringError::Capacity("verification locator").into());
        }
        let result = accepted.execute(Bytes::from(data)).await?;
        binding.verify().await?;
        let response: Observation = serde_json::from_slice(result.as_ref())?;
        Ok((
            response,
            ObservationDigest(<[u8; 32]>::from(Sha256::digest(result.as_ref())).into()),
        ))
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/commissioning_readback.rs"]
mod tests;
