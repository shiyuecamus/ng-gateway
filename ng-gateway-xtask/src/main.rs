use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    process::{Child, Command, ExitCode, Stdio},
};

#[path = "../../ng-gateway-sdk/build_environment.rs"]
mod build_environment;
mod build_inputs;
mod protocol_boundary;
mod sdk_public_paths;

const BUILD_MANIFEST: &str = "ng-plugin-build-manifest.json";

#[derive(Debug, Serialize, Deserialize)]
struct ArtifactReceipt {
    filename: String,
    sha256: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct BuildManifest {
    build_id: String,
    artifacts: Vec<ArtifactReceipt>,
}

/// Do not leave Cargo running after a receipt parsing or filesystem failure.
struct BuildProcess(Child);

impl Drop for BuildProcess {
    fn drop(&mut self) {
        match self.0.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) => {}
            Err(error) => eprintln!("Failed to inspect build process during cleanup: {error}"),
        }
        if let Err(error) = self.0.kill() {
            eprintln!("Failed to stop build process during cleanup: {error}");
        }
        if let Err(error) = self.0.wait() {
            eprintln!("Failed to reap build process during cleanup: {error}");
        }
    }
}

#[derive(Parser)]
#[command(name = "ng-gateway-xtask")]
#[command(about = "Task runner for ng-gateway project", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Verify that protocol kernels are plain libraries with approved infrastructure dependencies.
    CheckProtocolBoundaries,
    /// Reject SDK public aliases and dependency re-exports from factory macros.
    CheckSdkPublicPaths,
    /// Build drivers and plugins, then deploy them
    Build {
        /// Build profile (debug/release)
        #[arg(short, long, default_value = "debug")]
        profile: String,

        /// Skip building Web UI assets.
        ///
        /// Best practice for this repository:
        /// - `cargo xtask build` should be enough to run the gateway from source.
        /// - Therefore UI build is ON by default, and you can opt-out with `--without-ui`.
        ///
        /// Use cases for `--without-ui`:
        /// - Minimal backend-only development
        /// - Environments without Node/pnpm
        #[arg(long, default_value_t = false)]
        without_ui: bool,

        /// UI app name under `ng-gateway-ui/apps/`, e.g. `web-antd`.
        #[arg(long, default_value = "web-antd")]
        ui_app: String,

        /// Frontend monorepo root directory (contains pnpm-workspace.yaml).
        #[arg(long, default_value = "ng-gateway-ui")]
        ui_root: PathBuf,

        /// Existing dist directory to pack, e.g. `ng-gateway-ui/apps/web-antd/dist`.
        ///
        /// If not set, xtask will run pnpm build to generate it.
        #[arg(long)]
        ui_dist_dir: Option<PathBuf>,

        /// Output zip path for embedding.
        #[arg(long, default_value = "ng-gateway-web/ui-dist.zip")]
        ui_out_zip: PathBuf,

        /// Run `pnpm install --frozen-lockfile` before UI build (when `--ui-dist-dir` is not set).
        #[arg(long, default_value_t = true)]
        ui_install: bool,

        /// Only build the gateway binary (skip drivers/plugins discovery and deployment).
        ///
        /// This is intended for packaging scenarios (e.g. Homebrew).
        #[arg(long, default_value_t = false)]
        bin_only: bool,

        /// Skip deploying built drivers/plugins into `drivers/builtin` and `plugins/builtin`.
        #[arg(long, default_value_t = false)]
        no_deploy: bool,

        /// Additional cargo build arguments
        #[arg(last = true)]
        cargo_args: Vec<String>,
    },

    /// Deploy built drivers and plugins
    Deploy {
        /// Build profile to deploy from (debug/release)
        #[arg(short, long, default_value = "debug")]
        profile: String,

        /// Cargo target triple used for the prior build (e.g. aarch64-unknown-linux-gnu).
        ///
        /// Required when deploying cross-compiled artifacts from a different host OS,
        /// so the correct shared-library extension (`.so` / `.dylib` / `.dll`) is used.
        #[arg(long)]
        target: Option<String>,
    },

    /// Clean build artifacts and deployed libraries
    Clean {
        /// Also remove deployed drivers and plugins
        #[arg(long)]
        all: bool,
    },
}

/// Arguments for the `xtask build` command.
///
/// Clippy note:
/// This groups build-related parameters to avoid a wide function signature and keep
/// the call site readable.
struct BuildCommandArgs<'a> {
    /// Build profile name (e.g. `debug`, `release`).
    profile: &'a str,
    /// Whether to build and package the Web UI (`dist` + `ui-dist.zip`).
    build_ui: bool,
    /// UI app name under `ng-gateway-ui/apps/`, e.g. `web-antd`.
    ui_app: &'a str,
    /// Frontend monorepo root directory (contains pnpm-workspace.yaml).
    ui_root: &'a Path,
    /// Existing dist directory to pack. If not set, xtask will build it with pnpm.
    ui_dist_dir: Option<&'a PathBuf>,
    /// Output zip path for embedding.
    ui_out_zip: &'a Path,
    /// Whether to run `pnpm install --frozen-lockfile` before building UI.
    ui_install: bool,
    /// Only build the gateway binary.
    bin_only: bool,
    /// Skip deploying built drivers/plugins into builtin directories.
    no_deploy: bool,
    /// Extra cargo args forwarded to `cargo build`.
    cargo_args: &'a [String],
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    let result = match cli.command {
        Commands::CheckProtocolBoundaries => {
            workspace_root().and_then(|root| protocol_boundary::check(&root))
        }
        Commands::CheckSdkPublicPaths => {
            workspace_root().and_then(|root| sdk_public_paths::check(&root))
        }
        Commands::Build {
            profile,
            without_ui,
            ui_app,
            ui_root,
            ui_dist_dir,
            ui_out_zip,
            ui_install,
            bin_only,
            no_deploy,
            cargo_args,
        } => build_command(BuildCommandArgs {
            profile: &profile,
            build_ui: !without_ui,
            ui_app: &ui_app,
            ui_root: &ui_root,
            ui_dist_dir: ui_dist_dir.as_ref(),
            ui_out_zip: &ui_out_zip,
            ui_install,
            bin_only,
            no_deploy,
            cargo_args: &cargo_args,
        }),
        Commands::Deploy { profile, target } => deploy_command(&profile, target.as_deref()),
        Commands::Clean { all } => clean_command(all),
    };

    match result {
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("❌ Error: {:#}", e);
            ExitCode::FAILURE
        }
    }
}

/// Return the cargo-like command to use for building workspace crates.
///
/// # Why this exists
/// For multi-arch packaging, CI often uses `cross` as a drop-in replacement for `cargo`.
/// This helper allows overriding the build command without changing xtask logic.
fn cargo_build_program() -> String {
    if let Ok(v) = env::var("XTASK_CARGO") {
        if !v.trim().is_empty() {
            return v;
        }
    }
    match env::var("CARGO") {
        Ok(v) if !v.trim().is_empty() => v,
        _ => "cargo".to_string(),
    }
}

/// Extract the `--target <triple>` (or `--target=<triple>`) value from cargo args.
///
/// This is needed because when `--target` is specified, Cargo places artifacts under:
/// `target/<triple>/<profile>/...` instead of `target/<profile>/...`.
fn extract_target_triple(cargo_args: &[String]) -> Option<String> {
    let mut iter = cargo_args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--target" {
            if let Some(val) = iter.next() {
                return Some(val.to_string());
            }
        } else if let Some(rest) = arg.strip_prefix("--target=") {
            if !rest.is_empty() {
                return Some(rest.to_string());
            }
        }
    }
    None
}

/// Build UI (optional) and pack dist as a zip for embedding.
fn ui_build_and_pack(
    app: &str,
    ui_root: &Path,
    dist_dir: Option<&PathBuf>,
    out_zip: &Path,
    install: bool,
) -> Result<()> {
    let workspace_root = workspace_root()?;

    let ui_root = if ui_root.is_absolute() {
        ui_root.to_path_buf()
    } else {
        workspace_root.join(ui_root)
    };

    let (dist_dir, dist_dir_is_explicit) = match dist_dir {
        Some(p) => (
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                workspace_root.join(p)
            },
            true,
        ),
        None => (ui_root.join("apps").join(app).join("dist"), false),
    };

    // Policy:
    // - If the caller explicitly provides `dist_dir`, we treat it as a prebuilt artifact and do NOT run pnpm.
    // - Otherwise, we always build UI. Skipping UI should be done via `--without-ui` at a higher level.
    if dist_dir_is_explicit {
        if !(dist_dir.exists() && dist_dir.is_dir()) {
            anyhow::bail!("Explicit UI dist dir not found: {}", dist_dir.display());
        }
        println!("📦 Using explicit dist dir: {}", dist_dir.display());
    } else {
        println!("🔨 Building UI app: {app}");
        if install {
            println!("📥 pnpm install (frozen lockfile)...");
            let status = Command::new("pnpm")
                .current_dir(&ui_root)
                .arg("install")
                .arg("--frozen-lockfile")
                .status()
                .context("Failed to execute pnpm install")?;
            if !status.success() {
                anyhow::bail!("pnpm install failed");
            }
        }

        let filter = format!("@vben/{app}");
        println!("🏗️  pnpm build --filter={filter}");
        let status = Command::new("pnpm")
            .current_dir(&ui_root)
            .arg("run")
            .arg("build")
            .arg("--filter")
            .arg(filter)
            .status()
            .context("Failed to execute pnpm build")?;
        if !status.success() {
            anyhow::bail!("pnpm build failed");
        }

        if !(dist_dir.exists() && dist_dir.is_dir()) {
            anyhow::bail!(
                "UI build finished but dist directory not found: {}",
                dist_dir.display()
            );
        }
    }

    // Ensure output directory exists
    if let Some(parent) = out_zip.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create output dir: {}", parent.display()))?;
    }

    println!("🗜️  Packing dist -> {}", out_zip.display());
    pack_dir_to_zip(&dist_dir, out_zip)?;
    println!("✅ UI packed successfully");

    Ok(())
}

/// Stream a deterministic archive; unchanged output never mutates its watched parent.
fn pack_dir_to_zip(dir: &Path, out_zip: &Path) -> Result<()> {
    if !dir.exists() || !dir.is_dir() {
        anyhow::bail!("dist dir not found: {}", dir.display());
    }
    if fs::symlink_metadata(dir)?.file_type().is_symlink() {
        anyhow::bail!("UI source directory must not be a symlink");
    }
    let parent = out_zip
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if fs::canonicalize(parent)?.starts_with(fs::canonicalize(dir)?) {
        anyhow::bail!("UI archive output must be outside its input directory");
    }

    let mut entries = Vec::<PathBuf>::new();
    collect_files_recursively(dir, &mut entries)?;
    entries.sort();

    // Anonymous system-temp storage is outside watched package parents. Creating
    // a sibling candidate even for an unchanged pack would invalidate Cargo.
    let mut candidate = tempfile::tempfile()?;
    let mut zip = zip::ZipWriter::new(&mut candidate);
    let options = zip::write::SimpleFileOptions::default()
        // The unified zip `time` feature otherwise chooses wall-clock time.
        .last_modified_time(zip::DateTime::default())
        .compression_method(zip::CompressionMethod::Deflated)
        .unix_permissions(0o644);

    for path in entries {
        let rel = path
            .strip_prefix(dir)
            .with_context(|| format!("Failed to compute relative path: {}", path.display()))?;
        let name = rel
            .to_str()
            .context("UI archive path is not UTF-8")?
            .replace('\\', "/");
        let mut input = fs::File::open(&path)
            .with_context(|| format!("Failed to read file for zip: {}", path.display()))?;

        zip.start_file(name, options)?;
        io::copy(&mut input, &mut zip)?;
    }

    zip.finish()?;
    candidate.seek(SeekFrom::Start(0))?;
    if archive_matches(&mut candidate, out_zip)? {
        return Ok(());
    }
    let mut replacement = tempfile::NamedTempFile::new_in(parent)?;
    candidate.seek(SeekFrom::Start(0))?;
    io::copy(&mut candidate, replacement.as_file_mut())?;
    match fs::metadata(out_zip) {
        Ok(metadata) => replacement
            .as_file()
            .set_permissions(metadata.permissions())?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            #[cfg(unix)]
            replacement
                .as_file()
                .set_permissions(fs::Permissions::from_mode(0o644))?;
        }
        Err(error) => return Err(error.into()),
    }
    replacement.as_file().sync_all()?;
    replacement.persist(out_zip).with_context(|| {
        format!(
            "Failed to atomically replace UI archive: {}",
            out_zip.display()
        )
    })?;
    Ok(())
}

/// Compare complete bytes through fixed-size buffers; metadata alone never admits reuse.
fn archive_matches(candidate: &mut fs::File, output: &Path) -> Result<bool> {
    match fs::symlink_metadata(output) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            anyhow::bail!("UI archive output must not be a symlink")
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    }
    let mut existing = match fs::File::open(output) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    if candidate.metadata()?.len() != existing.metadata()?.len() {
        return Ok(false);
    }
    let mut left = [0_u8; 64 * 1024];
    let mut right = [0_u8; 64 * 1024];
    loop {
        let count = candidate.read(&mut left)?;
        if count == 0 {
            return Ok(true);
        }
        existing.read_exact(&mut right[..count])?;
        if left[..count] != right[..count] {
            return Ok(false);
        }
    }
}

fn collect_files_recursively(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let entries =
        fs::read_dir(dir).with_context(|| format!("Failed to read dir: {}", dir.display()))?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let ty = entry.file_type()?;
        if ty.is_symlink() {
            anyhow::bail!("UI archive input must not be a symlink: {}", path.display());
        }
        if ty.is_dir() {
            collect_files_recursively(&path, out)?;
        } else if ty.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

/// Build drivers and plugins, then deploy them
fn build_command(args: BuildCommandArgs<'_>) -> Result<()> {
    if !matches!(args.profile, "debug" | "release") {
        anyhow::bail!("Supported build profiles are debug and release");
    }
    if args.cargo_args.iter().any(|argument| {
        argument.starts_with("--message-format") || argument.starts_with("--profile")
    }) {
        anyhow::bail!("xtask owns --message-format and --profile; use the xtask profile option");
    }
    println!("🔍 Discovering drivers and plugins...");
    println!();

    let workspace_root = workspace_root()?;

    build_inputs::validate(&workspace_root, args.cargo_args)?;

    if args.build_ui {
        println!("🎨 Building UI assets...");
        ui_build_and_pack(
            args.ui_app,
            args.ui_root,
            args.ui_dist_dir,
            args.ui_out_zip,
            args.ui_install,
        )?;
        println!();
    }

    // Discover drivers and plugins
    let drivers = if args.bin_only {
        Vec::new()
    } else {
        discover_packages(&workspace_root.join("ng-gateway-southward"))?
    };
    let plugins = if args.bin_only {
        Vec::new()
    } else {
        discover_packages(&workspace_root.join("ng-gateway-northward"))?
    };

    if drivers.is_empty() && plugins.is_empty() && !args.bin_only {
        println!("⚠️  No drivers or plugins found to build");
        return Ok(());
    }

    // Print discovered packages
    if !drivers.is_empty() {
        println!("📦 Drivers:");
        for driver in &drivers {
            println!("   • {}", driver);
        }
        println!();
    }

    if !plugins.is_empty() {
        println!("🔌 Plugins:");
        for plugin in &plugins {
            println!("   • {}", plugin);
        }
        println!();
    }

    // Build drivers and plugins
    println!("🔨 Building (profile: {})...", args.profile);
    println!();

    let cargo_program = cargo_build_program();
    let mut cmd = Command::new(&cargo_program);
    cmd.current_dir(&workspace_root);
    cmd.arg("build");
    cmd.arg("--message-format=json-render-diagnostics");

    if args.profile == "release" {
        cmd.arg("--release");
    }

    // Add all discovered packages
    for package in drivers.iter().chain(plugins.iter()) {
        cmd.arg("-p").arg(package);
    }

    // Add main binary
    cmd.arg("-p").arg("ng-gateway-bin");

    // One Cargo invocation owns the host and every shipped plugin. SDK build.rs
    // derives the shared identity using this selection plus actual compiler inputs.
    let mut packages = drivers
        .iter()
        .chain(plugins.iter())
        .cloned()
        .collect::<Vec<_>>();
    packages.push("ng-gateway-bin".to_owned());
    packages.sort();
    let context = serde_json::json!({
        "schema": 1,
        "packages": packages,
        "profile": args.profile,
        "cargo_args": args.cargo_args,
    });
    cmd.env("NG_GATEWAY_BUILD_CONTEXT", serde_json::to_string(&context)?);

    // Add user-provided cargo arguments
    for arg in args.cargo_args {
        cmd.arg(arg);
    }

    // When cross-compiling with `cross`, some C build systems (notably autotools
    // configure scripts used by `rdkafka-sys`) may not automatically pick the
    // target compiler and will fall back to host `gcc`, causing link errors like:
    //   "skipping incompatible ... libcrypto.a" / "cannot find -lcrypto"
    //
    // We therefore set toolchain env vars only for the `cross` process (NOT for
    // building/running xtask itself), and rely on `Cross.toml` passthrough to
    // forward them into the container.
    if cargo_program == "cross" {
        if let Some(triple) = extract_target_triple(args.cargo_args) {
            if triple == "aarch64-unknown-linux-gnu" {
                cmd.env("CC", "aarch64-linux-gnu-gcc");
                cmd.env("CXX", "aarch64-linux-gnu-g++");
                cmd.env("AR", "aarch64-linux-gnu-ar");
                cmd.env("RANLIB", "aarch64-linux-gnu-ranlib");
                cmd.env("STRIP", "aarch64-linux-gnu-strip");
            }
        }
    }

    let (manifest, source_dir) = run_build(&mut cmd)?;
    fs::create_dir_all(&source_dir)?;
    fs::write(
        source_dir.join(BUILD_MANIFEST),
        serde_json::to_vec_pretty(&manifest)?,
    )?;

    println!();
    println!("✅ Build completed successfully");
    println!();

    // Deploy drivers and plugins
    // Deploy only makes sense when we built drivers/plugins.
    if !args.bin_only && !args.no_deploy {
        deploy_from(&workspace_root, &source_dir, &manifest)?;
    }

    Ok(())
}

/// Record only artifacts reported by the successful shared Cargo invocation.
fn run_build(command: &mut Command) -> Result<(BuildManifest, PathBuf)> {
    let mut process = BuildProcess(
        command
            .stdout(Stdio::piped())
            .spawn()
            .context("Failed to execute cargo build")?,
    );
    let child = &mut process.0;
    let stdout = child.stdout.take().context("Cargo stdout was not piped")?;
    let mut build_ids = BTreeSet::new();
    let mut artifacts = BTreeMap::new();
    let mut source_dir = None;
    for line in BufReader::new(stdout).lines() {
        let line = line?;
        let Ok(message) = serde_json::from_str::<serde_json::Value>(&line) else {
            println!("{line}");
            continue;
        };
        match message["reason"].as_str() {
            Some("build-script-executed") => {
                if let Some(environment) = message["env"].as_array() {
                    for entry in environment {
                        if entry[0].as_str() == Some("NG_SDK_BUILD_ID") {
                            let id = entry[1]
                                .as_str()
                                .context("Invalid SDK build identity output")?;
                            build_ids.insert(id.to_owned());
                        }
                    }
                }
            }
            Some("compiler-artifact") => {
                if let Some(executable) = message["executable"].as_str() {
                    if message["target"]["name"].as_str() == Some("ng-gateway-bin") {
                        let executable = Path::new(executable);
                        record_artifact(executable, &mut artifacts)?;
                        source_dir = executable.parent().map(Path::to_path_buf);
                    }
                }
                if let Some(filenames) = message["filenames"].as_array() {
                    for filename in filenames.iter().filter_map(serde_json::Value::as_str) {
                        let path = Path::new(filename);
                        let name = path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .unwrap_or("");
                        if (name.starts_with("libng_driver_")
                            || name.starts_with("libng_plugin_")
                            || name.starts_with("ng_driver_")
                            || name.starts_with("ng_plugin_"))
                            && matches!(
                                path.extension().and_then(|ext| ext.to_str()),
                                Some("so" | "dylib" | "dll")
                            )
                        {
                            record_artifact(path, &mut artifacts)?;
                        }
                    }
                }
            }
            Some("compiler-message") => {
                if let Some(rendered) = message["message"]["rendered"].as_str() {
                    eprint!("{rendered}");
                }
            }
            _ => {}
        }
    }
    let status = child.wait()?;
    if !status.success() {
        anyhow::bail!("Build failed");
    }
    if build_ids.len() != 1 {
        anyhow::bail!(
            "Shared build must produce exactly one SDK identity, observed {}",
            build_ids.len()
        );
    }
    let build_id = build_ids
        .into_iter()
        .next()
        .context("Missing SDK build identity")?;
    if artifacts.is_empty() {
        anyhow::bail!("Shared build did not report host or plugin artifacts");
    }
    let manifest = BuildManifest {
        build_id,
        artifacts: artifacts
            .into_iter()
            .map(|(filename, sha256)| ArtifactReceipt { filename, sha256 })
            .collect(),
    };
    let source_dir = source_dir.context("Cargo did not report the gateway executable directory")?;
    validate_artifacts(&source_dir, &manifest)?;
    Ok((manifest, source_dir))
}

fn record_artifact(path: &Path, artifacts: &mut BTreeMap<String, String>) -> Result<()> {
    let filename = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("Invalid artifact filename")?;
    let sha256 = artifact_checksum(path)?;
    if let Some(previous) = artifacts.insert(filename.to_owned(), sha256.clone()) {
        if previous != sha256 {
            anyhow::bail!("Cargo reported conflicting artifacts named {filename}");
        }
    }
    Ok(())
}

fn artifact_checksum(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hasher.update(&buffer[..count]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn build_output_dir(workspace_root: &Path, profile: &str, target: Option<&str>) -> PathBuf {
    let target_dir = env::var_os("CARGO_TARGET_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| workspace_root.join("target"));
    let target_dir = if target_dir.is_absolute() {
        target_dir
    } else {
        workspace_root.join(target_dir)
    };
    match target {
        Some(triple) => target_dir.join(triple).join(profile),
        None => target_dir.join(profile),
    }
}

/// Deploy built drivers and plugins
fn deploy_command(profile: &str, target: Option<&str>) -> Result<()> {
    let workspace_root = workspace_root()?;
    let source_dir = build_output_dir(&workspace_root, profile, target);
    let manifest: BuildManifest = serde_json::from_slice(
        &fs::read(source_dir.join(BUILD_MANIFEST))
            .context("Missing shared build manifest; run cargo xtask build before deployment")?,
    )?;
    deploy_from(&workspace_root, &source_dir, &manifest)
}

fn deploy_from(workspace_root: &Path, source_dir: &Path, manifest: &BuildManifest) -> Result<()> {
    println!("📦 Deploying drivers and plugins...");
    println!();
    validate_artifacts(source_dir, manifest)?;

    println!("   Source: {}", source_dir.display());
    println!();

    let lib_extension = manifest
        .artifacts
        .iter()
        .find_map(|artifact| {
            Path::new(&artifact.filename)
                .extension()
                .and_then(|extension| extension.to_str())
                .filter(|extension| matches!(*extension, "so" | "dylib" | "dll"))
        })
        .context("Shared build manifest has no dynamic plugins")?;
    let prefix = if lib_extension == "dll" { "" } else { "lib" };

    // Deploy drivers
    let drivers_dest = workspace_root.join("drivers").join("builtin");
    let drivers_count = deploy_libraries(
        source_dir,
        &drivers_dest,
        &format!("{prefix}ng_driver_*.{lib_extension}"),
        "drivers",
        manifest,
    )?;

    // Deploy plugins
    let plugins_dest = workspace_root.join("plugins").join("builtin");
    let plugins_count = deploy_libraries(
        source_dir,
        &plugins_dest,
        &format!("{prefix}ng_plugin_*.{lib_extension}"),
        "plugins",
        manifest,
    )?;

    println!();

    if drivers_count == 0 && plugins_count == 0 {
        anyhow::bail!(
            "No driver or plugin libraries found in {}\n\
             Make sure crates have [lib] crate-type = [\"cdylib\"]",
            source_dir.display()
        );
    }

    println!(
        "🚀 Ready to run: {}",
        source_dir.join("ng-gateway-bin").display()
    );

    Ok(())
}

/// Clean build artifacts
fn clean_command(clean_all: bool) -> Result<()> {
    let workspace_root = workspace_root()?;

    println!("🧹 Cleaning build artifacts...");

    let status = Command::new("cargo")
        .current_dir(&workspace_root)
        .arg("clean")
        .status()
        .context("Failed to execute cargo clean")?;

    if !status.success() {
        anyhow::bail!("cargo clean failed");
    }

    println!("✅ Build artifacts cleaned");

    if clean_all {
        // Clean deployed drivers
        let drivers_dir = workspace_root.join("drivers").join("builtin");
        if drivers_dir.exists() {
            println!("🧹 Cleaning deployed drivers...");
            fs::remove_dir_all(&drivers_dir)
                .context("Failed to remove drivers/builtin directory")?;
            println!("✅ Deployed drivers cleaned");
        }

        // Clean deployed plugins
        let plugins_dir = workspace_root.join("plugins").join("builtin");
        if plugins_dir.exists() {
            println!("🧹 Cleaning deployed plugins...");
            fs::remove_dir_all(&plugins_dir)
                .context("Failed to remove plugins/builtin directory")?;
            println!("✅ Deployed plugins cleaned");
        }
    }

    Ok(())
}

/// Discover packages (drivers or plugins) in a directory
fn discover_packages(base_dir: &Path) -> Result<Vec<String>> {
    let mut packages = Vec::new();

    if !base_dir.exists() {
        return Ok(packages);
    }

    let entries = fs::read_dir(base_dir)
        .with_context(|| format!("Failed to read directory: {}", base_dir.display()))?;

    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let cargo_toml = path.join("Cargo.toml");
            if cargo_toml.exists() {
                // Read Cargo.toml to get package name
                if let Ok(content) = fs::read_to_string(&cargo_toml) {
                    if let Some(name) = extract_package_name(&content) {
                        packages.push(name);
                    }
                }
            }
        }
    }

    packages.sort();
    Ok(packages)
}

/// Extract package name from Cargo.toml content
fn extract_package_name(content: &str) -> Option<String> {
    for line in content.lines() {
        let line = line.trim();
        if line.starts_with("name") && line.contains('=') {
            // Parse: name = "package-name"
            let parts: Vec<&str> = line.split('=').collect();
            if parts.len() == 2 {
                let name = parts[1].trim().trim_matches('"').trim_matches('\'');
                return Some(name.to_string());
            }
        }
    }
    None
}

/// Deploy libraries matching a pattern to a destination directory
fn deploy_libraries(
    source_dir: &Path,
    dest_dir: &Path,
    pattern: &str,
    category: &str,
    manifest: &BuildManifest,
) -> Result<usize> {
    // Create destination directory
    fs::create_dir_all(dest_dir)
        .with_context(|| format!("Failed to create directory: {}", dest_dir.display()))?;

    let mut copied_count = 0;

    let mut deployed = BTreeSet::new();
    for artifact in &manifest.artifacts {
        if matches_pattern(&artifact.filename, pattern) {
            let path = source_dir.join(&artifact.filename);
            let dest_path = dest_dir.join(&artifact.filename);
            fs::copy(&path, &dest_path)
                .with_context(|| format!("Failed to copy {}", artifact.filename))?;
            println!("   ✓ {} → {}", artifact.filename, category);
            deployed.insert(artifact.filename.as_str());
            copied_count += 1;
        }
    }
    // Builtin directories are managed by xtask. Never keep libraries from a
    // different build cohort beside the artifacts just verified and deployed.
    for entry in fs::read_dir(dest_dir)? {
        let entry = entry?;
        if let Some(filename) = entry.file_name().to_str() {
            if matches_pattern(filename, pattern) && !deployed.contains(filename) {
                fs::remove_file(entry.path())?;
            }
        }
    }

    Ok(copied_count)
}

fn validate_artifacts(source_dir: &Path, manifest: &BuildManifest) -> Result<()> {
    if manifest.build_id.len() != 64
        || !manifest
            .build_id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        anyhow::bail!("Invalid SDK identity in shared build manifest");
    }
    let mut filenames = BTreeSet::new();
    let mut host_present = false;
    for artifact in &manifest.artifacts {
        let path = Path::new(&artifact.filename);
        if path.components().count() != 1
            || path.file_name().and_then(|name| name.to_str()) != Some(&artifact.filename)
            || !filenames.insert(&artifact.filename)
        {
            anyhow::bail!("Invalid or duplicate artifact name in shared build manifest");
        }
        host_present |= matches!(
            artifact.filename.as_str(),
            "ng-gateway-bin" | "ng-gateway-bin.exe"
        );
        let checksum = artifact_checksum(&source_dir.join(path))?;
        if checksum != artifact.sha256 {
            anyhow::bail!(
                "Artifact {} differs from the shared build manifest; rebuild the complete cohort",
                artifact.filename
            );
        }
    }
    if !host_present {
        anyhow::bail!("Shared build manifest has no gateway host binary");
    }
    Ok(())
}

/// Get workspace root directory
fn workspace_root() -> Result<PathBuf> {
    let output = Command::new("cargo")
        .arg("locate-project")
        .arg("--workspace")
        .arg("--message-format=plain")
        .output()
        .context("Failed to locate workspace root")?;

    if !output.status.success() {
        anyhow::bail!("Failed to locate workspace");
    }

    let cargo_toml = String::from_utf8(output.stdout).context("Invalid UTF-8 in cargo output")?;
    let cargo_toml = cargo_toml.trim();

    let workspace_root = Path::new(cargo_toml)
        .parent()
        .context("Failed to get workspace root")?
        .to_path_buf();

    Ok(workspace_root)
}

/// Check if filename matches a simple glob pattern
fn matches_pattern(filename: &str, pattern: &str) -> bool {
    let pattern_parts: Vec<&str> = pattern.split('*').collect();

    if pattern_parts.len() != 2 {
        return filename == pattern;
    }

    let prefix = pattern_parts[0];
    let suffix = pattern_parts[1];

    filename.starts_with(prefix) && filename.ends_with(suffix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn create() -> Result<Self> {
            let path = env::temp_dir().join(format!(
                "ng-xtask-receipt-{}-{}",
                std::process::id(),
                NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path)?;
            Ok(Self(path))
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn recorded_build(directory: &Path) -> Result<BuildManifest> {
        let mut records = BTreeMap::new();
        for name in ["ng-gateway-bin", "libng_driver_test.so"] {
            let path = directory.join(name);
            fs::write(&path, format!("current build: {name}"))?;
            record_artifact(&path, &mut records)?;
        }
        Ok(BuildManifest {
            build_id: "a".repeat(64),
            artifacts: records
                .into_iter()
                .map(|(filename, sha256)| ArtifactReceipt { filename, sha256 })
                .collect(),
        })
    }

    #[test]
    fn deployment_refuses_replaced_or_missing_host_and_plugins() -> Result<()> {
        let directory = TestDirectory::create()?;
        let mut manifest = recorded_build(&directory.0)?;
        validate_artifacts(&directory.0, &manifest)?;
        fs::write(directory.0.join("libng_driver_test.so"), "old plugin")?;
        assert!(validate_artifacts(&directory.0, &manifest).is_err());
        manifest
            .artifacts
            .retain(|artifact| artifact.filename != "libng_driver_test.so");
        fs::remove_file(directory.0.join("ng-gateway-bin"))?;
        assert!(validate_artifacts(&directory.0, &manifest).is_err());
        Ok(())
    }

    #[test]
    fn deployment_copies_only_receipted_libraries_and_removes_stale_builtins() -> Result<()> {
        let directory = TestDirectory::create()?;
        let manifest = recorded_build(&directory.0)?;
        fs::write(
            directory.0.join("libng_driver_stale.so"),
            "old source artifact",
        )?;
        let destination = directory.0.join("builtin");
        fs::create_dir(&destination)?;
        fs::write(
            destination.join("libng_driver_previous.so"),
            "previous cohort",
        )?;
        validate_artifacts(&directory.0, &manifest)?;
        assert_eq!(
            deploy_libraries(
                &directory.0,
                &destination,
                "libng_driver_*.so",
                "drivers",
                &manifest
            )?,
            1
        );
        assert!(destination.join("libng_driver_test.so").is_file());
        assert!(!destination.join("libng_driver_stale.so").exists());
        assert!(!destination.join("libng_driver_previous.so").exists());
        Ok(())
    }

    #[test]
    fn receipt_rejects_path_traversal_and_missing_host() -> Result<()> {
        let directory = TestDirectory::create()?;
        let mut manifest = recorded_build(&directory.0)?;
        manifest.artifacts[0].filename = "../outside".to_owned();
        assert!(validate_artifacts(&directory.0, &manifest).is_err());
        manifest.artifacts.clear();
        assert!(validate_artifacts(&directory.0, &manifest).is_err());
        Ok(())
    }

    #[test]
    fn identical_ui_archive_preserves_output_and_parent_timestamps() -> Result<()> {
        let directory = TestDirectory::create()?;
        let dist = directory.0.join("dist");
        fs::create_dir(&dist)?;
        fs::write(dist.join("index.html"), b"same UI")?;
        let output = directory.0.join("ui.zip");
        pack_dir_to_zip(&dist, &output)?;
        let timestamp = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        fs::File::open(&output)?.set_times(fs::FileTimes::new().set_modified(timestamp))?;
        let before = fs::metadata(&output)?.modified()?;
        let parent_before = fs::metadata(&directory.0)?.modified()?;
        let original = fs::read(&output)?;
        // ZIP's DOS timestamp has two-second resolution. Short repeat tests can
        // accidentally conceal wall-clock timestamps enabled by another crate.
        std::thread::sleep(std::time::Duration::from_millis(2_100));
        pack_dir_to_zip(&dist, &output)?;
        let mut archive = zip::ZipArchive::new(fs::File::open(&output)?)?;
        assert_eq!(
            archive.by_index_raw(0)?.last_modified(),
            Some(zip::DateTime::default())
        );
        assert_eq!(fs::read(&output)?, original);
        assert_eq!(fs::metadata(&output)?.modified()?, before);
        assert_eq!(fs::metadata(&directory.0)?.modified()?, parent_before);
        Ok(())
    }

    #[test]
    fn ui_archive_tracks_add_edit_remove_without_stale_members() -> Result<()> {
        let directory = TestDirectory::create()?;
        let dist = directory.0.join("dist");
        fs::create_dir(&dist)?;
        fs::write(dist.join("index.html"), b"initial UI")?;
        let output = directory.0.join("ui.zip");
        pack_dir_to_zip(&dist, &output)?;
        let initial = fs::read(&output)?;
        fs::write(dist.join("extra.js"), b"new script")?;
        pack_dir_to_zip(&dist, &output)?;
        assert_ne!(fs::read(&output)?, initial);
        fs::write(dist.join("index.html"), b"changed UI")?;
        pack_dir_to_zip(&dist, &output)?;
        let mut archive = zip::ZipArchive::new(fs::File::open(&output)?)?;
        let mut bytes = Vec::new();
        archive.by_name("index.html")?.read_to_end(&mut bytes)?;
        assert_eq!(bytes, b"changed UI");
        assert_eq!(archive.len(), 2);
        drop(archive);
        fs::remove_file(dist.join("extra.js"))?;
        fs::write(dist.join("index.html"), b"initial UI")?;
        pack_dir_to_zip(&dist, &output)?;
        assert_eq!(fs::read(&output)?, initial);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn failed_ui_pack_preserves_prior_archive_and_rejects_symlinks() -> Result<()> {
        let directory = TestDirectory::create()?;
        let dist = directory.0.join("dist");
        fs::create_dir(&dist)?;
        fs::write(dist.join("index.html"), b"valid UI")?;
        let output = directory.0.join("ui.zip");
        pack_dir_to_zip(&dist, &output)?;
        let initial = fs::read(&output)?;
        let before = fs::metadata(&output)?.modified()?;
        std::os::unix::fs::symlink(dist.join("index.html"), dist.join("linked.html"))?;
        assert!(pack_dir_to_zip(&dist, &output).is_err());
        assert_eq!(fs::read(&output)?, initial);
        assert_eq!(fs::metadata(&output)?.modified()?, before);
        Ok(())
    }

    #[test]
    fn archive_comparison_checks_bytes_beyond_the_first_buffer() -> Result<()> {
        let directory = TestDirectory::create()?;
        let output = directory.0.join("existing.zip");
        let mut data = vec![b'a'; 150_000];
        fs::write(&output, &data)?;
        let mut candidate = tempfile::tempfile()?;
        io::copy(&mut data.as_slice(), &mut candidate)?;
        candidate.seek(SeekFrom::Start(0))?;
        assert!(archive_matches(&mut candidate, &output)?);
        data[140_000] = b'b';
        fs::write(&output, data)?;
        candidate.seek(SeekFrom::Start(0))?;
        assert!(!archive_matches(&mut candidate, &output)?);
        Ok(())
    }
}
