//! The 100k repair is a different historical image from the three-file native-wait correction.
use super::{
    DirtyBaseline, DirtyMethod, Shape, COLLECTION_REPAIR_SHA, OBSERVED, ORIGINAL, REVISION,
};
use crate::verify::{gateway::staging::catalog, Comparison};
use anyhow::{Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::Path;

/// R062. Check both coordinates and reject a changed but well-formed source or postimage.
#[test]
fn only_the_measured_two_file_collection_overlay_can_supply_100k() -> AnyhowResult<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .context("No workspace")?;
    let key = DirtyBaseline::CollectionRepair.name();
    let correct = "a6dd225214c9333a4f6b00fd4022047c3920c473fa6a1793ecfbad872b0ba7e7";
    let files = json!([
        [
            "ng-gateway-core/src/collector.rs",
            "8ef182b0a740c2320e90913a5b01e9eccf9922c75e71e35d536f6bb7a2f1dbb3",
            "cdd42b9bf8c2d09184f5bf13aa14194a56198aa002f1c954bdde6b2303072c21"
        ],
        [
            "ng-gateway-sdk/src/collection.rs",
            "b1a2073376449940c5aaea7314dc9ac961ebe8545820c898d0f2110f8f078158",
            "475180aa6676f21e7c7929f5fec8a6ef5e6368608f7aa9c8541b797499923d7e"
        ]
    ]);
    let products =
        json!({"image":"a".repeat(64),"host":"b".repeat(64),"thingsboard":"c".repeat(64)});
    let events = "d".repeat(64);
    let proof = json!({"cargo_events_sha256":events,"artifacts":products,"changed_files":files,
        "cancellation_patch_sha256":COLLECTION_REPAIR_SHA,"effective_source_sha256":correct});
    let data = json!({"baseline_commit":REVISION,"baseline_source_sha256":ORIGINAL,"baseline_overlay_sha256":OBSERVED,
        "baseline_variants":{(key):proof},"products":{(key):products},"cargo_events_sha256":{(key):events}});
    let baseline =
        json!({"source_sha256":correct,"products":products,"cargo_events_sha256":events});
    for changed in [1, 100] {
        let row = json!({"scope":"fixed_dirty","points":100000,"changed":changed,"baseline_variant":key,
            "pairs":[{"results":{"baseline":baseline}}]});
        let shape = Shape::deserialize(&row)?;
        let selected = DirtyBaseline::for_shape(Comparison::Collection, shape)?
            .context("Missing corrected role")?;
        assert_eq!(selected, DirtyBaseline::CollectionRepair);
        selected.verify(root, &data, &row)?;
        for domain in [Comparison::Foundation, Comparison::Lifecycle] {
            assert!(DirtyBaseline::for_shape(domain, shape)?.is_none());
        }
        assert!(DirtyBaseline::for_shape(Comparison::Delivery, shape).is_err());
        let mut wrong = data.clone();
        let mut forged = row.clone();
        wrong["baseline_variants"][key]["effective_source_sha256"] = json!("e".repeat(64));
        forged["pairs"][0]["results"]["baseline"]["source_sha256"] = json!("e".repeat(64));
        assert!(
            selected.verify(root, &wrong, &forged).is_err(),
            "Both layers accepted a foreign source"
        );
        for field in [
            "changed_files",
            "cancellation_patch_sha256",
            "artifacts",
            "cargo_events_sha256",
        ] {
            let mut wrong = data.clone();
            wrong["baseline_variants"][key][field] = Value::Null;
            assert!(selected.verify(root, &wrong, &row).is_err(), "{field}");
        }
        let mut wrong = data.clone();
        wrong["baseline_variants"][key]["changed_files"][1][2] = json!("f".repeat(64));
        assert!(selected.verify(root, &wrong, &row).is_err());
        let mut wrong = row.clone();
        wrong["changed"] = json!(true);
        assert!(Shape::deserialize(&wrong).is_err());
    }
    Ok(())
}

/// R097. Both historical reuse requests must fail at the active measurement boundary.
#[test]
fn current_product_cannot_claim_an_archived_role_even_with_original_inputs() -> AnyhowResult<()> {
    super::active(&json!({}))?;
    for field in ["retained_100000", "retained_fixed"] {
        let input = json!({(field):"prior","product_revision":catalog::PRODUCT});
        assert!(super::active(&input).is_err_and(|e| e.to_string().contains("product changed")));
    }
    Ok(())
}

/// R062. Cross-check the independent roster, version and patch registration before selecting either role.
#[test]
fn the_two_approved_dirty_coordinates_cannot_expand_or_switch_jobs() -> AnyhowResult<()> {
    let root = crate::workspace_root()?;
    let registry = catalog::policy(&root)?;
    let method = DirtyMethod::load(&root, Comparison::Collection, &registry)?;
    let data = method.header()?;
    method.check(&data)?;
    let selected = data["baseline_method"]["selection"]
        .as_object()
        .context("No selection")?;
    assert_eq!(
        selected
            .iter()
            .filter(|(_, v)| **v == "baseline-repaired")
            .map(|(key, _)| key.as_str())
            .collect::<Vec<_>>(),
        ["fixed_dirty-100000-1", "fixed_dirty-100000-100"]
    );
    assert_eq!(selected["fixed_dirty-10000-100"], "baseline-native-wait");
    for shape in method.shapes() {
        let role = method.role(shape)?.context("Missing collection role")?;
        assert_eq!(selected[&shape.label()], role.name());
        assert_ne!(role.name(), "candidate");
    }
    for (path, value) in [
        (
            "/baseline_method/selection/fixed_dirty-1000-1",
            json!("baseline-repaired"),
        ),
        ("/baseline_method/patch_sha256", json!("0".repeat(64))),
        ("/baseline_method/coordinates/0/changed", json!(true)),
        ("/schema_version", json!(2)),
        (
            "/baseline_method/selection/fixed_dirty-10000-100",
            json!("baseline-repaired"),
        ),
    ] {
        let mut wrong = data.clone();
        *wrong
            .pointer_mut(path)
            .context("Missing original selection")? = value;
        assert!(
            method
                .check(&wrong)
                .is_err_and(|e| e.to_string().contains("substituted a baseline")),
            "{path}"
        );
    }
    let mut absent = data.clone();
    absent
        .as_object_mut()
        .context("Missing method")?
        .remove("baseline_method");
    assert!(method.check(&absent).is_err());
    for suite in [Comparison::Foundation, Comparison::Lifecycle] {
        let other = DirtyMethod::load(&root, suite, &registry)?;
        assert!(other.header()?.get("baseline_method").is_none());
        let mut substituted = data.clone();
        substituted["schema_version"] = json!(2);
        substituted["suite"] = json!(suite.name());
        assert!(other
            .check(&substituted)
            .is_err_and(|e| e.to_string().contains("substituted a baseline")));
        assert_eq!(
            other
                .shapes()
                .iter()
                .filter(|shape| other.role(shape).is_ok_and(|role| role.is_none()))
                .count(),
            3
        );
    }
    Ok(())
}
