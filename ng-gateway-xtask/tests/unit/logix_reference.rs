//! The upstream directory format, NuGet inputs and target selection are independently checked.
use super::{archive_info, check_projects, cohort, expected_members, sdk_pin, Target, PROJECTS};
use anyhow::Result as AnyhowResult;
use serde_json::{json, Value};
use std::collections::BTreeMap;

#[test]
fn original_sorted_directory_encoding_preserves_separators_and_case() -> AnyhowResult<()> {
    let files = BTreeMap::from([
        ("a.pdb".into(), "12".into()),
        ("A.dll".into(), "001122".into()),
        ("TemplatePeer.dll".into(), "aabbcc".into()),
    ]);
    assert_eq!(
        cohort(&files)?,
        "77a61a3601c201d39d42d28886a45f38d9993577d66f60d01cf7ca07631e4d5a"
    );
    Ok(())
}

#[test]
fn a_platform_name_cannot_substitute_an_sdk_with_the_same_version() -> AnyhowResult<()> {
    for target in [
        Target::MacArm,
        Target::MacIntel,
        Target::LinuxArm,
        Target::LinuxIntel,
    ] {
        let (rid, hash) = sdk_pin(target);
        let url=format!("https://builds.dotnet.microsoft.com/dotnet/Sdk/8.0.426/dotnet-sdk-8.0.426-{rid}.tar.gz");
        let file = json!({"rid":rid,"hash":hash,"url":url});
        let releases =
            |files: Value| json!({"releases":[{"sdks":[{"version":"8.0.426","files":files}]}]});
        let data = releases(json!([file]));
        assert_eq!(archive_info(&data, target)?.0, url);
        assert!(archive_info(&releases(json!([file, file])), target).is_err());
        for (key, value) in [
            ("url", "https://other.invalid/other.tar.gz"),
            ("hash", "bad"),
            ("rid", "other"),
        ] {
            let mut changed = file.clone();
            changed[key] = json!(value);
            assert!(
                archive_info(&releases(json!([changed])), target).is_err(),
                "{key}"
            );
        }
    }
    Ok(())
}

#[test]
fn the_indirect_connections_project_and_its_loaded_dll_cannot_disappear() -> AnyhowResult<()> {
    let target = ".NETCoreApp,Version=v8.0";
    let mut record = json!({"libraries":{},"targets":{(target):{}}});
    for project in PROJECTS.into_iter().chain(["TemplatePeer"]) {
        let id = format!("{project}/1.0.0");
        record["libraries"][&id] = json!({"type":"project"});
        record["targets"][target][&id] = json!({"runtime":{(format!("{project}.dll")):{}}});
    }
    check_projects(&record, true)?;
    let indirect = "EthernetIPSharp.Connections/1.0.0";
    let mut wrong = record.clone();
    wrong["libraries"][indirect]["type"] = json!("package");
    assert!(check_projects(&wrong, true).is_err());
    wrong = record.clone();
    wrong["targets"][target][indirect]["runtime"] = json!({"EthernetIPSharp.Cip.dll":{}});
    assert!(check_projects(&wrong, true).is_err());
    let mut files = expected_members();
    assert!(files.remove("EthernetIPSharp.Connections.xml"));
    assert!(files.remove("UPSTREAM-LICENSE"));
    Ok(())
}
