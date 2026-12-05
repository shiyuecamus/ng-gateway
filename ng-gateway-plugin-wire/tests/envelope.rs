//! JSON contract checks through the public crate path.

use ng_gateway_plugin_wire::envelope::{EnvelopeKind, WireEnvelope, WireEnvelopeRef, WirePayload};
use serde_json::{Result as JsonResult, Value};

#[test]
fn borrowing_keeps_wire_shape() -> JsonResult<()> {
    let samples = [
        (
            r#"{"boot_contract":"boot","event":{"kind":"telemetry"},"envelope":{"ts_ms":1734870900000,"app":{"id":1,"name":"app","plugin_type":"pulsar"},"device":{"id":10,"name":"point-source","type":null}},"payload":{"data":{"sample":"9007199254740993"}}}"#,
            EnvelopeKind::Telemetry,
        ),
        (
            r#"{"boot_contract":"boot","event":{"kind":"write_point"},"payload":{"data":{"value":0}}}"#,
            EnvelopeKind::WritePoint,
        ),
    ];
    for (sample, expected_kind) in samples {
        let owned: WireEnvelope<Value> = serde_json::from_str(sample)?;
        assert_eq!(owned.event.kind, expected_kind);
        let borrowed = WireEnvelopeRef {
            boot_contract: &owned.boot_contract,
            event: owned.event,
            envelope: owned.envelope.as_ref(),
            payload: WirePayload {
                data: &owned.payload.data,
            },
        };
        assert_eq!(serde_json::to_string(&owned)?, sample);
        assert_eq!(serde_json::to_string(&borrowed)?, sample);
    }
    Ok(())
}

#[test]
fn unknown_fields_are_rejected() {
    for invalid in [
        r#"{"boot_contract":"boot","event":{"kind":"telemetry","extra":1},"payload":{"data":{}}}"#,
        r#"{"boot_contract":"boot","event":{"kind":"other"},"payload":{"data":{}}}"#,
        r#"{"boot_contract":"boot","event":{"kind":"telemetry"},"payload":{"data":{},"other":null}}"#,
    ] {
        assert!(serde_json::from_str::<WireEnvelope<Value>>(invalid).is_err());
    }
}
