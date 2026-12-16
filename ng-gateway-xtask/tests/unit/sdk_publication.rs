//! The publication boundary must fail before obtaining any network capability.
use super::{advance, preflight, Access, Destination, Object, State, Transfer, PACKAGES};
use crate::{
    sdk::contract::Contract,
    verify::execution::{CommandSpec, RunContext},
    workspace_root,
};
use anyhow::{ensure, Result as AnyhowResult};
use serde_json::json;
use std::{
    env,
    fs::{self, File},
    process, thread,
    time::Duration,
};
use tempfile::TempDir;

/// R043: stale SDK or ABI, and a different checkout even when metadata matches.
#[test]
fn stale_staging_is_rejected_before_remote_queries() -> AnyhowResult<()> {
    let root = workspace_root()?.canonicalize()?;
    let dir = tempfile::tempdir()?;
    let path = dir.path().canonicalize()?.join("staged.json");
    let sdk = Contract::read(&root)?;
    let version = sdk.version.as_str();
    let abi = u64::from(sdk.major);
    for (release, major) in [(version, abi - 1), ("0.2.0", abi)] {
        fs::write(
            &path,
            serde_json::to_vec(&json!({"sdk":release,"abi":major,"scope":"local_staging"}))?,
        )?;
        assert!(preflight(&root, &path)
            .is_err_and(|error| error.to_string().contains("staging receipt")));
    }
    fs::write(
        &path,
        serde_json::to_vec(&json!({"sdk":version,"abi":abi,"scope":"local_staging",
        "commit":"a".repeat(40),"ui_commit":"b".repeat(40)}))?,
    )?;
    assert!(preflight(&root, &path).is_err_and(|error| error.to_string().contains("same main")));
    Ok(())
}

/// All test writes are confined to a new temporary directory. No executable, URL, token or
/// registry configuration is accepted by this implementation.
struct Isolated {
    dir: TempDir,
    transfers: Vec<Object>,
    prepared: Vec<Object>,
    pending: Option<Object>,
    after: Transfer,
    delay: usize,
    absent_forever: bool,
    replace_during_prepare: bool,
    reads_after_submit: usize,
    complete: bool,
}

impl Isolated {
    fn new() -> AnyhowResult<Self> {
        Ok(Self {
            dir: tempfile::tempdir()?,
            transfers: Vec::new(),
            prepared: Vec::new(),
            pending: None,
            after: Transfer::Submitted,
            delay: 0,
            absent_forever: false,
            replace_during_prepare: false,
            reads_after_submit: 0,
            complete: false,
        })
    }

    fn publish(&self, key: Object) -> AnyhowResult<()> {
        let file = self.dir.path().join(key.name());
        File::create_new(&file)?;
        fs::write(file, key.name())?;
        Ok(())
    }
}

impl Destination for Isolated {
    fn inspect(&mut self, key: Object) -> AnyhowResult<State> {
        if let Some(pending) = self.pending {
            ensure!(
                pending == key,
                "A new upload was attempted before confirming the previous object"
            );
            self.reads_after_submit += 1;
            if self.absent_forever {
                return Ok(State::Missing);
            }
            if self.delay != 0 {
                self.delay -= 1;
                return Ok(State::Pending);
            }
            self.pending = None;
        }
        let path = self.dir.path().join(key.name());
        if !path.try_exists()? {
            return Ok(State::Missing);
        }
        ensure!(
            fs::read(path)? == key.name().as_bytes(),
            "Existing release has another checksum"
        );
        Ok(State::Present)
    }
    fn prepare(&mut self, key: Object) -> AnyhowResult<()> {
        self.prepared.push(key);
        if self.replace_during_prepare {
            self.publish(key)?;
        }
        Ok(())
    }
    fn submit(&mut self, key: Object) -> AnyhowResult<Transfer> {
        ensure!(self.pending.replace(key).is_none(), "Unconfirmed transfer");
        self.transfers.push(key);
        if !self.absent_forever {
            self.publish(key)?;
        }
        Ok(self.after)
    }
    fn pause(&mut self) -> AnyhowResult<()> {
        Ok(())
    }
    fn final_read(&mut self) -> AnyhowResult<()> {
        for key in PACKAGES
            .map(Object::Package)
            .into_iter()
            .chain([Object::Image])
        {
            ensure!(self.inspect(key)? == State::Present, "Not fully published");
        }
        self.complete = true;
        Ok(())
    }
}

/// R039: resume after the first package, then prove a complete retry and verify-only are read-only.
#[test]
fn resume_starts_at_first_missing_package_and_collisions_never_write() -> AnyhowResult<()> {
    let mut site = Isolated::new()?;
    let [first, second, third, last] = PACKAGES.map(Object::Package);
    site.publish(first)?;
    advance(&mut site, Access::Publish)?;
    assert!(site.complete);
    assert_eq!(site.transfers, [second, third, last, Object::Image]);
    site.transfers.clear();
    site.prepared.clear();
    for access in [Access::Publish, Access::Read] {
        site.complete = false;
        advance(&mut site, access)?;
        assert!(site.complete && site.transfers.is_empty() && site.prepared.is_empty());
    }
    fs::remove_file(site.dir.path().join(last.name()))?;
    assert!(advance(&mut site, Access::Read)
        .is_err_and(|error| error.to_string().contains("Public verification requires")));
    for key in [Object::Image, first] {
        fs::write(site.dir.path().join(key.name()), b"other")?;
        assert!(advance(&mut site, Access::Publish)
            .is_err_and(|error| error.to_string().contains("another checksum")));
        assert!(site.transfers.is_empty() && site.prepared.is_empty());
    }
    Ok(())
}

#[test]
fn visibility_delay_and_lost_responses_never_repeat_a_write() -> AnyhowResult<()> {
    for completion in [Transfer::Submitted, Transfer::Uncertain] {
        let mut site = Isolated::new()?;
        site.after = completion;
        site.delay = 3;
        advance(&mut site, Access::Publish)?;
        let mut expected = PACKAGES.map(Object::Package).to_vec();
        expected.push(Object::Image);
        assert_eq!(site.transfers, expected);
        assert_eq!(site.reads_after_submit, 8);
        assert!(site.complete);
    }
    let mut lost = Isolated::new()?;
    lost.after = Transfer::Uncertain;
    lost.absent_forever = true;
    assert!(advance(&mut lost, Access::Publish).is_err());
    assert_eq!(lost.transfers, [Object::Package(PACKAGES[0])]);
    assert!(lost.reads_after_submit > 1 && !lost.complete);
    let mut other = Isolated::new()?;
    other.replace_during_prepare = true;
    advance(&mut other, Access::Publish)?;
    assert!(other.transfers.is_empty() && other.complete);
    Ok(())
}

/// Use this same test executable as an isolated process that never loads credentials.
#[test]
fn uncertain_tool_exits_require_readback_and_do_not_authorize_retries() -> AnyhowResult<()> {
    const ROLE: &str = "NG_SDK_TEST_TRANSFER_TERMINAL";
    if let Ok(mode) = env::var(ROLE) {
        eprintln!("disposable diagnostic");
        match mode.as_str() {
            "timeout" => thread::sleep(Duration::from_secs(4)),
            "cargo" => process::exit(101),
            "client" => process::exit(1),
            _ => anyhow::bail!("Unregistered test role"),
        }
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let context = RunContext::install()?;
    for mode in ["cargo", "client", "timeout"] {
        let timeout = if mode == "timeout" {
            Duration::from_millis(250)
        } else {
            Duration::from_secs(4)
        };
        let mut isolated = CommandSpec::new(&env::current_exe()?, &root, timeout)?;
        isolated.command().args(["--exact","sdk::publication::tests::uncertain_tool_exits_require_readback_and_do_not_authorize_retries",
            "--test-threads=1","--nocapture"]).env(ROLE,mode);
        isolated.private_output()?;
        let mut status = isolated.run(&context, &root.join(mode), &[])?;
        assert!(status.log.is_none() && status.stderr.is_none());
        let item = if mode == "client" {
            Object::Image
        } else {
            Object::Package(PACKAGES[0])
        };
        assert_eq!(super::transfer_outcome(item, &status)?, Transfer::Uncertain);
        if mode == "cargo" {
            assert_eq!(status.facts.exit_code, Some(101));
            assert!(super::transfer_outcome(Object::Image, &status).is_err());
        }
        let mut site = Isolated::new()?;
        site.after = super::transfer_outcome(item, &status)?;
        site.delay = 1;
        advance(&mut site, Access::Publish)?;
        assert_eq!(site.transfers.len(), PACKAGES.len() + 1);
        assert!(site.complete);
        if mode != "timeout" {
            status.facts.kill_sent = true;
            assert!(
                super::transfer_outcome(item, &status).is_err(),
                "An unrecorded KILL must invalidate the declared command state"
            );
        }
    }
    assert_eq!(root.read_dir()?.count(), 0);
    Ok(())
}
