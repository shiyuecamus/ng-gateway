use super::{
    control::MappingControl, input, CompiledMappedJson, Expression, MappedJsonSpec, MappedRule,
    MappingError, MappingLimits, OutPathConflictPolicy,
};
use ng_gateway_sdk::delivery_view::{BorrowedDeviceLifecycle, DeliveryView};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    error::Error as StdError,
    time::{Duration, Instant},
};

#[test]
fn mapping_preserves_numbers_and_private_looking_objects_across_native_queries(
) -> Result<(), Box<dyn StdError>> {
    let input = json!({
        "ids": [i64::MIN, i64::MAX, u64::MAX],
        "numbers": [1, 2.5, 4],
        "nested": {"$serde_json::private::Number": "ordinary user object"},
        "values": [null, true, "18446744073709551615", {"value": 55.5}]
    });
    let spec = MappedJsonSpec {
        limits: MappingLimits::default(),
        rules: vec![
            MappedRule {
                out_path: "exact".into(),
                expr: ".".into(),
            },
            MappedRule {
                out_path: "selected".into(),
                expr: ".ids[2]".into(),
            },
            MappedRule {
                out_path: "sum".into(),
                expr: ".numbers | add".into(),
            },
        ],
    };
    let compiled = CompiledMappedJson::compile(&spec, &MappingControl::default())?;
    let result = compiled.apply(&input, &MappingControl::default())?;
    assert_eq!(result["exact"], input);
    assert_eq!(result["selected"], json!(u64::MAX));
    assert_eq!(result["sum"], json!(7.5));
    assert_eq!(
        compiled.apply_lossy(&input, &MappingControl::default())?,
        result
    );
    Ok(())
}

#[test]
fn mapping_evaluation_errors_keep_strict_and_explicit_lossy_policies_distinct(
) -> Result<(), Box<dyn StdError>> {
    let compiled = CompiledMappedJson::compile(
        &MappedJsonSpec {
            limits: MappingLimits::default(),
            rules: vec![MappedRule {
                out_path: "result".into(),
                expr: "empty".into(),
            }],
        },
        &MappingControl::default(),
    )?;
    assert!(matches!(
        compiled.apply(&json!({"value":7}), &MappingControl::default()),
        Err(MappingError::Eval { .. })
    ));
    assert_eq!(
        compiled.apply_lossy(&json!({"value":7}), &MappingControl::default())?,
        json!({"result":Value::Null})
    );
    Ok(())
}

#[test]
fn mapping_json_literals_keep_numeric_and_ordinary_object_meaning() -> Result<(), Box<dyn StdError>>
{
    let compiled = CompiledMappedJson::compile(
        &MappedJsonSpec {
            limits: MappingLimits::default(),
            rules: vec![
                MappedRule {
                    out_path: "literal".into(),
                    expr: "55.5".into(),
                },
                MappedRule {
                    out_path: "filtered".into(),
                    expr: "([.numbers[] | select(. > 1.5)] | add)".into(),
                },
                MappedRule {
                    out_path: "object".into(),
                    expr: "{\"$serde_json::private::Number\":\"ordinary literal object\"}".into(),
                },
            ],
        },
        &MappingControl::default(),
    )?;
    let result = compiled.apply(&json!({"numbers":[1,2.5,4]}), &MappingControl::default())?;
    assert_eq!(result["literal"], json!(55.5));
    assert_eq!(result["filtered"], json!(6.5));
    assert_eq!(
        result["object"],
        json!({"$serde_json::private::Number":"ordinary literal object"})
    );
    Ok(())
}

/// Resource admission must precede construction of a large intermediate string.
#[test]
fn mapped_resource_limits_refuse_join_expansion_before_owned_output(
) -> Result<(), Box<dyn StdError>> {
    let expression = format!(r#".tags | join("{}")"#, "x".repeat(256));
    assert!(expression.len() < 4096);
    let mut spec: MappedJsonSpec = serde_json::from_value(json!({
        "rules": [{"outPath":"expanded", "expr":expression}],
        "limits": {"maxRules":8,"maxExpressionBytes":4096,"maxDepth":32,
            "maxValueNodes":2048,"maxValueBytes":1024}
    }))?;
    assert!(matches!(
        CompiledMappedJson::compile(&spec, &MappingControl::default()),
        Err(MappingError::Limit("jq join separator bytes"))
    ));
    spec.rules[0].expr = r#".tags | join("-")"#.into();
    let control = MappingControl::default();
    let plan = CompiledMappedJson::compile(&spec, &control)?;
    assert_eq!(
        plan.apply(&json!({"tags":["a","b"]}), &control)?,
        json!({"expanded":"a-b"})
    );
    Ok(())
}

/// Resource denials cannot be swallowed by the explicitly lossy mapping mode.
#[test]
fn one_rule_set_output_budget_survives_rule_boundaries_and_lossy_mode(
) -> Result<(), Box<dyn StdError>> {
    let mut spec: MappedJsonSpec = serde_json::from_value(
        json!({"rules":[{"outPath":"first","expr":".value"}],"limits":{"maxValueBytes":12}}),
    )?;
    assert_eq!(
        CompiledMappedJson::compile(&spec, &MappingControl::default())?
            .apply(&json!({"value":7}), &MappingControl::default())?,
        json!({"first":7})
    );
    spec.rules.push(MappedRule {
        out_path: "second".into(),
        expr: ".value".into(),
    });
    let compiled = CompiledMappedJson::compile(&spec, &MappingControl::default())?;
    assert!(matches!(
        compiled.apply(&json!({"value":7}), &MappingControl::default()),
        Err(MappingError::Limit("mapped output bytes"))
    ));
    assert!(matches!(
        compiled.apply_lossy(&json!({"value":7}), &MappingControl::default()),
        Err(MappingError::Limit("mapped output bytes"))
    ));
    Ok(())
}
/// Public JSON variants and arbitrary-precision numbers stay distinct in the bounded decoder.
#[test]
fn bounded_input_preserves_private_looking_objects_and_exact_numbers(
) -> Result<(), Box<dyn StdError>> {
    let value = json!({"marker":{"$serde_json::private::Number":"ordinary"},"wide":u64::MAX});
    let bytes = serde_json::to_vec(&value)?;
    assert_eq!(
        input::decode(
            &bytes,
            &MappingLimits::default(),
            &MappingControl::default()
        )?,
        value
    );
    let mut limits = MappingLimits {
        max_depth: 2,
        ..MappingLimits::default()
    };
    assert!(matches!(
        input::decode(br#"{"a":{"b":[1]}}"#, &limits, &MappingControl::default()),
        Err(MappingError::Limit("mapping input depth"))
    ));
    limits = MappingLimits {
        max_value_nodes: 2,
        ..MappingLimits::default()
    };
    assert!(matches!(
        input::decode(b"[1,2]", &limits, &MappingControl::default()),
        Err(MappingError::Limit("mapping input nodes"))
    ));
    assert!(matches!(
        input::decode(
            b"[1,",
            &MappingLimits::default(),
            &MappingControl::default()
        ),
        Err(MappingError::InputJson(_))
    ));
    Ok(())
}
/// Configuration rejects invalid counts/source/depth before rule compilation and cloning.
#[test]
fn explicit_limits_reject_invalid_config_and_apply_defaults() -> Result<(), Box<dyn StdError>> {
    let old: MappedJsonSpec =
        serde_json::from_value(json!({"rules":[{"outPath":"v","expr":".value"}]}))?;
    assert_eq!(
        CompiledMappedJson::compile(&old, &MappingControl::default())?
            .apply(&json!({"value":7}), &MappingControl::default())?,
        json!({"v":7})
    );
    for (limits, reason) in [
        (json!({"maxRules":0}), "invalid mapping limits"),
        (json!({"evalTimeoutMs":0}), "invalid mapping limits"),
        (json!({"maxValueBytes":0}), "invalid mapping limits"),
        (json!({"maxValueNodes":0}), "invalid mapping limits"),
        (json!({"maxDepth":129}), "invalid mapping limits"),
        (json!({"maxExpressionBytes":1}), "mapping source bytes"),
    ] {
        let spec: MappedJsonSpec = serde_json::from_value(
            json!({"rules":[{"outPath":"v","expr":".value"}],"limits":limits}),
        )?;
        assert!(
            matches!(
                CompiledMappedJson::compile(&spec, &MappingControl::default()),
                Err(MappingError::Limit(actual)) if actual == reason
            ),
            "{limits}"
        );
    }
    Ok(())
}

fn mapping(expr: &str) -> Result<CompiledMappedJson, MappingError> {
    CompiledMappedJson::compile(
        &MappedJsonSpec {
            rules: vec![MappedRule {
                out_path: "out.value".into(),
                expr: expr.into(),
            }],
            limits: MappingLimits::default(),
        },
        &MappingControl::default(),
    )
}

#[test]
fn paths_bypass_jaq_and_preserve_missing_or_null_values() -> Result<(), Box<dyn StdError>> {
    let control = MappingControl::default();
    let path = mapping(".a.b.c")?;
    assert!(matches!(path.rules[0].compiled, Expression::DirectPath(_)));
    for input in [json!({}), json!({"a":{"b":{"c":null}}})] {
        assert_eq!(path.apply(&input, &control)?, json!({"out":{"value":null}}));
    }
    assert_eq!(
        path.apply(&json!({"a":{"b":{"c":9}}}), &control)?,
        json!({"out":{"value":9}})
    );
    assert_eq!(
        mapping(".a[1]")?.apply(&json!({"a":[4,7]}), &control)?,
        json!({"out":{"value":7}})
    );
    Ok(())
}

#[test]
fn single_value_contract_does_not_truncate_streams() -> Result<(), Box<dyn StdError>> {
    let control = MappingControl::default();
    let input = json!({"ids":[7,8,9]});
    for expr in [".ids[]", "7,8"] {
        let plan = mapping(expr)?;
        for result in [
            plan.apply(&input, &control),
            plan.apply_lossy(&input, &control),
        ] {
            assert!(matches!(
                result,
                Err(MappingError::Limit("multiple jq outputs"))
            ));
        }
    }
    let explicit = mapping("[.ids[]]")?;
    assert_eq!(
        explicit.apply(&input, &control)?,
        json!({"out":{"value":[7,8,9]}})
    );
    let failing = mapping(r#"7, ("bad" | tonumber)"#)?;
    assert!(matches!(
        failing.apply(&input, &control),
        Err(MappingError::Eval { .. })
    ));
    assert_eq!(
        failing.apply_lossy(&input, &control)?,
        json!({"out":{"value":null}})
    );
    Ok(())
}

#[test]
fn jq_identity_preserves_number_variants_and_literal_marker_keys() -> Result<(), Box<dyn StdError>>
{
    let plan = mapping(".")?;
    let input = json!({
        "ids":[i64::MIN, i64::MAX, u64::MAX],
        "marker":{"$serde_json::private::Number":"ordinary user object"},
        "numericText":{"$serde_json::private::Number":"17"},
        "floats":[0.1_f64,-0.0_f64,f64::MAX,f64::MIN_POSITIVE,f64::from_bits(1)]
    });
    let control = MappingControl::default();
    let output = plan.apply(&input, &control)?;
    let result = &output["out"]["value"];
    assert_eq!(result, &input);
    for i in 0..5 {
        assert_eq!(
            result["floats"][i]
                .as_f64()
                .ok_or("missing float")?
                .to_bits(),
            input["floats"][i]
                .as_f64()
                .ok_or("missing input float")?
                .to_bits()
        );
    }
    Ok(())
}

#[test]
fn event_budget_does_not_restart_and_expiry_is_never_lossy() -> Result<(), Box<dyn StdError>> {
    let plan = mapping(".x + 1")?;
    let control = MappingControl::default();
    let started = Instant::now()
        .checked_sub(Duration::from_millis(51))
        .ok_or("monotonic clock too young")?;
    assert!(matches!(
        plan.event_control(&control, started),
        Err(MappingError::DeadlineElapsed)
    ));
    let expired = MappingControl::for_delivery(
        started,
        ng_gateway_sdk::cancellation::Cancellation::from(tokio_util::sync::CancellationToken::new()),
    );
    assert!(matches!(
        plan.apply_lossy(&json!({"x":1}), &expired),
        Err(MappingError::DeadlineElapsed)
    ));
    Ok(())
}

#[test]
fn mapping_limits_reject_obsolete_keys_and_count_json_escaping() -> Result<(), Box<dyn StdError>> {
    for field in ["maxWorkUnits", "maxOutputItems"] {
        assert!(serde_json::from_value::<MappingLimits>(json!({(field):1})).is_err());
    }
    let spec: MappedJsonSpec = serde_json::from_value(json!({
        "limits":{"maxValueBytes":12}, "rules":[{"outPath":"x","expr":".x"}]
    }))?;
    let plan = CompiledMappedJson::compile(&spec, &MappingControl::default())?;
    assert!(matches!(
        plan.apply_lossy(&json!({"x":"\n\n\n"}), &MappingControl::default()),
        Err(MappingError::Limit("mapped JSON bytes"))
    ));
    Ok(())
}

#[test]
fn equivalent_field_paths_have_identical_depth_and_node_limits() -> Result<(), Box<dyn StdError>> {
    let control = MappingControl::default();
    for expr in [".a.b", "(.a.b)", ".a.b # note"] {
        let config = BTreeMap::from([("v".to_owned(), expr.to_owned())]);
        let limits = MappingLimits {
            max_depth: 2,
            max_value_nodes: 3,
            ..MappingLimits::default()
        };
        limits.validate_config(&config)?;
        let plan = CompiledMappedJson::compile_config(&config, &limits, &control)?;
        assert_eq!(
            plan.apply(&json!({}), &control)?,
            json!({"v":null}),
            "{expr}"
        );

        for (depth, nodes, expected) in [(1, 3, "jq path depth"), (2, 2, "jq AST nodes")] {
            let constrained = MappingLimits {
                max_depth: depth,
                max_value_nodes: nodes,
                ..MappingLimits::default()
            };
            for result in [
                constrained.validate_config(&config),
                CompiledMappedJson::compile_config(&config, &constrained, &control).map(drop),
            ] {
                assert!(
                    matches!(result, Err(MappingError::Limit(actual)) if actual == expected),
                    "{expr} expected {expected}, got {result:?}"
                );
            }
        }
    }
    Ok(())
}

#[test]
fn signed_zero_survives_raw_json_and_identity_filters() -> Result<(), Box<dyn StdError>> {
    let control = MappingControl::default();
    for token in ["0", "-0", "-0.0", "-0e42"] {
        let raw = format!(r#"{{"v":{token}}}"#);
        let input = input::decode(raw.as_bytes(), &MappingLimits::default(), &control)?;
        let expected = if token.starts_with('-') {
            (-0.0_f64).to_bits()
        } else {
            0
        };
        for expr in [".v", "(.v)", ".v | .", ".v # note", "."] {
            let result = mapping(expr)?.apply(&input, &control)?;
            let value = &result["out"]["value"];
            let number = if expr == "." { &value["v"] } else { value };
            assert_eq!(
                number.as_f64().ok_or("missing zero")?.to_bits(),
                expected,
                "{expr} {token}"
            );
        }
    }
    Ok(())
}

#[test]
fn rounded_json_outputs_retain_the_exact_integer_boundary() -> Result<(), Box<dyn StdError>> {
    let control = MappingControl::default();
    for operation in ["round", "floor", "ceil"] {
        let plan = mapping(&format!(".v | {operation}"))?;
        for (token, integer) in [
            ("9223372036854775808.0", "9223372036854775808"),
            ("9223372036854775808", "9223372036854775808"),
            ("-9223372036854775808.0", "-9223372036854775808"),
            ("9223372036854775807", "9223372036854775807"),
            ("9007199254740992.0", "9007199254740992"),
        ] {
            let raw = format!(r#"{{"v":{token}}}"#);
            let value = input::decode(raw.as_bytes(), &MappingLimits::default(), &control)?;
            let result = plan.apply(&value, &control)?;
            assert_eq!(
                result["out"]["value"]
                    .as_number()
                    .ok_or("expected an integer")?
                    .as_str(),
                integer,
                "{operation}({token})"
            );
        }
    }
    Ok(())
}

#[test]
fn direct_and_vm_field_access_agree_on_absence_and_type_errors() -> Result<(), Box<dyn StdError>> {
    let control = MappingControl::default();
    for expr in [".a.b", "(.a.b)"] {
        let plan = mapping(expr)?;
        for input in [json!({"a":null}), json!({"a":{}})] {
            assert_eq!(plan.apply(&input, &control)?, json!({"out":{"value":null}}));
        }
        for invalid in [json!(7), json!("text"), json!(true), json!([])] {
            let input = json!({"a":invalid});
            assert!(matches!(
                plan.apply(&input, &control),
                Err(MappingError::Eval { .. })
            ));
            assert_eq!(
                plan.apply_lossy(&input, &control)?,
                json!({"out":{"value":null}})
            );
        }
    }
    Ok(())
}

#[test]
fn empty_uplink_still_accounts_for_the_encoded_object() -> Result<(), Box<dyn StdError>> {
    let view = DeliveryView::DeviceConnected(BorrowedDeviceLifecycle {
        device_id: 1,
        device_name: "device",
        device_type: "type",
    });
    let control = MappingControl::default();
    let spec = MappedJsonSpec {
        limits: MappingLimits {
            max_value_bytes: 1,
            ..MappingLimits::default()
        },
        rules: Vec::new(),
    };
    let plan = CompiledMappedJson::compile(&spec, &control)?;
    assert!(matches!(
        plan.apply_delivery_view("kafka", 1, "app", view, &control),
        Err(MappingError::Limit("mapped JSON bytes"))
    ));
    Ok(())
}

#[test]
fn strict_output_paths_distinguish_creation_from_a_type_conflict() -> Result<(), Box<dyn StdError>>
{
    let control = MappingControl::default();
    let mut spec = MappedJsonSpec {
        rules: vec![MappedRule {
            out_path: "a.b".into(),
            expr: ".x".into(),
        }],
        ..MappedJsonSpec::default()
    };
    let input = json!({"x":7});
    let strict = |spec: &MappedJsonSpec| {
        CompiledMappedJson::compile_with_policy(spec, OutPathConflictPolicy::Error, &control)
    };
    assert_eq!(
        strict(&spec)?.apply(&input, &control)?,
        json!({"a":{"b":7}})
    );
    for (first, expr, second, overwritten) in [
        ("a", "1", "a.b", json!({"a":{"b":7}})),
        ("a", "{}", "a.b", json!({"a":{"b":7}})),
        ("a.b", "1", "a", json!({"a":7})),
        ("a.b", "1", "a.b", json!({"a":{"b":7}})),
    ] {
        spec.rules = vec![
            MappedRule {
                out_path: first.into(),
                expr: expr.into(),
            },
            MappedRule {
                out_path: second.into(),
                expr: ".x".into(),
            },
        ];
        let plan = strict(&spec)?;
        for result in [
            plan.apply(&input, &control),
            plan.apply_lossy(&input, &control),
        ] {
            assert!(
                matches!(result, Err(MappingError::OutPath { ref path, .. }) if path == second),
                "{first} then {second}: {result:?}"
            );
        }
        let default = CompiledMappedJson::compile(&spec, &control)?;
        assert_eq!(default.apply(&input, &control)?, overwritten);
    }
    spec.rules = ["a.b", "a.c"]
        .map(|path| MappedRule {
            out_path: path.into(),
            expr: ".x".into(),
        })
        .into();
    assert_eq!(
        strict(&spec)?.apply(&input, &control)?,
        json!({"a":{"b":7,"c":7}})
    );
    Ok(())
}
