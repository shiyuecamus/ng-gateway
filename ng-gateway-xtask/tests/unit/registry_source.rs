//! The registration API can only relocate the four approved public edges.
use super::{relocate, Edge, StagedDependency, CRATES_IO};
use anyhow::Result as AnyhowResult;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeSet;

#[test]
fn redirected_dependencies_are_rejected_before_anonymous_serving() -> AnyhowResult<()> {
    let mut public = json!({"name":"installed","package":"ng-gateway-error","req":"=0.5.0",
        "features":[],"kind":"normal","registry":CRATES_IO,"optional":false,"default_features":true,
        "target":null,"public":null,"artifact":null,"bindep_target":null,"lib":false});
    let mut third = public.clone();
    third["name"] = json!("arc-swap");
    third["package"] = Value::Null;
    third["req"] = json!("^1.9.2");
    let expected = BTreeSet::from([
        serde_json::from_value::<Edge>(public.clone())?,
        serde_json::from_value::<Edge>(third.clone())?,
    ]);
    let review = |value: &Value| -> AnyhowResult<Value> {
        let mut dependencies = Vec::<StagedDependency>::deserialize(&value["deps"])?;
        relocate(&mut dependencies, &expected)?;
        Ok(json!({"deps":dependencies}))
    };
    let good = review(&json!({"deps":[public,third]}))?;
    assert_eq!(good["deps"][0]["registry"], Value::Null);
    assert_eq!(good["deps"][1]["registry"], CRATES_IO);
    for (field, changed) in [
        ("registry", json!("https://example.invalid/not-the-index")),
        ("kind", json!("dev")),
        ("package", json!("ng-gateway-models")),
        ("target", json!("cfg(unix)")),
        ("artifact", json!(["bin"])),
        ("features", json!(["new"])),
    ] {
        let mut denied = json!({"deps":[public,third]});
        denied["deps"][1][field] = changed;
        assert!(review(&denied).is_err(), "{field}");
    }
    for key in ["public", "artifact", "target", "bindep_target", "package"] {
        let mut incomplete = json!({"deps":[public,third]});
        incomplete["deps"][1]
            .as_object_mut()
            .expect("dependency")
            .remove(key);
        assert!(review(&incomplete).is_err(), "Missing {key}");
    }
    public["registry"] = Value::Null;
    assert!(review(&json!({"deps":[public,third]})).is_err());
    assert!(review(&json!({"deps":[third,third]})).is_err());
    Ok(())
}
