//! Borrow the issued response. Only the current candidate is decoded and charged.
//! A retained MMS slice keeps the entire original native reception until its last alias.

use bytes::Bytes;
use ng_gateway_domain::{
    domain::commissioning::valid_text,
    error::{engineering::EngineeringError, NGError, NGResult},
    json_bound::value_bound_from_slice,
};
use ng_gateway_models::commissioning::{Coverage, Entry, Protocol};
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease},
    allocation::Shared,
};
use ng_gateway_sdk::southward::commissioning::Command;
use serde::{
    de::{Error as DeserializeError, SeqAccess, Visitor},
    Deserialize, Deserializer,
};
use serde_json::{value::RawValue, Deserializer as JsonDeserializer};
use std::{
    fmt::{Formatter, Result as FmtResult},
    mem::size_of,
};

/// The SDK page shape is checked against the actual producer in tests. Borrow
/// the raw array to stop even a tiny network entry from claiming an unbounded Vec.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope<'a> {
    #[serde(borrow)]
    entries: &'a RawValue,
    #[serde(borrow, default)]
    mms: Option<&'a RawValue>,
    more: bool,
    #[serde(borrow)]
    coverage: &'a RawValue,
    #[serde(borrow)]
    stage: &'a RawValue,
}

struct Body(Shared<[u8]>);

impl AsRef<[u8]> for Body {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

/// Only a qualified native monitor can supply process observations.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Admission {
    Directory,
    Monitor(Protocol),
}

impl Admission {
    fn check(self, entry: &Entry) -> NGResult<()> {
        match (self, &entry.sample) {
            (Self::Directory, None) => Ok(()),
            (Self::Monitor(expected), Some(sample))
                if expected == sample.acquisition.protocol() =>
            {
                Ok(())
            }
            _ => Err(EngineeringError::Integrity("observation scope mismatch").into()),
        }
    }
}

enum Payload {
    Empty,
    Entries {
        body: Body,
        budget: ByteBudget,
        admission: Admission,
        limit: usize,
    },
    Capture(Body),
}

/// A typed, admitted native response. Only observation and directory commands have entries.
pub(crate) struct Page {
    pub(crate) stage: String,
    pub(crate) coverage: Coverage,
    pub(crate) more: bool,
    payload: Payload,
}

/// The snapshot can transfer the exact retained charge from this transient allowance.
pub(crate) struct Row {
    pub(crate) entry: Entry,
    pub(crate) credit: ByteLease,
}

impl Page {
    pub(super) fn receive(
        original: Shared<[u8]>,
        command: &Command,
        limit: usize,
        admission: Admission,
        budget: &ByteBudget,
    ) -> NGResult<Self> {
        if !(1..=1024).contains(&limit) {
            return Err(
                EngineeringError::Integrity("invalid native commissioning page size").into(),
            );
        }
        if !original.is_admitted_by(budget) {
            return Err(
                EngineeringError::Integrity("foreign commissioning response allocation").into(),
            );
        }
        let invalid = || EngineeringError::Integrity("invalid native commissioning reply");
        let fields: Envelope<'_> = serde_json::from_slice(&original).map_err(|_| invalid())?;
        // The task already retains the bounded header and status through its
        // original context. These bounds match the source installation contract.
        if fields.coverage.get().len() > 65_536 || fields.stage.get().len() > 6 * 256 + 2 {
            return Err(EngineeringError::Capacity("native commissioning metadata").into());
        }
        let stage: String = serde_json::from_str(fields.stage.get()).map_err(|_| invalid())?;
        let coverage: Coverage =
            serde_json::from_str(fields.coverage.get()).map_err(|_| invalid())?;
        if coverage.endpoint.is_some()
            || !valid_text(&stage, 256)
            || coverage
                .generation
                .as_ref()
                .is_some_and(|v| !valid_text(v, 256))
            || coverage.complete && (fields.more || coverage.gaps > 0)
        {
            return Err(EngineeringError::Integrity("contradictory commissioning coverage").into());
        }
        let entries = fields.entries.get();
        let inner = entries
            .strip_prefix('[')
            .and_then(|s| s.strip_suffix(']'))
            .ok_or_else(invalid)?;
        let empty = inner.trim().is_empty();
        let slice = |raw: &RawValue| -> NGResult<Body> {
            let input = raw.get();
            let begin = input
                .as_ptr()
                .addr()
                .checked_sub(original.as_ptr().addr())
                .ok_or_else(invalid)?;
            let end = begin.checked_add(input.len()).ok_or_else(invalid)?;
            Ok(Body(original.clone().try_map(|bytes| {
                bytes.get(begin..end).ok_or_else(invalid)
            })?))
        };
        let payload = match (command, fields.mms) {
            (Command::Mms { .. }, Some(raw)) if empty && !fields.more && coverage.complete => {
                Payload::Capture(slice(raw)?)
            }
            (Command::Mms { .. }, _) | (_, Some(_)) => {
                return Err(EngineeringError::Integrity("invalid isolated capture result").into())
            }
            (Command::Open | Command::Close, None) => {
                if !empty || fields.more {
                    return Err(invalid().into());
                }
                Payload::Empty
            }
            (_, None) if empty => Payload::Empty,
            (_, None) => Payload::Entries {
                body: slice(fields.entries)?,
                budget: budget.clone(),
                admission,
                limit,
            },
        };
        Ok(Self {
            stage,
            coverage,
            more: fields.more,
            payload,
        })
    }

    /// Move the checked subrange without decoding or allocating another copy of an MMS message.
    pub(crate) fn into_mms(self) -> NGResult<Bytes> {
        let Payload::Capture(body) = self.payload else {
            return Err(EngineeringError::Integrity("missing MMS reply").into());
        };
        Ok(Bytes::from_owner(body))
    }

    /// The receiver cannot retain an uncharged row or consume an MMS original.
    /// A quota refusal consumes one known slot and always creates an explicit gap.
    pub(crate) fn visit(&self, accept: impl FnMut(Row) -> NGResult<()>) -> NGResult<u32> {
        let (bytes, budget, limit, admission) = match &self.payload {
            Payload::Entries {
                body,
                budget,
                limit,
                admission,
            } => (body.as_ref(), budget, *limit, *admission),
            Payload::Empty => return Ok(0),
            Payload::Capture(_) => {
                return Err(EngineeringError::Integrity("MMS body as candidate data").into())
            }
        };
        let mut scan = Rows {
            budget,
            limit,
            admission,
            accept,
            error: None,
        };
        let mut decoder = JsonDeserializer::from_slice(bytes);
        let result = decoder.deserialize_seq(&mut scan);
        if let Some(cause) = scan.error {
            return Err(cause);
        }
        result.map_err(|_| EngineeringError::Integrity("invalid native candidate array").into())
    }
}

struct Rows<'a, F> {
    budget: &'a ByteBudget,
    admission: Admission,
    limit: usize,
    accept: F,
    error: Option<NGError>,
}

impl<F: FnMut(Row) -> NGResult<()>> Rows<'_, F> {
    fn candidate(&mut self, raw: &RawValue) -> NGResult<bool> {
        let text = raw.get().as_bytes();
        // Reserve string unescaping and the stable index before bounding the
        // nested JSON. No unbounded typed Vec exists at this boundary.
        let Some(mut credit) = self.budget.reserve(
            text.len()
                .saturating_mul(2)
                .saturating_add(2 * size_of::<Entry>() + 512),
        ) else {
            return Ok(false);
        };
        let bound = value_bound_from_slice(text, 0)
            .map_err(|_| EngineeringError::Integrity("invalid native candidate value"))?;
        if !credit.grow(bound.peak) {
            return Ok(false);
        }
        let entry = serde_json::from_slice(text)
            .map_err(|_| EngineeringError::Integrity("invalid native commissioning entry"))?;
        self.admission.check(&entry)?;
        (self.accept)(Row { entry, credit })?;
        Ok(true)
    }
}

impl<'de, F: FnMut(Row) -> NGResult<()>> Visitor<'de> for &mut Rows<'_, F> {
    type Value = u32;
    fn expecting(&self, f: &mut Formatter<'_>) -> FmtResult {
        f.write_str("a bounded native commissioning page")
    }
    fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<u32, A::Error> {
        let mut dropped = 0;
        let mut count = 0;
        while let Some(raw) = sequence.next_element::<&RawValue>()? {
            if count >= self.limit {
                self.error = Some(
                    EngineeringError::Limit {
                        resource: "native_page_entries",
                        requested: count + 1,
                        maximum: self.limit,
                    }
                    .into(),
                );
                return Err(A::Error::custom("too many native candidates"));
            }
            count += 1;
            match self.candidate(raw) {
                Ok(false) => dropped += 1,
                Ok(true) => {}
                Err(cause) => {
                    self.error = Some(cause);
                    return Err(A::Error::custom("rejected native candidate"));
                }
            }
        }
        Ok(dropped)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_gateway_models::{
        commissioning::{Acquisition, EntryKind, ObservedValue},
        sample::SourceQuality,
    };
    use ng_gateway_sdk::southward::commissioning::{MmsService, Page as WirePage};
    use serde_json::json;
    use std::error::Error;

    fn packet(rows: usize) -> Result<Vec<u8>, Box<dyn Error>> {
        let entry = Entry {
            parent: "4660".into(),
            native_id: "4660:1:1".into(),
            label: "quoted \"ready\"".into(),
            purpose: EntryKind::Point,
            key: None,
            data_type: None,
            unit: None,
            readable: true,
            writable: false,
            configuration: json!({"ioa":1,"typeId":1,"nested":{"raw":["A","B"]}}),
            sample: None,
            unavailable: None,
        };
        Ok(serde_json::to_vec(&WirePage {
            entries: vec![entry; rows],
            coverage: Coverage {
                complete: true,
                ..Coverage::default()
            },
            stage: "observing".into(),
            ..WirePage::default()
        })?)
    }

    #[test]
    fn mms_body_keeps_the_exact_received_slice_and_charge_through_the_last_alias(
    ) -> Result<(), Box<dyn Error>> {
        let budget = ByteBudget::try_new(1024 * 1024)?;
        let original = budget.used_bytes();
        let value = r#"{ "original" : [ 1, 2.50, "a" ] }"#;
        let bytes = serde_json::to_vec(&WirePage {
            stage: "mms_record".into(),
            coverage: Coverage {
                complete: true,
                ..Coverage::default()
            },
            mms: Some(RawValue::from_string(value.into())?),
            ..WirePage::default()
        })?;
        let native = Shared::try_from_slice(&budget, &bytes)?;
        let used = budget.used_bytes();
        let begin = native.as_ptr().addr();
        let end = begin + native.len();
        let command = Command::Mms {
            service: MmsService::Directory,
            request: "{}".into(),
        };
        assert!(Page::receive(
            native.clone(),
            &Command::Next,
            4,
            Admission::Directory,
            &budget
        )
        .is_err());
        let page = Page::receive(native, &command, 4, Admission::Directory, &budget)?;
        assert!(page.visit(|_| Ok(())).is_err());
        let body = page.into_mms()?;
        assert_eq!(body.as_ref(), value.as_bytes());
        assert!(begin <= body.as_ptr().addr() && body.as_ptr().addr() + body.len() <= end);
        let survivor = body.slice(..1);
        drop(body);
        assert_eq!(budget.used_bytes(), used);
        drop(survivor);
        assert_eq!(budget.used_bytes(), original);
        Ok(())
    }

    #[test]
    fn subscription_page_preserves_revised_intervals_and_refuses_wrong_protocol(
    ) -> Result<(), Box<dyn Error>> {
        let budget = ByteBudget::try_new(1024 * 1024)?;
        let baseline = budget.used_bytes();
        for revised_sampling_ms in [0.5, 250.0] {
            let mut response = serde_json::from_slice::<WirePage>(&packet(1)?)?;
            let acquisition = Acquisition::OpcuaSubscription {
                requested_sampling_ms: 75,
                requested_publishing_ms: 250,
                requested_queue_size: 4,
                revised_sampling_ms,
                revised_publishing_ms: 250.0,
                revised_queue_size: 4,
                discard_oldest: true,
            };
            response.entries[0].sample = Some(ObservedValue {
                acquisition,
                value_present: true,
                value: json!(36),
                origin: None,
                received_ms: 1,
                source_time: None,
                quality: Some(SourceQuality::default()),
            });
            let bytes = serde_json::to_vec(&response)?;
            let input = Shared::try_from_slice(&budget, &bytes)?;
            let wrong = Page::receive(
                input.clone(),
                &Command::Next,
                1,
                Admission::Monitor(Protocol::Iec104),
                &budget,
            )?;
            assert!(wrong.visit(|_| Ok(())).is_err());
            let page = Page::receive(
                input,
                &Command::Next,
                1,
                Admission::Monitor(Protocol::OpcUa),
                &budget,
            )?;
            let mut seen = 0;
            assert_eq!(
                page.visit(|row| {
                    assert_eq!(row.entry.sample.map(|s| s.acquisition), Some(acquisition));
                    seen += 1;
                    Ok(())
                })?,
                0
            );
            assert_eq!(seen, 1);
        }
        assert_eq!(budget.used_bytes(), baseline);
        Ok(())
    }

    #[test]
    fn metadata_cannot_masquerade_as_a_sample_or_cross_protocols() -> Result<(), Box<dyn Error>> {
        let budget = ByteBudget::try_new(1024 * 1024)?;
        let baseline = budget.used_bytes();
        let mut packet = serde_json::from_slice::<WirePage>(&packet(1)?)?;
        let unsampled = Shared::try_from_slice(&budget, &serde_json::to_vec(&packet)?)?;
        let scope = Admission::Monitor(Protocol::Iec104);
        let missing = Page::receive(unsampled, &Command::Next, 1, scope, &budget)?;
        assert!(missing.visit(|_| Ok(())).is_err());
        drop(missing);
        packet.entries[0].sample = Some(ObservedValue {
            acquisition: Acquisition::Iec104 {
                cause: 20,
                originator: 7,
                negative: false,
            },
            value_present: true,
            value: json!(true),
            origin: None,
            received_ms: 1,
            source_time: None,
            quality: Some(SourceQuality {
                test: Some(false),
                ..SourceQuality::default()
            }),
        });
        let original = Shared::try_from_slice(&budget, &serde_json::to_vec(&packet)?)?;
        for expected in [
            Admission::Directory,
            Admission::Monitor(Protocol::OpcUa),
            Admission::Monitor(Protocol::Iec61850),
            scope,
        ] {
            let view = Page::receive(original.clone(), &Command::Next, 1, expected, &budget)?;
            let mut seen = 0;
            let outcome = view.visit(|_| {
                seen += 1;
                Ok(())
            });
            if expected == scope {
                assert_eq!(outcome?, 0);
                assert_eq!(seen, 1);
            } else {
                assert!(matches!(
                    outcome,
                    Err(NGError::Engineering(EngineeringError::Integrity(
                        "observation scope mismatch"
                    )))
                ));
                assert_eq!(seen, 0);
            }
        }
        drop(original);
        assert_eq!(budget.used_bytes(), baseline);
        Ok(())
    }

    #[test]
    fn native_page_limit_origin_and_late_row_failures_release_every_lease(
    ) -> Result<(), Box<dyn Error>> {
        let budget = ByteBudget::try_new(1024 * 1024)?;
        let foreign = ByteBudget::try_new(1024 * 1024)?;
        let original = budget.used_bytes();
        let received = Shared::try_from_slice(&budget, &packet(4)?)?;
        let entered = budget.used_bytes();
        assert!(Page::receive(
            received.clone(),
            &Command::Next,
            4,
            Admission::Directory,
            &foreign
        )
        .is_err());
        assert!(Page::receive(
            received.clone(),
            &Command::Open,
            4,
            Admission::Directory,
            &budget
        )
        .is_err());
        let small = Page::receive(
            received.clone(),
            &Command::Next,
            3,
            Admission::Directory,
            &budget,
        )?;
        let mut n = 0;
        let oversized = small.visit(|row| {
            assert!(row.credit.is_admitted_by(&budget));
            assert_eq!(row.entry.label, "quoted \"ready\"");
            n += 1;
            Ok(())
        });
        assert!(matches!(
            oversized,
            Err(NGError::Engineering(EngineeringError::Limit {
                resource: "native_page_entries",
                requested: 4,
                maximum: 3
            }))
        ));
        assert_eq!(n, 3);
        assert_eq!(budget.used_bytes(), entered);
        drop(small);
        let page = Page::receive(received, &Command::Next, 4, Admission::Directory, &budget)?;
        let mut seen = 0;
        let result = page.visit(|_| {
            seen += 1;
            if seen == 3 {
                return Err(EngineeringError::Deadline.into());
            }
            Ok(())
        });
        assert!(matches!(
            result,
            Err(NGError::Engineering(EngineeringError::Deadline))
        ));
        assert_eq!(seen, 3);
        assert_eq!(budget.used_bytes(), entered);
        let hold = budget
            .reserve(budget.limit() - entered)
            .ok_or("cannot fill original")?;
        let lost = page.visit(|_| Err(EngineeringError::Integrity("unadmitted entry").into()))?;
        assert_eq!(lost, 4);
        drop(hold);
        drop(page);
        assert_eq!(budget.used_bytes(), original);
        Ok(())
    }

    #[test]
    fn a_full_page_never_holds_the_decoded_backing_of_the_previous_entry(
    ) -> Result<(), Box<dyn Error>> {
        let budget = ByteBudget::try_new(1024 * 1024)?;
        let mut single = 0;
        for count in [1, 256] {
            let received = Shared::try_from_slice(&budget, &packet(count)?)?;
            let baseline = budget.used_bytes();
            let page = Page::receive(received, &Command::Next, 256, Admission::Directory, &budget)?;
            let mut visited = 0;
            assert_eq!(
                page.visit(|row| {
                    let actual = budget.used_bytes() - baseline;
                    assert_eq!(actual, row.credit.bytes());
                    if single == 0 {
                        single = actual;
                    }
                    assert_eq!(actual, single);
                    visited += 1;
                    Ok(())
                })?,
                0
            );
            assert_eq!(visited, count);
            assert_eq!(budget.used_bytes(), baseline);
        }
        println!("native_page_rows=1/256 decoded_peak={single}");
        Ok(())
    }
}
