//! R041 uses isolated Git trees with known blob identities and no deployment content.
use super::{changes, git, CONFIG};
use anyhow::{ensure, Result as AnyhowResult};
use std::fs;

#[test]
fn only_the_reviewed_configuration_edit_can_change_the_frozen_tree() -> AnyhowResult<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let query = |args: &[&str]| -> AnyhowResult<String> { Ok(git(&root, args)?.trim().to_owned()) };
    query(&["init", "--quiet", "--object-format=sha1"])?;
    let empty = query(&["write-tree"])?;
    let tree = |blob: &str, mode: &str| -> AnyhowResult<String> {
        query(&[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("{mode},{blob},{CONFIG}"),
        ])?;
        query(&["update-index", "--skip-worktree", CONFIG])?;
        query(&["write-tree", "--missing-ok"])
    };
    let before = "8e7729f3f15c77ec6aebe288a1b14678d5ae294b";
    let after = "5b82f9c40abd46a9d31d9e5d1a01c5910f5af9b3";
    let original = tree(before, "100644")?;
    let edit = tree(after, "100644")?;
    changes(&root, &original, &original)?;
    changes(&root, &original, &edit)?;
    let unknown_before = tree(&"1".repeat(40), "100644")?;
    let unknown_after = tree(&"2".repeat(40), "100644")?;
    let executable = tree(after, "100755")?;
    for (a, b) in [
        (&edit, &original),
        (&unknown_before, &edit),
        (&original, &unknown_after),
        (&original, &executable),
        (&original, &empty),
        (&empty, &edit),
    ] {
        let reason = changes(&root, a, b).expect_err("Changed historical file was accepted");
        ensure!(
            reason.to_string().contains(CONFIG),
            "Unrelated configuration rejection: {reason:#}"
        );
    }
    tree(after, "100644")?;
    let settings = root.join(CONFIG);
    fs::create_dir_all(root.join("deploy/env"))?;
    fs::write(&settings, b"disposable fixture\n")?;
    changes(&root, &original, &edit)?;
    let file = root.join("product.rs");
    fs::write(&file, b"pub fn changed() {}\n")?;
    let rejected = |revision: &str| -> AnyhowResult<()> {
        let reason = changes(&root, &original, revision).expect_err("Accepted another source");
        ensure!(
            reason.to_string().contains("product.rs"),
            "Wrong source rejection: {reason:#}"
        );
        Ok(())
    };
    rejected(&edit)?;
    query(&["add", "--", "product.rs"])?;
    let staged = query(&["write-tree", "--missing-ok"])?;
    fs::remove_file(&file)?;
    for current in [edit, staged] {
        rejected(&current)?;
    }
    assert_eq!(fs::read(settings)?, b"disposable fixture\n");
    temp.close()?;
    Ok(())
}
