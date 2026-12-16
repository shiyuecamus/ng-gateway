//! A change in the UI include or an indirect lock is independent of top-level requirements.
use super::{Audience, Reference, Selection, Stack, Target, UI_REQUIREMENTS};
use crate::workspace_root;
use anyhow::{Context, Result as AnyhowResult};
use std::{fs, path::Path};

#[test]
fn selected_interpreters_cover_only_the_roles_of_the_owner() -> AnyhowResult<()> {
    let root = workspace_root()?.canonicalize()?;
    for target in [Target::MacArm, Target::LinuxArm, Target::LinuxIntel] {
        for (audience, stacks) in [
            (
                Audience::Browser,
                vec![
                    Stack::Manual,
                    Stack::Melsec,
                    Stack::Opcua,
                    Stack::Mms,
                    Stack::Broker,
                ],
            ),
            (Audience::Delivery, vec![Stack::Opcua, Stack::Broker]),
            (
                Audience::Collection,
                vec![Stack::Manual, Stack::Melsec, Stack::Opcua],
            ),
        ] {
            let selection = Selection::load(&root, audience, target)?;
            assert!(selection.inputs.packages.keys().copied().eq(stacks));
            if let Some(manual) = selection.inputs.packages.get(&Stack::Manual) {
                assert!(manual.is_empty());
            }
        }
    }
    Ok(())
}

#[test]
fn ui_only_pin_edit_or_a_changed_dependency_cannot_reuse_the_parent_hash() -> AnyhowResult<()> {
    let root = workspace_root()?.canonicalize()?;
    let temp = tempfile::tempdir()?;
    let dir = temp.path().canonicalize()?;
    let read = |dir: &Path| Selection::load(dir, Audience::Browser, Target::LinuxIntel);
    let original = read(&root)?;
    for path in original.inputs.files.keys() {
        let dest = dir.join(path);
        fs::create_dir_all(dest.parent().context("Missing peer input directory")?)?;
        fs::copy(root.join(path), dest)?;
    }
    assert!(original.inputs == read(&dir)?.inputs);
    let broker = dir.join(Reference::Kafka.script());
    let program = fs::read(&broker)?;
    fs::write(&broker, b"print('substitute')\n")?;
    assert!(read(&dir)
        .err()
        .context("Substitute accepted")?
        .to_string()
        .contains("independent peer source"));
    fs::write(&broker, program)?;
    let ui = dir.join(UI_REQUIREMENTS);
    let text = fs::read_to_string(&ui)?;
    let altered = text
        .lines()
        .map(|line| {
            if line.starts_with("kafka-python==") {
                "kafka-python==0.0.0"
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&ui, altered)?;
    assert!(read(&dir)
        .err()
        .context("Accepted nested UI edit")?
        .to_string()
        .contains("nested reference"));
    fs::write(&ui, text)?;
    let melsec = dir.join("ng-gateway-xtask/verification/system/locks/melsec.json");
    let original = fs::read_to_string(&melsec)?;
    let replaced = original.replacen("memory.pyx", "__main__.py", 1);
    assert_ne!(original, replaced);
    fs::write(&melsec, replaced)?;
    assert!(read(&dir)
        .err()
        .context("Accepted different MC source")?
        .to_string()
        .contains("Changed independent melsec lock"));
    fs::write(melsec, original)?;
    let lock = dir.join("ng-gateway-xtask/verification/system/locks/opcua.json");
    let data = fs::read_to_string(&lock)?;
    fs::write(&lock, data.replacen("\"sha256\": \"", "\"sha256\": \"1", 1))?;
    assert!(read(&dir)
        .err()
        .context("Accepted changed transitive wheel")?
        .to_string()
        .contains("Changed independent opcua lock"));
    Ok(())
}
