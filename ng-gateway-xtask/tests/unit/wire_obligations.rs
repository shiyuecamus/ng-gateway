//! Exact wire case membership and source diagnostics are independent requirements.
use super::{compiler, obligations, rules, Consumer};
use crate::{
    verify::cases::{COMMISSIONING_CASES, RETIRED_CONTRACTS},
    workspace_root,
};
use anyhow::{Context, Result as AnyhowResult};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, fs};

/// R015. A registered, passing case for one obligation cannot replace a different obligation.
#[test]
fn rule_membership_rejects_all_six_substitutions() -> AnyhowResult<()> {
    let inventory = rules()?;
    // Undo just the independently reviewed endpoint migration, then require the
    // historical resources at 3776c3fe by name. All six negative cases still run.
    let mut original = inventory.roots.keys().copied().collect::<BTreeSet<_>>();
    for id in COMMISSIONING_CASES {
        let role = id
            .strip_suffix("-directional-roots")
            .context("Non-directional replacement")?;
        assert_eq!(inventory.roots[role].id, id);
        assert!(original.remove(role));
    }
    for (id, _) in RETIRED_CONTRACTS {
        assert!(original.insert(
            id.strip_suffix("-directional-roots")
                .context("Non-directional retired role")?
        ));
    }
    assert_eq!(original.len(), 56);
    let names = original
        .into_iter()
        .map(|role| format!("{role}\n"))
        .collect::<String>();
    assert_eq!(
        hex::encode(Sha256::digest(names)),
        "34b9e52b06f6a49349929a52886fbcf33f2fecdcb5784f5968d620c6676cbfa2"
    );
    let groups = serde_json::to_value(inventory.obligations)?;
    obligations(&groups)?;
    for index in 0..6 {
        let mut changed = groups.clone();
        match index {
            0 => changed["CT008"][0] = json!("app-delete-rollback-cause"),
            1 => {
                let first = changed["CT006"][0].clone();
                changed["CT006"]
                    .as_array_mut()
                    .context("No CT006")?
                    .push(first);
            }
            2 => {
                changed["CT007"].as_array_mut().context("No CT007")?.pop();
            }
            3 => {
                changed
                    .as_object_mut()
                    .context("No rule inventory")?
                    .remove("CT001");
            }
            4 => changed["CT003"]
                .as_array_mut()
                .context("No CT003")?
                .push(json!("user-page-actual-gateway")),
            _ => changed["CT005"] = json!("app-delete-rollback-cause"),
        }
        let error = obligations(&changed).expect_err("Malformed rule assignment");
        assert!(error.to_string().contains("contract obligation"));
    }
    Ok(())
}

#[test]
fn unrelated_rustc_rejection_or_metadata_cannot_cover_a_thirty_third_field() -> AnyhowResult<()> {
    let source = workspace_root()?
        .join("ng-gateway-southward/opcua/tests/macro_contract_compile/thirty_three_optional.rs");
    let src = fs::read_to_string(&source)?;
    let start = src.find("field_32").context("Missing case")?;
    let dir = tempfile::tempdir()?;
    let stderr = dir.path().join("reject.stderr");
    let review = || compiler(&source, &stderr, 1, Consumer::Opcua);
    let line = src[..start].lines().count();
    let row = src.lines().nth(line - 1).context("Missing source line")?;
    let error = json!({"level":"error","message":"OPC UA Binary structures support at most 32 optional fields",
        "code":null,"spans":[{"is_primary":true,"file_name":source,"byte_start":start,"byte_end":start+8,"line_start":line,"text":[{"text":row}]}]});
    for (pointer, value) in [
        ("/message", json!("dependency not found")),
        ("/spans/0/file_name", json!("other.rs")),
        ("/spans/0/line_start", json!(line + 1)),
        ("/spans/0/text/0/text", json!("different declaration")),
        ("/spans/0/byte_start", json!(0)),
        ("/spans/0/is_primary", json!(false)),
    ] {
        let mut bad = error.clone();
        *bad.pointer_mut(pointer).context("Missing case field")? = value;
        fs::write(&stderr, format!("{bad}\n"))?;
        assert!(review().is_err(), "{pointer}");
    }
    fs::write(&stderr, format!("{error}\n"))?;
    review()?;
    let mut multiple = error.clone();
    multiple["spans"]
        .as_array_mut()
        .context("Expected primary span")?
        .push(error["spans"][0].clone());
    fs::write(&stderr, format!("{multiple}\n"))?;
    assert!(review().is_err(), "Two primary spans");
    let mut missing = error.clone();
    missing
        .as_object_mut()
        .context("Invalid diagnostic")?
        .remove("code");
    fs::write(&stderr, format!("{missing}\n"))?;
    assert!(review().is_err(), "No diagnostic code entry");
    fs::write(&stderr, format!("{error}\n{error}\n"))?;
    assert!(review().is_err(), "Repeated compiler diagnostic");
    fs::write(&stderr, format!("{error}\n"))?;
    fs::write(stderr.with_extension("rmeta"), b"stale metadata")?;
    assert!(review().is_err());
    dir.close()?;
    Ok(())
}
