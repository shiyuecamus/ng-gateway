use crate::architecture::{
    authored::{self, Inspection},
    compiler_audit,
};
use anyhow::{Context, Result as AnyhowResult};
use build_artifacts::{BuildManifest, BuildOutput};
use build_cohort::{BuildPublication, CohortKind, PublishedBuild};
use build_inputs::BuildInputs;
use clap::{Parser, Subcommand, ValueEnum};
use ng_gateway_ui_artifact::{UiArtifactStore, UiBuildLimits};
use std::{
    collections::BTreeSet,
    env, fs,
    path::{Path, PathBuf},
    process::{Command, ExitCode},
};

mod architecture;
mod build_artifacts;
mod build_cohort;
#[path = "../../ng-gateway-sdk/build_environment.rs"]
mod build_environment;
mod build_inputs;
mod protocol_boundary;
mod sdk_public_paths;
mod test_layout;

#[derive(Parser)]
#[command(name = "ng-gateway-xtask")]
#[command(about = "Task runner for ng-gateway project", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Evaluate the Phase-01 engineering policy against the workspace inputs.
    Architecture {
        #[command(subcommand)]
        command: ArchitectureCommand,
    },
    /// Validate deployed configuration with the Gateway startup parser.
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// Verify the management and plugin wire contracts.
    Contracts {
        #[command(subcommand)]
        command: ContractsCommand,
    },
    /// Verify SQLite boot and repository schema behavior.
    Schema {
        #[command(subcommand)]
        command: SchemaCommand,
    },
    /// Execute the required system scenarios for an implementation phase.
    System {
        #[command(subcommand)]
        command: SystemCommand,
    },
    /// Execute the performance workloads for an implementation phase.
    Performance {
        #[command(subcommand)]
        command: PerformanceCommand,
    },
    /// Publish an existing public UI dist as an immutable build input.
    StageUi {
        /// Complete public Vite output directory.
        #[arg(long)]
        dist_dir: PathBuf,
        /// Owned append-only artifact store.
        #[arg(long, default_value = "ng-gateway-web/ui-dist")]
        out_dir: PathBuf,
    },
    /// Completely verify a selected immutable public UI tree.
    VerifyUi {
        /// Owned UI artifact store with a selected CURRENT object.
        #[arg(long, default_value = "ng-gateway-web/ui-dist")]
        dir: PathBuf,
    },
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

        /// Existing complete dist directory to stage, e.g. `ng-gateway-ui/apps/web-antd/dist`.
        ///
        /// If not set, xtask will run pnpm build to generate it.
        #[arg(long)]
        ui_dist_dir: Option<PathBuf>,

        /// Content-identified UI artifact store for embedding.
        #[arg(long, default_value = "ng-gateway-web/ui-dist")]
        ui_out_dir: PathBuf,

        /// Run `pnpm install --frozen-lockfile` before UI build (when `--ui-dist-dir` is not set).
        #[arg(long, default_value_t = true)]
        ui_install: bool,

        /// Only build the gateway binary (skip drivers/plugins discovery and deployment).
        ///
        /// This is intended for packaging scenarios (e.g. Homebrew).
        #[arg(long, default_value_t = false)]
        bin_only: bool,

        /// Build an embedded-UI SDK reference host with Modbus and ThingsBoard.
        #[arg(long, conflicts_with = "bin_only")]
        sdk_reference: bool,

        /// Skip deploying built drivers/plugins into `drivers/builtin` and `plugins/builtin`.
        #[arg(long, default_value_t = false)]
        no_deploy: bool,

        /// Record the immutable output directory in a new file for this invocation.
        #[arg(long)]
        cohort_path_file: Option<PathBuf>,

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

    /// Print the selected immutable gateway build directory.
    CohortDir {
        /// Build profile to resolve (debug/release).
        #[arg(short, long, default_value = "debug")]
        profile: String,

        /// Cargo target triple for a build that used an explicit target.
        #[arg(long)]
        target: Option<String>,

        /// Resolve the host-only build.
        #[arg(long)]
        bin_only: bool,

        /// Resolve the SDK reference build.
        #[arg(long, conflicts_with = "bin_only")]
        sdk_reference: bool,
    },

    /// Clean build artifacts and deployed libraries
    Clean {
        /// Also remove deployed drivers and plugins
        #[arg(long)]
        all: bool,
    },
}

#[derive(Subcommand)]
enum ArchitectureCommand {
    /// Report architecture findings and incomplete policy coverage.
    Check {
        #[arg(long, value_enum, default_value_t = ArchitectureFormat::Text)]
        format: ArchitectureFormat,
    },
    /// Audit function ownership and pending source-bound architecture reviews.
    AuditFunctions {
        #[arg(long, value_enum, default_value_t = ArchitectureFormat::Text)]
        format: ArchitectureFormat,
        #[arg(long)]
        require_reviewed: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum ArchitectureFormat {
    Text,
    Json,
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Run configuration tests and the deployment renderers.
    Check,
}

#[derive(Subcommand)]
enum ContractsCommand {
    /// Run the registered wire contract cases against current code.
    Check,
}

#[derive(Subcommand)]
enum SchemaCommand {
    /// Run the registered SQLite cases against the current product crates.
    Verify,
}

#[derive(Subcommand)]
enum SystemCommand {
    /// Run actual Cargo system cases and record their terminal outcomes.
    Verify {
        #[arg(long, value_enum)]
        phase: VerificationPhase,
    },
}

#[derive(Subcommand)]
enum PerformanceCommand {
    /// Execute the actual performance tests and retain their raw measurements.
    Run {
        #[arg(long, value_enum)]
        phase: VerificationPhase,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum VerificationPhase {
    #[value(name = "P01")]
    P01,
    #[value(name = "P03")]
    P03,
    #[value(name = "P05")]
    P05,
    #[value(name = "P06")]
    P06,
}

/// Arguments for the `xtask build` command.
///
/// Clippy note:
/// This groups build-related parameters to avoid a wide function signature and keep
/// the call site readable.
struct BuildCommandArgs<'a> {
    /// Build profile name (e.g. `debug`, `release`).
    profile: &'a str,
    /// Whether to build and package the Web UI (`dist` + immutable UI store).
    build_ui: bool,
    /// UI app name under `ng-gateway-ui/apps/`, e.g. `web-antd`.
    ui_app: &'a str,
    /// Frontend monorepo root directory (contains pnpm-workspace.yaml).
    ui_root: &'a Path,
    /// Existing dist directory to pack. If not set, xtask will build it with pnpm.
    ui_dist_dir: Option<&'a PathBuf>,
    /// Content-identified UI artifact store for embedding.
    ui_out_dir: &'a Path,
    /// Whether to run `pnpm install --frozen-lockfile` before building UI.
    ui_install: bool,
    /// Exact host and module selection.
    kind: CohortKind,
    /// Skip deploying built drivers/plugins into builtin directories.
    no_deploy: bool,
    /// Caller-owned destination for the path of this successful build.
    cohort_path_file: Option<&'a Path>,
    /// Extra cargo args forwarded to `cargo build`.
    cargo_args: &'a [String],
}

fn main() -> ExitCode {
    if compiler_audit::requested() {
        return command_exit(compiler_audit::run());
    }
    let cli = Cli::parse();

    let result = match cli.command {
        Commands::Architecture {
            command: ArchitectureCommand::Check { format },
        } => workspace_root().and_then(|root| {
            authored::check(
                &root,
                Inspection::Architecture {
                    json: matches!(format, ArchitectureFormat::Json),
                },
            )
        }),
        Commands::Architecture {
            command:
                ArchitectureCommand::AuditFunctions {
                    format,
                    require_reviewed,
                },
        } => workspace_root().and_then(|root| {
            authored::check(
                &root,
                Inspection::FunctionAudit {
                    json: matches!(format, ArchitectureFormat::Json),
                    require_reviewed,
                },
            )
        }),
        Commands::Config {
            command: ConfigCommand::Check,
        } => run_verifier("contracts/config_check.py", &[]),
        Commands::Contracts {
            command: ContractsCommand::Check,
        } => run_verifier("contracts/contracts_check.py", &[]),
        Commands::Schema {
            command: SchemaCommand::Verify,
        } => run_verifier("contracts/schema_verify.py", &[]),
        Commands::System {
            command: SystemCommand::Verify { phase },
        } => match phase {
            VerificationPhase::P01 => run_verifier("system/verify_foundation.py", &[]),
            VerificationPhase::P03 => run_verifier("system/verify_lifecycle.py", &[]),
            VerificationPhase::P05 => run_verifier("system/verify_phase_five.py", &[]),
            VerificationPhase::P06 => run_verifier("system/verify_phase_six.py", &[]),
        },
        Commands::Performance {
            command: PerformanceCommand::Run { phase },
        } => match phase {
            VerificationPhase::P01 => run_verifier("performance/verify.py", &[]),
            VerificationPhase::P03 => run_verifier("performance/verify.py", &["--phase", "P03"]),
            VerificationPhase::P05 => run_verifier("performance/verify_phase_five.py", &[]),
            VerificationPhase::P06 => run_verifier("performance/verify_phase_six.py", &[]),
        },
        Commands::StageUi { dist_dir, out_dir } => workspace_root().and_then(|root| {
            let input = if dist_dir.is_absolute() {
                dist_dir
            } else {
                root.join(dist_dir)
            };
            let output = if out_dir.is_absolute() {
                out_dir
            } else {
                root.join(out_dir)
            };
            let artifact = UiArtifactStore::new(output, UiBuildLimits::from_environment()?)?
                .publish(&input)?;
            println!(
                "UI {}: {} files, {} content bytes",
                artifact.id, artifact.files, artifact.content_bytes
            );
            Ok(())
        }),
        Commands::VerifyUi { dir } => workspace_root().and_then(|root| {
            let directory = if dir.is_absolute() {
                dir
            } else {
                root.join(dir)
            };
            let artifact = UiArtifactStore::new(directory, UiBuildLimits::from_environment()?)?
                .current()?
                .context("UI artifact store has no selected complete tree")?;
            println!(
                "UI {} verified: {} files, {} content bytes",
                artifact.id, artifact.files, artifact.content_bytes
            );
            Ok(())
        }),
        Commands::Build {
            profile,
            without_ui,
            ui_app,
            ui_root,
            ui_dist_dir,
            ui_out_dir,
            ui_install,
            bin_only,
            sdk_reference,
            no_deploy,
            cohort_path_file,
            cargo_args,
        } => build_command(BuildCommandArgs {
            profile: &profile,
            build_ui: !without_ui,
            ui_app: &ui_app,
            ui_root: &ui_root,
            ui_dist_dir: ui_dist_dir.as_ref(),
            ui_out_dir: &ui_out_dir,
            ui_install,
            kind: CohortKind::from_flags(bin_only, sdk_reference),
            no_deploy,
            cohort_path_file: cohort_path_file.as_deref(),
            cargo_args: &cargo_args,
        }),
        Commands::Deploy { profile, target } => deploy_command(&profile, target.as_deref()),
        Commands::CohortDir {
            profile,
            target,
            bin_only,
            sdk_reference,
        } => workspace_root()
            .and_then(|root| {
                selected_build(
                    &root,
                    &profile,
                    target.as_deref(),
                    CohortKind::from_flags(bin_only, sdk_reference),
                )
            })
            .map(|cohort| {
                println!("{}", cohort.directory.display());
            }),
        Commands::Clean { all } => clean_command(all),
    };

    command_exit(result)
}

fn command_exit(result: AnyhowResult<()>) -> ExitCode {
    match result {
        Ok(_) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("❌ Error: {:#}", e);
            ExitCode::FAILURE
        }
    }
}

fn run_verifier(script: &str, arguments: &[&str]) -> AnyhowResult<()> {
    let root = workspace_root()?;
    let status = Command::new("python3.13")
        .arg("-B")
        .arg(root.join("ng-gateway-xtask/verification").join(script))
        .args(arguments)
        .current_dir(root)
        .status()
        .with_context(|| format!("Launch verifier {script}"))?;
    anyhow::ensure!(status.success(), "Verifier {script} failed with {status}");
    Ok(())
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

/// Build UI when requested and publish one immutable public resource tree.
fn ui_build_and_stage(
    app: &str,
    ui_root: &Path,
    dist_dir: Option<&PathBuf>,
    out_dir: &Path,
    install: bool,
) -> AnyhowResult<()> {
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

    let output = if out_dir.is_absolute() {
        out_dir.to_path_buf()
    } else {
        workspace_root.join(out_dir)
    };
    let artifact =
        UiArtifactStore::new(output, UiBuildLimits::from_environment()?)?.publish(&dist_dir)?;
    println!(
        "UI {} published: {} files, {} content bytes",
        artifact.id, artifact.files, artifact.content_bytes
    );
    Ok(())
}

/// Build drivers and plugins, then deploy them
fn build_command(args: BuildCommandArgs<'_>) -> AnyhowResult<()> {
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

    let mut cargo_args = args.cargo_args.to_vec();
    if args.kind == CohortKind::SdkReference {
        cargo_args.extend(["--features".into(), "ng-gateway-bin/ui-embedded".into()]);
    }
    let inputs = BuildInputs::inspect(&workspace_root, &cargo_args)?;
    let publication = BuildPublication::begin(&inputs.target_directory)?;

    let cargo_program = cargo_build_program();
    let cross = Path::new(&cargo_program)
        .file_stem()
        .is_some_and(|name| name == "cross");
    let ui_store = if args.ui_out_dir.is_absolute() {
        args.ui_out_dir.to_path_buf()
    } else {
        workspace_root.join(args.ui_out_dir)
    };
    let parent = fs::canonicalize(ui_store.parent().context("UI store needs a parent")?)?;
    let ui_store = parent.join(
        ui_store
            .file_name()
            .context("UI store needs a directory name")?,
    );
    let ui_build_input = if cross {
        ui_store
            .strip_prefix(&workspace_root)
            .context("cross UI input must be inside the mounted workspace")?
    } else {
        &ui_store
    };

    if args.build_ui {
        println!("🎨 Building UI assets...");
        ui_build_and_stage(
            args.ui_app,
            args.ui_root,
            args.ui_dist_dir,
            args.ui_out_dir,
            args.ui_install,
        )?;
        println!();
    }

    // Discover drivers and plugins
    let (drivers, plugins) = match args.kind {
        CohortKind::Host => (Vec::new(), Vec::new()),
        CohortKind::Full => (
            discover_packages(&workspace_root.join("ng-gateway-southward"))?,
            discover_packages(&workspace_root.join("ng-gateway-northward"))?,
        ),
        CohortKind::SdkReference => (
            vec!["ng-driver-modbus".into()],
            vec!["ng-plugin-thingsboard".into()],
        ),
    };

    if drivers.is_empty() && plugins.is_empty() && args.kind == CohortKind::Full {
        anyhow::bail!("No drivers or plugins found to build");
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

    let ui_tree = UiArtifactStore::new(ui_store.clone(), UiBuildLimits::from_environment()?)?
        .current()?
        .map(|artifact| artifact.id.to_string());
    if args.kind == CohortKind::SdkReference && ui_tree.is_none() {
        anyhow::bail!("SDK reference requires a published UI tree");
    }
    let mut cmd = Command::new(&cargo_program);
    cmd.current_dir(&workspace_root);
    cmd.env("NG_UI_ARTIFACT_STORE", ui_build_input);
    cmd.env(
        "NG_UI_ARTIFACT_TREE",
        ui_tree.as_deref().unwrap_or("unavailable"),
    );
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
        "packages": &packages,
        "profile": args.profile,
        "cargo_args": &cargo_args,
        "ui_tree": ui_tree,
    });
    cmd.env("NG_GATEWAY_BUILD_CONTEXT", serde_json::to_string(&context)?);

    // Add user-provided cargo arguments
    for arg in &cargo_args {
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
    if cross {
        if let Some(triple) = extract_target_triple(&cargo_args) {
            if triple == "aarch64-unknown-linux-gnu" {
                cmd.env("CC", "aarch64-linux-gnu-gcc");
                cmd.env("CXX", "aarch64-linux-gnu-g++");
                cmd.env("AR", "aarch64-linux-gnu-ar");
                cmd.env("RANLIB", "aarch64-linux-gnu-ranlib");
                cmd.env("STRIP", "aarch64-linux-gnu-strip");
            }
        }
    }

    let output = BuildOutput::run(&mut cmd, &inputs, &packages, cross)?;
    let cohort = publication.publish(output, args.kind)?;

    println!();
    println!("✅ Build completed successfully");
    println!("   Artifacts: {}", cohort.directory.display());
    println!();

    // Deploy drivers and plugins
    // Deploy only makes sense when we built drivers/plugins.
    if args.kind == CohortKind::Full && !args.no_deploy {
        deploy_from(&workspace_root, &cohort)?;
    }
    if let Some(path) = args.cohort_path_file {
        cohort.write_path(path)?;
    }

    Ok(())
}

/// Deploy built drivers and plugins
fn deploy_command(profile: &str, target: Option<&str>) -> AnyhowResult<()> {
    let workspace_root = workspace_root()?;
    let cohort = selected_build(&workspace_root, profile, target, CohortKind::Full)?;
    deploy_from(&workspace_root, &cohort)
}

/// Resolve the selected cohort using Cargo's active target configuration.
fn selected_build(
    workspace_root: &Path,
    profile: &str,
    target: Option<&str>,
    kind: CohortKind,
) -> AnyhowResult<PublishedBuild> {
    let inputs = BuildInputs::inspect(workspace_root, &[])?;
    PublishedBuild::current(&inputs.target_directory, profile, target, kind)
}

fn deploy_from(workspace_root: &Path, cohort: &PublishedBuild) -> AnyhowResult<()> {
    let source_dir = cohort.directory.as_path();
    let manifest = &cohort.manifest;
    println!("📦 Deploying drivers and plugins...");
    println!();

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
        source_dir.join(manifest.host_filename()?).display()
    );

    Ok(())
}

/// Clean build artifacts
fn clean_command(clean_all: bool) -> AnyhowResult<()> {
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
fn discover_packages(base_dir: &Path) -> AnyhowResult<Vec<String>> {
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
) -> AnyhowResult<usize> {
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

/// Get workspace root directory
fn workspace_root() -> AnyhowResult<PathBuf> {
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
    use crate::build_artifacts::ArtifactReceipt;
    use anyhow::Result as AnyhowResult;
    use cap_std::{ambient_authority, fs::Dir};
    #[cfg(unix)]
    use std::os::unix::fs as unix_fs;
    use std::{
        fs::{File, FileTimes},
        process,
        sync::atomic::{AtomicU64, Ordering},
        time::{self, Duration},
    };

    static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn create() -> AnyhowResult<Self> {
            let path = env::temp_dir().join(format!(
                "ng-xtask-receipt-{}-{}",
                process::id(),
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

    fn recorded_build(directory: &Path) -> AnyhowResult<BuildManifest> {
        let opened = Dir::open_ambient_dir(directory, ambient_authority())?;
        let mut records = Vec::new();
        for name in ["ng-gateway-bin", "libng_driver_test.so"] {
            let path = directory.join(name);
            fs::write(&path, format!("current build: {name}"))?;
            records.push(ArtifactReceipt::capture(&opened, name.as_ref())?.0);
        }
        Ok(BuildManifest {
            build_id: "a".repeat(64),
            artifacts: records,
        })
    }

    #[test]
    fn deployment_refuses_replaced_or_missing_host_and_plugins() -> AnyhowResult<()> {
        let directory = TestDirectory::create()?;
        let opened = Dir::open_ambient_dir(&directory.0, ambient_authority())?;
        let mut manifest = recorded_build(&directory.0)?;
        manifest.validate()?;
        manifest.verify_payloads(&opened)?;
        fs::write(directory.0.join("libng_driver_test.so"), "old plugin")?;
        assert!(manifest.verify_payloads(&opened).is_err());
        manifest
            .artifacts
            .retain(|artifact| artifact.filename != "libng_driver_test.so");
        fs::remove_file(directory.0.join("ng-gateway-bin"))?;
        assert!(manifest.verify_payloads(&opened).is_err());
        Ok(())
    }

    #[test]
    fn deployment_copies_only_receipted_libraries_and_removes_stale_builtins() -> AnyhowResult<()> {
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
        manifest.validate()?;
        let opened = Dir::open_ambient_dir(&directory.0, ambient_authority())?;
        manifest.verify_payloads(&opened)?;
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
    fn receipt_rejects_path_traversal_and_missing_host() -> AnyhowResult<()> {
        let directory = TestDirectory::create()?;
        let mut manifest = recorded_build(&directory.0)?;
        manifest.artifacts[0].filename = "../outside".to_owned();
        assert!(manifest.validate().is_err());
        manifest.artifacts.clear();
        assert!(manifest.validate().is_err());
        Ok(())
    }

    #[test]
    fn identical_ui_tree_preserves_pointer_and_watched_parent_timestamps() -> AnyhowResult<()> {
        let directory = TestDirectory::create()?;
        let dist = directory.0.join("dist");
        fs::create_dir(&dist)?;
        fs::write(dist.join("index.html"), b"same UI")?;
        let root = directory.0.join("ui-store");
        let store = UiArtifactStore::new(root.clone(), UiBuildLimits::default())?;
        let initial = store.publish(&dist)?;
        let stamp = time::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        File::open(root.join("CURRENT"))?.set_times(FileTimes::new().set_modified(stamp))?;
        let pointer_before = fs::metadata(root.join("CURRENT"))?.modified()?;
        let parent_before = fs::metadata(&root)?.modified()?;
        // Identity must not depend on source mtime, including ZIP's former
        // two-second DOS timestamp resolution.
        File::open(dist.join("index.html"))?
            .set_times(FileTimes::new().set_modified(stamp + Duration::from_secs(100_000)))?;
        assert_eq!(store.publish(&dist)?.id, initial.id);
        assert_eq!(
            fs::metadata(root.join("CURRENT"))?.modified()?,
            pointer_before
        );
        assert_eq!(fs::metadata(&root)?.modified()?, parent_before);
        Ok(())
    }

    #[test]
    fn ui_tree_tracks_add_edit_remove_without_stale_members() -> AnyhowResult<()> {
        let directory = TestDirectory::create()?;
        let dist = directory.0.join("dist");
        fs::create_dir(&dist)?;
        fs::write(dist.join("index.html"), b"initial UI")?;
        let store = UiArtifactStore::new(directory.0.join("ui-store"), UiBuildLimits::default())?;
        let initial = store.publish(&dist)?;
        fs::write(dist.join("extra.js"), b"new script")?;
        assert_ne!(store.publish(&dist)?.id, initial.id);
        fs::write(dist.join("index.html"), b"changed UI")?;
        let changed = store.publish(&dist)?;
        assert_eq!(
            fs::read(changed.directory.join("index.html"))?,
            b"changed UI"
        );
        assert_eq!(changed.files, 2);
        fs::remove_file(dist.join("extra.js"))?;
        fs::write(dist.join("index.html"), b"initial UI")?;
        assert_eq!(store.publish(&dist)?.id, initial.id);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn failed_ui_stage_preserves_prior_selection_and_rejects_symlinks() -> AnyhowResult<()> {
        let directory = TestDirectory::create()?;
        let dist = directory.0.join("dist");
        fs::create_dir(&dist)?;
        fs::write(dist.join("index.html"), b"valid UI")?;
        let root = directory.0.join("ui-store");
        let store = UiArtifactStore::new(root.clone(), UiBuildLimits::default())?;
        let initial = store.publish(&dist)?;
        let before = fs::metadata(root.join("CURRENT"))?.modified()?;
        unix_fs::symlink(dist.join("index.html"), dist.join("linked.html"))?;
        assert!(store.publish(&dist).is_err());
        assert_eq!(
            store
                .current()?
                .ok_or_else(|| anyhow::anyhow!("selection absent"))?
                .id,
            initial.id
        );
        assert_eq!(fs::metadata(root.join("CURRENT"))?.modified()?, before);
        Ok(())
    }

    #[test]
    fn ui_identity_checks_bytes_beyond_the_first_buffer() -> AnyhowResult<()> {
        let directory = TestDirectory::create()?;
        let dist = directory.0.join("dist");
        fs::create_dir(&dist)?;
        let mut bytes = vec![b'a'; 150_000];
        fs::write(dist.join("index.html"), &bytes)?;
        let store = UiArtifactStore::new(directory.0.join("ui-store"), UiBuildLimits::default())?;
        let initial = store.publish(&dist)?;
        bytes[140_000] = b'b';
        fs::write(dist.join("index.html"), &bytes)?;
        let changed = store.publish(&dist)?;
        assert_ne!(changed.id, initial.id);
        assert_eq!(fs::read(changed.directory.join("index.html"))?, bytes);
        Ok(())
    }
}
