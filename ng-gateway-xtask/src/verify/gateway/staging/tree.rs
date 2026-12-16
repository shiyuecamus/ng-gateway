//! Read pinned Git blobs without consulting replacement objects, filters, or a developer checkout.
use super::{super::reference::REVISION, catalog};
use crate::verify::{
    abi::digest,
    execution::{CommandSpec, RunContext},
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::{Component, Path},
    time::Duration,
};

const UI: &str = "e8791646573211ea979dce0b1c69499b19da1568";
const BATCH_BYTES: usize = 24 * 1024 * 1024;
const BATCH_FILES: usize = 1024;

pub(in crate::verify::gateway) struct Git<'a> {
    pub(super) root: &'a Path,
    run: &'a RunContext,
}

pub(in crate::verify::gateway) fn safe(name: &str) -> bool {
    !name.is_empty()
        && !name.contains('\\')
        && !name.chars().any(char::is_control)
        && name
            .split('/')
            .all(|s| !matches!(s, "" | "." | "..") && !s.eq_ignore_ascii_case(".git"))
        && Path::new(name)
            .components()
            .all(|c| matches!(c, Component::Normal(_)))
}

pub(in crate::verify::gateway) fn baseline_file(name: &str) -> bool {
    name.ends_with(".rs")
        || name.ends_with("Cargo.toml")
        || name.ends_with("Cargo.lock")
        || matches!(
            name,
            "ng-gateway-sdk/abi/ng_gateway_plugin_v1.h"
                | "ng-gateway-sdk/boot-contract"
                | ".cargo/config"
                | ".cargo/config.toml"
                | "rust-toolchain.toml"
        )
}

fn full_id(value: &str) -> bool {
    value.len() == 40
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[derive(Debug)]
pub(in crate::verify::gateway) struct Blob {
    pub(in crate::verify::gateway) name: String,
    pub(super) oid: String,
    size: usize,
    pub(super) executable: bool,
}

impl<'a> Git<'a> {
    pub(in crate::verify::gateway) fn new(
        root: &'a Path,
        run: &'a RunContext,
    ) -> AnyhowResult<Self> {
        ensure!(
            root.canonicalize()? == root && root.is_dir(),
            "Expected canonical repository"
        );
        let git = Self { root, run };
        ensure!(
            git.text(&["rev-parse", "--show-toplevel"])?.trim()
                == root.to_str().context("Invalid workspace")?,
            "Wrong repository for frozen observations"
        );
        Ok(git)
    }

    pub(super) fn run(&self, cwd: &Path, args: &[&str], input: &[u8]) -> AnyhowResult<Vec<u8>> {
        let scratch = tempfile::tempdir()?;
        let mut spec = CommandSpec::tool("git", cwd, Duration::from_secs(90))?;
        spec.command()
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env(
                "GIT_CEILING_DIRECTORIES",
                cwd.parent().context("Invalid isolated directory")?,
            )
            .args(["--no-replace-objects", "--no-optional-locks"])
            .args(args);
        let result = spec.run(self.run, &scratch.path().join("source"), input)?;
        result.require_success()?;
        let log = result.log.context("Missing Git output")?;
        ensure!(
            log.bytes <= 32 * 1024 * 1024 && digest(&log.path)? == log.sha256,
            "Unexpected Git output"
        );
        let bytes = fs::read(log.path)?;
        scratch.close()?;
        self.run.check_active()?;
        Ok(bytes)
    }

    pub(super) fn text(&self, args: &[&str]) -> AnyhowResult<String> {
        Ok(String::from_utf8(self.run(self.root, args, &[])?)?)
    }

    pub(super) fn ancestor(&self, revision: &str) -> AnyhowResult<()> {
        ensure!(
            full_id(revision)
                && self
                    .text(&["rev-parse", "--verify", &format!("{revision}^{{commit}}")])?
                    .trim()
                    == revision,
            "Missing exact approved commit"
        );
        self.run(
            self.root,
            &["merge-base", "--is-ancestor", revision, "HEAD"],
            &[],
        )?;
        Ok(())
    }

    pub(super) fn blob(&self, revision: &str, name: &str) -> AnyhowResult<Vec<u8>> {
        ensure!(
            full_id(revision) && safe(name),
            "Invalid frozen source path"
        );
        self.run(
            self.root,
            &["cat-file", "blob", &format!("{revision}:{name}")],
            &[],
        )
    }

    pub(in crate::verify::gateway) fn inventory(
        &self,
        revision: &str,
    ) -> AnyhowResult<BTreeMap<String, Blob>> {
        self.ancestor(revision)?;
        let listing = self.text(&["ls-tree", "-rlz", revision])?;
        ensure!(listing.ends_with('\0'), "Truncated Git tree");
        let mut names = BTreeSet::new();
        let mut tree = BTreeMap::new();
        let mut link = None;
        for raw in listing.split_terminator('\0') {
            let (fields, name) = raw.split_once('\t').context("Invalid tree record")?;
            let fields = fields.split_ascii_whitespace().collect::<Vec<_>>();
            let &[mode, kind, id, size] = fields.as_slice() else {
                anyhow::bail!("Malformed Git entry")
            };
            ensure!(
                safe(name) && names.insert(name.to_lowercase()) && full_id(id),
                "Ambiguous frozen input"
            );
            if name == "ng-gateway-ui" {
                ensure!(
                    (mode, kind, size) == ("160000", "commit", "-") && link.replace(id).is_none(),
                    "Invalid historical UI reference"
                );
                continue;
            }
            ensure!(
                matches!(mode, "100644" | "100755") && kind == "blob",
                "Non-regular frozen file {name}"
            );
            let size = size.parse()?;
            ensure!(size <= BATCH_BYTES, "Excessive frozen source {name}");
            tree.insert(
                name.into(),
                Blob {
                    name: name.into(),
                    oid: id.into(),
                    size,
                    executable: mode == "100755",
                },
            );
        }
        ensure!(
            link.is_some() && (revision != REVISION || link == Some(UI)),
            "Wrong frozen UI gitlink"
        );
        Ok(tree)
    }

    /// Independent batches stay below the ordinary log ceiling, including one header per object.
    pub(in crate::verify::gateway) fn blobs(
        &self,
        selected: &[&Blob],
        mut read: impl FnMut(&Blob, &[u8]) -> AnyhowResult<()>,
    ) -> AnyhowResult<()> {
        ensure!(!selected.is_empty(), "Empty frozen selection");
        let mut pending = selected;
        while !pending.is_empty() {
            let mut bytes = 0;
            let mut request = String::new();
            let mut n = 0;
            for file in pending.iter().take(BATCH_FILES) {
                if bytes + file.size > BATCH_BYTES {
                    break;
                }
                bytes += file.size;
                writeln!(request, "{}", file.oid)?;
                n += 1;
            }
            ensure!(n > 0, "Excessive source record");
            let output = self.run(self.root, &["cat-file", "--batch"], request.as_bytes())?;
            let mut source = output.as_slice();
            for object in &pending[..n] {
                let header = format!("{} blob {}\n", object.oid, object.size);
                let body = source
                    .strip_prefix(header.as_bytes())
                    .context("Wrong object identity, type or size")?;
                let (data, tail) = body
                    .split_at_checked(object.size)
                    .context("Truncated Git object")?;
                source = tail
                    .strip_prefix(b"\n")
                    .context("Incomplete Git object boundary")?;
                read(object, data)?;
            }
            ensure!(source.is_empty(), "Extra Git objects");
            pending = &pending[n..];
        }
        Ok(())
    }

    pub(super) fn export(&self, base: &Path) -> AnyhowResult<BTreeMap<String, String>> {
        let tree = self.inventory(REVISION)?;
        let selected = tree
            .values()
            .filter(|record| !record.name.ends_with(".py") && record.name != "deploy/env/.env")
            .collect::<Vec<_>>();
        let mut sizes = 0usize;
        for record in &selected {
            sizes = sizes
                .checked_add(record.size)
                .context("Source size overflow")?;
        }
        ensure!(
            selected.len() < 8192 && sizes <= 192 * 1024 * 1024,
            "Excessive historical tree"
        );
        fs::create_dir(base)?;
        let mut original = BTreeMap::new();
        self.blobs(&selected, |record, contents| {
            let path = base.join(&record.name);
            fs::create_dir_all(path.parent().context("No source folder")?)?;
            let mut output = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(if record.executable { 0o700 } else { 0o600 })
                .open(&path)?;
            output.write_all(contents)?;
            if baseline_file(&record.name) {
                original.insert(record.name.clone(), catalog::hash(contents));
            }
            Ok(())
        })?;
        Ok(original)
    }
}

/// Preserve the remaining non-Rust build resources while materializing a separate set of editable preimages.
pub(in crate::verify::gateway) fn inputs(dir: &Path) -> AnyhowResult<BTreeMap<String, String>> {
    let mut inputs = BTreeMap::new();
    visit(dir, |path, name| {
        if baseline_file(name) {
            inputs.insert(name.to_owned(), digest(path)?);
        }
        Ok(())
    })?;
    Ok(inputs)
}

pub(super) fn visit(
    dir: &Path,
    mut read: impl FnMut(&Path, &str) -> AnyhowResult<()>,
) -> AnyhowResult<()> {
    ensure!(
        dir.is_dir() && dir.canonicalize()? == dir,
        "Invalid staging directory"
    );
    let mut stack = vec![dir.to_owned()];
    while let Some(current) = stack.pop() {
        for entry in fs::read_dir(current)? {
            let entry = entry?;
            let path = entry.path();
            let relative = path
                .strip_prefix(dir)?
                .to_str()
                .context("Invalid historical name")?;
            let kind = entry.file_type()?;
            ensure!(
                safe(relative)
                    && !relative.ends_with(".py")
                    && relative != "deploy/env/.env"
                    && (kind.is_dir() || kind.is_file()),
                "Unexpected staged input {relative}"
            );
            if kind.is_dir() {
                stack.push(path);
            } else {
                read(&path, relative)?;
            }
        }
    }
    Ok(())
}
