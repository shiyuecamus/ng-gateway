//! The independent managed reference is restored offline into a new SDK and package home.
use super::{copy_file, FIXTURES};
use crate::{
    package::native::{ImageKind, Target},
    verify::{
        abi::digest,
        evidence::read_json,
        execution::{CommandSpec, RunContext},
        peers::source::{extract, verify_file, Build, Pin},
        receipts,
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use flate2::bufread::GzDecoder;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256, Sha512};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{BufReader, Read, Seek},
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

const MANAGED: Pin = Pin {
    repository: "https://github.com/CristianMori/EthernetIpSharp",
    commit: "2e0b6bb25991c48945bf8642ff03c5bc78f77228",
};
const SPEC: &str = "54db2ed24a14738877efea67bfe3cdc85e8930b0fd91da2cf10ae6cf493371b3";
const PATCH: &str = "1b3daac95693f5e1cfd731599a2830a5917a1ca681928e343b110d4b5e55b22a";
const PROGRAM: &str = "b6a4b94bed761009cda753e818e1242053569f4ac5a0fa5eaa72ef669a06bec8";
const LICENSE: &str = "9c36708791f871dd68a825a2a7b7bc79c9592e43aed0c0875e46c94dd14022f0";
const SDK: &str = "8.0.426";
const METADATA: &str =
    "https://dotnetcli.blob.core.windows.net/dotnet/release-metadata/8.0/releases.json";
const PROJECTS: [&str; 4] = [
    "EthernetIPSharp.Cip",
    "EthernetIPSharp.Connections",
    "EthernetIPSharp.Logix",
    "EthernetIPSharp.Protocol",
];
const HOST_PROJECT: &str = r#"<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <OutputType>Exe</OutputType>
    <TargetFramework>net8.0</TargetFramework>
    <ImplicitUsings>enable</ImplicitUsings>
    <Nullable>enable</Nullable>
  </PropertyGroup>
  <ItemGroup>
    <ProjectReference Include="../source/src/EthernetIPSharp.Cip/EthernetIPSharp.Cip.csproj"/>
    <ProjectReference Include="../source/src/EthernetIPSharp.Logix/EthernetIPSharp.Logix.csproj"/>
    <ProjectReference Include="../source/src/EthernetIPSharp.Protocol/EthernetIPSharp.Protocol.csproj"/>
  </ItemGroup>
</Project>
"#;
const NO_FEEDS: &str = r#"<configuration><packageSources><clear /></packageSources><fallbackPackageFolders><clear /></fallbackPackageFolders></configuration>"#;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Change {
    original: String,
    qualified: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Spec {
    repository: String,
    commit: String,
    sdk_version: String,
    files: BTreeMap<String, Change>,
    scope: String,
    authority: String,
}

impl Spec {
    fn open(fixture: &Path) -> AnyhowResult<Self> {
        for (name, sha) in [
            ("qualification.json", SPEC),
            ("Program.cs", PROGRAM),
            ("qualification.patch", PATCH),
            ("UPSTREAM-LICENSE", LICENSE),
        ] {
            verify_file(&fixture.join(name), sha)?;
        }
        let value: Self = read_json(&fixture.join("qualification.json"))?;
        ensure!(
            value.repository == MANAGED.repository
                && value.commit == MANAGED.commit
                && value.sdk_version == SDK
                && value.files.len() == 4,
            "Unexpected managed source or SDK"
        );
        Ok(value)
    }

    fn verify_sources(&self, source: &Path, patched: bool) -> AnyhowResult<()> {
        verify_file(&source.join("LICENSE"), LICENSE)?;
        verify_file(
            &source.join("src/Directory.Build.props"),
            "96270c1609958c1e00ce6055d9725429b4176ff2af2dce6e1bec6eca055ea578",
        )?;
        for (name, sha) in &self.files {
            verify_file(
                &source.join(name),
                if patched {
                    &sha.qualified
                } else {
                    &sha.original
                },
            )?;
        }
        Ok(())
    }
}

fn sdk_pin(target: Target) -> (&'static str, &'static str) {
    match target{
        Target::LinuxArm=>("linux-arm64","8a49694501bb67f35be0d345fec4ec660b7e311e6d31cde48e2699cc94cbd901d71dc5aef61a42bc35883e0175883cc2599f7f6ff4af3525381b7d7b8342bef5"),
        Target::LinuxIntel=>("linux-x64","8141d01bdc53f604aed3bb661b604707a64209f8a947cd81bf95b4f518951593d77864069191f54ea5e84362a409da6b0f69074bf893b283d7e0cf93e2bf20a8"),
        Target::MacIntel=>("osx-x64","44f5356cd8c96a937540547df6b71995636afe35827bc380478543cc7b7b3ca089679f3bee0498db3f6399bd9ee6b5829f3b452bcfc85d3c899714712ea3c5e3"),
        Target::MacArm=>("osx-arm64","17cd408c92eb6ceedc06d41fa726c783b9be020c6ae5f3624ad3a0b2c26a78aa7d09f38338003163a72bb14d437731debf533c0451a5c6a05de3b1e37a3aa50a"),
    }
}

fn archive_info(releases: &Value, target: Target) -> AnyhowResult<(String, &'static str)> {
    let (rid, sha) = sdk_pin(target);
    let url = format!(
        "https://builds.dotnet.microsoft.com/dotnet/Sdk/{SDK}/dotnet-sdk-{SDK}-{rid}.tar.gz"
    );
    let mut selected = releases["releases"]
        .as_array()
        .context("No SDK metadata")?
        .iter()
        .flat_map(|release| release["sdks"].as_array().into_iter().flatten())
        .filter(|sdk| sdk["version"] == SDK)
        .flat_map(|sdk| sdk["files"].as_array().into_iter().flatten())
        .filter(|file| {
            file["rid"] == rid && file["url"].as_str().is_some_and(|s| s.ends_with(".tar.gz"))
        });
    let sdk = selected.next().context("Missing pinned SDK target")?;
    ensure!(
        selected.next().is_none()
            && sdk["url"] == url
            && sdk["hash"]
                .as_str()
                .is_some_and(|value| value.eq_ignore_ascii_case(sha)),
        "Unregistered or ambiguous SDK release"
    );
    Ok((url, sha))
}

fn unpack_sdk(archive: &Path, root: &Path, expected: &str) -> AnyhowResult<()> {
    let mut file = File::open(archive)?;
    let mut block = [0u8; 65536];
    let mut hash = Sha512::new();
    loop {
        let n = file.read(&mut block)?;
        if n == 0 {
            break;
        }
        hash.update(&block[..n]);
    }
    ensure!(
        hex::encode(hash.finalize()) == expected,
        "SDK archive digest changed"
    );
    file.rewind()?;
    let mut decoder = GzDecoder::new(BufReader::new(file));
    extract(&mut decoder, root, None)?;
    ensure!(
        decoder.into_inner().read(&mut block)? == 0,
        "Additional data after managed SDK"
    );
    Ok(())
}

struct Sdk {
    root: PathBuf,
    binary: PathBuf,
    host_sha256: String,
}

impl Sdk {
    fn acquire(build: &mut Build<'_>) -> AnyhowResult<Self> {
        let work = build.work;
        let target = Target::host()?;
        let metadata = build.download(METADATA, "releases.json", 8 * 1024 * 1024)?;
        let (url, sha) = archive_info(&read_json(&metadata)?, target)?;
        let archive = build.download(&url, "sdk.tar.gz", 320 * 1024 * 1024)?;
        let root = work.join("sdk");
        unpack_sdk(&archive, &root, sha)?;
        let binary = root.join("dotnet");
        target.verify(&mut File::open(&binary)?, ImageKind::Program)?;
        let host_sha256 = digest(&binary)?;
        for name in ["cli", "packages", "http-cache", "temporary", "plugin-cache"] {
            fs::create_dir(work.join(name))?;
        }
        let sdk = Self {
            root,
            binary,
            host_sha256,
        };
        let version = sdk.command(work, &["--version"], Duration::from_secs(60))?;
        let log = build.execute("sdk-version", version)?;
        ensure!(
            fs::read_to_string(log)?.trim() == SDK,
            "Selected another managed SDK"
        );
        Ok(sdk)
    }

    fn command(&self, work: &Path, args: &[&str], limit: Duration) -> AnyhowResult<CommandSpec> {
        verify_file(&self.binary, &self.host_sha256)?;
        let mut spec = CommandSpec::new(&self.binary, work, limit)?;
        environment(spec.command(), work, &self.root);
        spec.command().args(args);
        Ok(spec)
    }
}

fn environment(command: &mut Command, work: &Path, sdk: &Path) {
    command
        .env("HOME", work.join("cli"))
        .env("DOTNET_CLI_HOME", work.join("cli"))
        .env("DOTNET_ROOT", sdk)
        .env("TMPDIR", work.join("temporary"))
        .env("NUGET_PACKAGES", work.join("packages"))
        .env("NUGET_HTTP_CACHE_PATH", work.join("http-cache"))
        .env("NUGET_PLUGINS_CACHE_PATH", work.join("plugin-cache"))
        .env("DOTNET_MULTILEVEL_LOOKUP", "0")
        .env("DOTNET_NOLOGO", "1")
        .env("DOTNET_CLI_TELEMETRY_OPTOUT", "1")
        .env("DOTNET_CLI_WORKLOAD_UPDATE_NOTIFY_DISABLE", "1")
        .env("DOTNET_CLI_DO_NOT_USE_MSBUILD_SERVER", "1")
        .env("MSBUILDDISABLENODEREUSE", "1")
        .env("UseSharedCompilation", "false")
        .env("DOTNET_GENERATE_ASPNET_CERTIFICATE", "false");
}

fn members(directory: &Path) -> AnyhowResult<BTreeMap<String, String>> {
    let mut files = BTreeMap::new();
    for item in directory.read_dir()? {
        let item = item?;
        let name = item
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("Invalid managed filename"))?;
        ensure!(
            name.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                && item.file_type()?.is_file()
                && item.metadata()?.len() > 0
                && files.insert(name, digest(&item.path())?).is_none(),
            "Unexpected managed artifact"
        );
    }
    Ok(files)
}

fn expected_members() -> BTreeSet<String> {
    let mut expected = [
        "TemplatePeer",
        "TemplatePeer.runtimeconfig.json",
        "TemplatePeer.deps.json",
        "UPSTREAM-LICENSE",
    ]
    .into_iter()
    .map(str::to_owned)
    .collect::<BTreeSet<_>>();
    for name in PROJECTS {
        expected.insert(format!("{name}.xml"));
    }
    for name in PROJECTS.into_iter().chain(["TemplatePeer"]) {
        for ext in ["dll", "pdb"] {
            expected.insert(format!("{name}.{ext}"));
        }
    }
    expected
}

/// Preserve the original sorted ASCII JSON encoding including the two separator spaces.
fn cohort(files: &BTreeMap<String, String>) -> AnyhowResult<String> {
    let pairs = files
        .iter()
        .map(|(name, hash)| -> AnyhowResult<String> {
            ensure!(
                name.is_ascii() && hash.is_ascii(),
                "Non-ASCII cohort key or digest"
            );
            Ok(format!(
                "{}: {}",
                serde_json::to_string(name)?,
                serde_json::to_string(hash)?
            ))
        })
        .collect::<AnyhowResult<Vec<_>>>()?;
    Ok(hex::encode(Sha256::digest(
        format!("{{{}}}", pairs.join(", ")).as_bytes(),
    )))
}

fn check_projects(record: &Value, include_host: bool) -> AnyhowResult<()> {
    let mut expected = PROJECTS.into_iter().collect::<BTreeSet<_>>();
    if include_host {
        expected.insert("TemplatePeer");
    }
    let target = if include_host {
        ".NETCoreApp,Version=v8.0"
    } else {
        "net8.0"
    };
    let resolutions = record["targets"][target]
        .as_object()
        .context("No target resolution")?;
    ensure!(
        record["targets"]
            .as_object()
            .is_some_and(|rows| rows.len() == 1)
            && resolutions.len() == expected.len(),
        "Unexpected managed target graph"
    );
    for (name, library) in record["libraries"]
        .as_object()
        .context("No managed libraries")?
    {
        let (project, version) = name.split_once('/').context("Invalid managed package")?;
        ensure!(
            library["type"] == "project"
                && !version.is_empty()
                && expected.remove(project)
                && resolutions.contains_key(name),
            "Unknown, replaced or duplicated NuGet dependency"
        );
        if include_host {
            let runtime = resolutions[name]["runtime"]
                .as_object()
                .context("Missing runtime assembly")?;
            ensure!(
                runtime.len() == 1 && runtime.contains_key(&format!("{project}.dll")),
                "Substituted runtime assembly"
            );
        }
    }
    ensure!(expected.is_empty(), "Missing referenced project");
    Ok(())
}

fn verify_assets(work: &Path) -> AnyhowResult<String> {
    let index = work.join("host/obj/project.assets.json");
    let assets: Value = read_json(&index)?;
    check_projects(&assets, false)?;
    let restore = &assets["project"]["restore"];
    ensure!(
        (restore.get("sources").is_none()
            || restore["sources"].as_object().is_some_and(|s| s.is_empty()))
            && restore["packagesPath"] == json!(work.join("packages"))
            && restore["configFilePaths"] == json!([work.join("NuGet.Config")])
            && work.join("packages").read_dir()?.next().is_none(),
        "Managed restore used unregistered sources or packages"
    );
    digest(&index)
}

fn restore(work: &Path, sdk: &Sdk, build: &mut Build<'_>) -> AnyhowResult<String> {
    let project = "host/TemplatePeer.csproj";
    let mut args = vec![
        "restore",
        project,
        "--configfile",
        "NuGet.Config",
        "--disable-parallel",
        "--no-cache",
        "--disable-build-servers",
        "-m:1",
    ];
    let mut locks = vec![work.join("host/packages.lock.json")];
    for name in PROJECTS {
        locks.push(
            work.join("source/src")
                .join(name)
                .join("packages.lock.json"),
        );
    }
    let mut locked = BTreeMap::new();
    for path in locks {
        if path.try_exists()? {
            ensure!(
                path.canonicalize()? == path && path.is_file(),
                "Invalid NuGet lock path"
            );
            let sha = digest(&path)?;
            locked.insert(path, sha);
        }
    }
    if !locked.is_empty() {
        args.push("--locked-mode");
    }
    let budget = build.run.bounded(Duration::from_secs(600))?;
    let restore = sdk.command(work, &args, Duration::from_secs(240))?;
    build.execute("restore", restore)?;
    let assets = verify_assets(work)?;
    let compile = sdk.command(
        work,
        &[
            "build",
            project,
            "-c",
            "Release",
            "--no-restore",
            "--nologo",
            "-v:q",
            "-m:1",
            "--disable-build-servers",
        ],
        Duration::from_secs(360),
    )?;
    build.execute("compile", compile)?;
    budget.check_active()?;
    for (path, sha) in locked {
        verify_file(&path, &sha)?;
    }
    ensure!(
        verify_assets(work)? == assets,
        "NuGet resolution changed during build"
    );
    Ok(assets)
}

/// Only the owning browser invocation can supply this checked directory and SDK.
pub(in crate::verify) struct Managed {
    work: PathBuf,
    sdk: Sdk,
    manifest_sha256: String,
}

impl Managed {
    fn manifest(&self) -> PathBuf {
        self.work.join("reference-manifest.json")
    }

    pub(in crate::verify) fn verify(&self) -> AnyhowResult<()> {
        let path = self.manifest();
        verify_file(&path, &self.manifest_sha256)?;
        verify_file(&self.sdk.binary, &self.sdk.host_sha256)?;
        let record: Value = read_json(&path)?;
        let dir = self.work.join("artifacts");
        let files = members(&dir)?;
        let (rid, archive) = sdk_pin(Target::host()?);
        ensure!(
            files.keys().cloned().collect::<BTreeSet<_>>() == expected_members()
                && files
                    .get("UPSTREAM-LICENSE")
                    .is_some_and(|sha| sha == LICENSE)
                && record["qualified"]["directory"] == json!(dir)
                && record["qualified"]["files"] == json!(files)
                && record["qualified"]["cohort"] == cohort(&files)?
                && record["toolchain"]["dotnet"] == json!(self.sdk.binary)
                && record["toolchain"]["sha256"] == self.sdk.host_sha256
                && record["toolchain"]["version"] == SDK
                && record["toolchain"]["rid"] == rid
                && record["toolchain"]["archive_sha512"] == archive
                && record["source"]["commit"] == MANAGED.commit
                && record["source"]["program_sha256"] == PROGRAM
                && record["source"]["qualification_sha256"] == SPEC
                && record["source"]["patch_sha256"] == PATCH,
            "Mismatched managed reference or toolchain"
        );
        check_projects(&read_json(&dir.join("TemplatePeer.deps.json"))?, true)?;
        verify_file(&path, &self.manifest_sha256)
    }

    pub(in crate::verify) fn receipt(&self) -> AnyhowResult<Value> {
        self.verify()?;
        let manifest: Value = read_json(&self.manifest())?;
        Ok(
            json!({"manifest_sha256":self.manifest_sha256,"source":manifest["source"],
            "toolchain":manifest["toolchain"],"files":manifest["qualified"]["files"]}),
        )
    }

    pub(in crate::verify) fn bind(&self, command: &mut Command) -> AnyhowResult<()> {
        self.verify()?;
        command
            .env("NG_EIP_LOGIX_REFERENCE_MANIFEST", self.manifest())
            .env("NG_EIP_LOGIX_REFERENCE_SHA256", &self.manifest_sha256);
        Ok(())
    }
}

pub(in crate::verify) fn prepare(
    root: &Path,
    work: &Path,
    run: &RunContext,
) -> AnyhowResult<Managed> {
    let fixture = root.join(FIXTURES).join("logix-reference");
    let spec = Spec::open(&fixture)?;
    let mut build = Build::new(work, run)?;
    let archive = build.fetch(MANAGED)?;
    spec.verify_sources(archive.original(), false)?;
    let source = work.join("source");
    archive.stage(&source)?;
    spec.verify_sources(&source, false)?;
    build.apply(&source, &fixture.join("qualification.patch"), PATCH)?;
    spec.verify_sources(&source, true)?;
    let sdk = Sdk::acquire(&mut build)?;
    let host = work.join("host");
    fs::create_dir(&host)?;
    copy_file(&fixture.join("Program.cs"), &host.join("Program.cs"), false)?;
    fs::write(host.join("TemplatePeer.csproj"), HOST_PROJECT)?;
    fs::write(work.join("NuGet.Config"), NO_FEEDS)?;
    let assets = restore(work, &sdk, &mut build)?;
    ensure!(
        fs::read_to_string(host.join("TemplatePeer.csproj"))? == HOST_PROJECT
            && fs::read_to_string(work.join("NuGet.Config"))? == NO_FEEDS,
        "Changed restore or host project"
    );
    verify_file(&host.join("Program.cs"), PROGRAM)?;
    let output = work.join("artifacts");
    fs::create_dir(&output)?;
    let compiled = host.join("bin/Release/net8.0");
    let mut expected = expected_members();
    expected.remove("UPSTREAM-LICENSE");
    let observed = members(&compiled)?;
    ensure!(
        observed.keys().cloned().collect::<BTreeSet<_>>() == expected,
        "Unexpected managed outputs: {:?}",
        observed.keys()
    );
    for (file, sha) in observed {
        ensure!(
            copy_file(
                &compiled.join(&file),
                &output.join(&file),
                file == "TemplatePeer"
            )? == sha,
            "Replaced managed build member"
        );
    }
    copy_file(
        &fixture.join("UPSTREAM-LICENSE"),
        &output.join("UPSTREAM-LICENSE"),
        false,
    )?;
    let files = members(&output)?;
    let fingerprint = cohort(&files)?;
    spec.verify_sources(&source, true)?;
    spec.verify_sources(archive.original(), false)?;
    archive.recheck(&mut build)?;
    Spec::open(&fixture)?;
    let manifest = work.join("reference-manifest.json");
    let (rid, sdk_hash) = sdk_pin(Target::host()?);
    receipts::terminal(
        &manifest,
        &json!({
            "qualified":{"directory":output,"files":files,"cohort":fingerprint},
            "toolchain":{"dotnet":sdk.binary,"sha256":sdk.host_sha256,"version":SDK,"rid":rid,"archive_sha512":sdk_hash},
            "source":{"commit":archive.pin.commit,"archive_sha256":archive.sha256,"program_sha256":PROGRAM,
                "qualification_sha256":SPEC,"patch_sha256":PATCH,"files":spec.files,"projects_sha256":digest(&host.join("TemplatePeer.csproj"))?,
                "restore_configuration_sha256":digest(&work.join("NuGet.Config"))?,"restore_assets_sha256":assets},
            "scope":spec.scope,"authority":spec.authority,"steps":build.steps
        }),
    )?;
    let result = Managed {
        work: work.to_owned(),
        sdk,
        manifest_sha256: digest(&manifest)?,
    };
    result.verify()?;
    Ok(result)
}

#[cfg(test)]
#[path = "../../../../tests/unit/logix_reference.rs"]
mod tests;
