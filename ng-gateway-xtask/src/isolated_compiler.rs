//! Cargo workspace wrappers for two private verification builds. Only
//! the final registered crate can use a staged source. Every other crate
//! sees the compiler arguments supplied by Cargo without any edits.
use crate::verify::evidence::regular_digest;
use anyhow::{ensure, Context, Result as AnyhowResult};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::{
    env,
    ffi::{OsStr, OsString},
    fs::{self, File, Permissions},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};
use tempfile::{Builder, TempDir};

pub(crate) const RECEIPT: &str = "compiler-input.json";

#[derive(Clone, Copy)]
pub(crate) struct Compiler {
    pub(crate) program: &'static str,
    pub(crate) stage: &'static str,
    pub(crate) source: &'static str,
    pub(crate) entry: &'static str,
    package: &'static str,
    name: &'static str,
    target: &'static [&'static str],
    options: &'static [&'static str],
    profile: &'static str,
}

pub(crate) const MMS: Compiler = Compiler {
    program: "ng-mms-receipt-compiler",
    stage: "mms-receipt-build",
    source: "ng-gateway-southward/iec61850/src",
    entry: "lib.rs",
    package: "ng-driver-iec61850",
    name: "ng_driver_iec61850",
    target: &["cdylib", "rlib"],
    options: &["ng_measurement"],
    profile: "measurement",
};

pub(crate) const ABORT: Compiler = Compiler {
    program: "ng-lifecycle-fault-compiler",
    stage: "lifecycle-fault-input",
    source: "ng-gateway-bin/src",
    entry: "main.rs",
    package: "ng-gateway-bin",
    name: "ng_gateway_bin",
    target: &["bin"],
    options: &[],
    profile: "fault-injection",
};

impl Compiler {
    pub(crate) fn requested() -> Option<Self> {
        let arg = env::args_os().next()?;
        let name = Path::new(&arg).file_name()?;
        [MMS, ABORT]
            .into_iter()
            .find(|build| name == OsStr::new(build.program))
    }

    /// A fixed compiler path prevents build identity drift. Exclusive
    /// creation never merges an earlier invocation's sources or receipt.
    pub(crate) fn prepare(
        &self,
        root: &Path,
        verifier: &Path,
        expected: &str,
        command: &mut Command,
    ) -> AnyhowResult<TempDir> {
        let target = root.join("target");
        ensure!(
            target.canonicalize()? == target,
            "Redirected compiler stage"
        );
        let private = Builder::new()
            .prefix(self.stage)
            .rand_bytes(0)
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(&target)?;
        let executable = private.path().join(self.program);
        fs::copy(verifier, &executable)?;
        ensure!(
            regular_digest(&executable, u64::MAX)? == expected,
            "Changed qualification compiler"
        );
        fs::create_dir(private.path().join("src"))?;
        command.env("RUSTC_WORKSPACE_WRAPPER", executable);
        Ok(private)
    }

    /// Verify real arguments on both sides of the one source replacement.
    pub(crate) fn validate(&self, root: &Path, args: &[String]) -> AnyhowResult<usize> {
        let values = |name: &str| {
            args.windows(2)
                .filter(|pair| pair[0] == name)
                .map(|pair| pair[1].as_str())
                .collect::<Vec<_>>()
        };
        let mut libraries = values("--crate-type");
        libraries.sort_unstable();
        let original = root.join(self.source).join(self.entry);
        let roots = args
            .iter()
            .enumerate()
            .filter(|(_, arg)| arg.ends_with(".rs"))
            .collect::<Vec<_>>();
        let [(index, input)] = roots.as_slice() else {
            anyhow::bail!("Ambiguous measured Rust source")
        };
        let staged = root
            .join("target")
            .join(self.stage)
            .join("src")
            .join(self.entry);
        let output = root.join("target").join(self.profile).join("deps");
        let flags = values("-C");
        let mut emissions = args.iter().filter_map(|arg| arg.strip_prefix("--emit="));
        ensure!(
            root.is_absolute()
                && (root.join(input) == original || root.join(input) == staged)
                && values("--crate-name") == [self.name]
                && libraries == self.target
                && values("--out-dir") == [output.to_str().context("Invalid target path")?]
                && emissions
                    .next()
                    .is_some_and(|emit| emit.split(',').any(|key| key == "link"))
                && emissions.next().is_none()
                && flags
                    .iter()
                    .filter(|value| value.starts_with("opt-level="))
                    .copied()
                    .eq(["opt-level=s"])
                && values("--cfg") == self.options
                && !args.last().is_some_and(|arg| matches!(
                    arg.as_str(),
                    "--cfg" | "-C" | "--crate-name" | "--crate-type" | "--out-dir"
                ))
                && (self.profile != "fault-injection"
                    || flags
                        .iter()
                        .filter(|value| value.starts_with("panic="))
                        .copied()
                        .eq(["panic=abort"]))
                && !args.iter().any(|arg| arg.starts_with('@')
                    || arg.starts_with("--test")
                    || arg.starts_with("--cfg=")
                    || arg.starts_with("--out-dir=")
                    || arg.starts_with("-Copt-level")
                    || arg.starts_with("-Cpanic")
                    || arg.starts_with("--codegen")
                    || arg.starts_with("--emit") && !arg.starts_with("--emit=")
                    || arg == "--"
                    || arg.starts_with("--crate-type=")
                    || arg.starts_with("--crate-name=")
                    || arg == "-o"
                    || arg.starts_with("--output")),
            "Not a registered verification compilation"
        );
        Ok(*index)
    }

    pub(crate) fn run(self) -> AnyhowResult<()> {
        let mut input = env::args_os().skip(1);
        let compiler = input.next().context("Cargo omitted rustc")?;
        ensure!(
            Path::new(&compiler).file_stem() == Some(OsStr::new("rustc")),
            "Expected rustc"
        );
        let mut command = Command::new(compiler);
        if env::var_os("CARGO_PKG_NAME").as_deref() == Some(OsStr::new(self.package)) {
            let mut args = input
                .map(OsString::into_string)
                .collect::<Result<Vec<_>, _>>()
                .map_err(|_| anyhow::anyhow!("Non-Unicode verification invocation"))?;
            let root = env::current_dir()?.canonicalize()?;
            let directory = root.join("target").join(self.stage);
            let staged = directory.join("src").join(self.entry);
            let executable = directory.join(self.program);
            let package =
                PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").context("Missing Cargo manifest")?);
            let index = self.validate(&root, &args)?;
            ensure!(
                package.join("src") == root.join(self.source)
                    && root.join(&args[index]) == root.join(self.source).join(self.entry)
                    && env::current_exe()? == executable
                    && env::var_os("RUSTC_WORKSPACE_WRAPPER").as_deref()
                        == Some(executable.as_os_str())
                    && staged.canonicalize()? == staged,
                "Unbound verification compiler or source"
            );
            args[index] = staged
                .into_os_string()
                .into_string()
                .map_err(|_| anyhow::anyhow!("Invalid source path"))?;
            self.validate(&root, &args)?;
            serde_json::to_writer(File::create_new(directory.join(RECEIPT))?, &args)?;
            command.args(args);
        } else {
            command.args(input);
        }
        #[cfg(unix)]
        return Err(command.exec()).context("Execute the scoped compiler");
        #[cfg(not(unix))]
        {
            ensure!(command.status()?.success(), "Compiler failed");
            Ok(())
        }
    }
}
