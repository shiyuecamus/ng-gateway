//! Stable routing preserves literal identity semantics while refusing expansion before allocation.
use super::*;
use crate::{mapping::control::MappingControl, payload::UplinkEventKind};
use ::chrono::Utc;
use std::{error::Error, sync::Arc};

/// Borrow an explicit stable identity context without host metadata or runtime services.
fn context(name: &str) -> RenderContext<'_> {
    RenderContext {
        control: MappingControl::default(),
        app_id: -7,
        app_name: Arc::from("app&name"),
        plugin_type: Arc::from("pulsar"),
        event_kind: UplinkEventKind::Telemetry,
        ts: Utc::now(),
        device_id: -9,
        device_name: name,
        device_type: None,
        channel_name: None,
    }
}

/// Migrated basic interpolation assertion: current routing accepts stable identity fields.
#[test]
fn render_basic() -> Result<(), Box<dyn Error>> {
    let ctx = context("1");
    assert_eq!(
        ctx.render_stream_routing("x.{{device_name}}.y", 5)?,
        "x.1.y"
    );
    Ok(())
}

/// The old generic default-helper example is outside the existing routing grammar.
/// Keep it as a negative routing regression instead of silently admitting a helper.
#[test]
fn render_default() {
    let ctx = context("device");
    assert!(matches!(
        ctx.render_stream_routing(r#"x.{{default missing "d"}}.y"#, 64),
        Err(RoutingError::InvalidTemplate(_))
    ));
}

/// Unicode limits count wire bytes; exact and one-byte-short bounds remain distinct.
#[test]
fn exact_utf8_byte_limit_and_missing_optional_fields() -> Result<(), Box<dyn Error>> {
    let mut ctx = context("界&/");
    let template = "{{ app_id }}.{{device_name}}.{{device_type}}.{{channel_name}}";
    assert!(matches!(
        ctx.render_stream_routing(template, 64),
        Err(RoutingError::Missing("device_type"))
    ));
    ctx.device_type = Some("meter");
    ctx.channel_name = Some("机架");
    let rendered = ctx.render_stream_routing(template, 64)?;
    assert_eq!(rendered, "-7.界&/.meter.机架");
    assert_eq!(
        ctx.render_stream_routing(template, rendered.len())?,
        rendered
    );
    assert!(matches!(
        ctx.render_stream_routing(template, rendered.len() - 1),
        Err(RoutingError::Limit { .. })
    ));
    Ok(())
}

/// Repeated substitutions cannot allocate a much larger string before checking its ceiling.
#[test]
fn expansion_is_refused_before_output_allocation_and_can_recover() -> Result<(), Box<dyn Error>> {
    let huge = "界".repeat(65536);
    let ctx = context(&huge);
    assert!(matches!(
        ctx.render_stream_routing("{{device_name}}{{device_name}}", 16),
        Err(RoutingError::Limit { limit: 16 })
    ));
    assert_eq!(ctx.render_stream_routing("{{device_id}}", 2)?, "-9");
    Ok(())
}

/// Existing rejected time/helper syntax is not widened by the bounded renderer.
#[test]
fn malformed_or_unstable_templates_fail_before_length_admission() {
    let ctx = context("device");
    for template in [
        "{{yyyy}}",
        "{{#if device_id}}x{{/if}}",
        "{bad}",
        "{{device_name",
        "x.{{a}}.y",
    ] {
        assert!(matches!(
            ctx.render_stream_routing(template, 0),
            Err(RoutingError::InvalidTemplate(_))
        ));
    }
}

#[test]
fn missing_or_empty_routing_identity_cannot_create_a_valid_prefixed_destination(
) -> Result<(), Box<dyn Error>> {
    let mut ctx = context("station");
    let mut wrong = Vec::new();
    for (var, wire) in [
        ("channel_name", "plant.{{channel_name}}.telemetry"),
        ("device_type", "key:{{device_type}}:fixed"),
    ] {
        if let Ok(destination) = ctx.render_stream_routing(wire, 128) {
            wrong.push((var, destination));
        }
    }
    ctx.device_type = Some(" ");
    if let Ok(destination) = ctx.render_stream_routing("x{{device_type}}", 128) {
        wrong.push(("empty", destination));
    }
    ctx.device_type = Some("meter");
    ctx.channel_name = Some("L1");
    assert_eq!(
        ctx.render_stream_routing("plant.{{channel_name}}.{{device_type}}", 128)?,
        "plant.L1.meter"
    );
    assert!(wrong.is_empty());
    Ok(())
}

#[test]
fn incompatible_lifecycle_fields_are_rejected_at_activation() {
    for kind in [
        UplinkEventKind::DeviceConnected,
        UplinkEventKind::DeviceDisconnected,
    ] {
        assert!(matches!(
            CompiledRoutingTemplate::compile("a.{{channel_name}}.b", kind),
            Err(RoutingError::InvalidTemplate(_))
        ));
        assert!(CompiledRoutingTemplate::compile("a.{{device_type}}.b", kind).is_ok());
    }
}
