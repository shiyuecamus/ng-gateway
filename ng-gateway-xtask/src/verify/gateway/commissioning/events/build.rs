//! Compile a pinned independent implementation in a disposable owner directory.
use super::{Family, REGISTRY_DIR};
use crate::{
    package::MacroPrefix,
    verify::{
        abi::digest,
        evidence::{bounded_bytes, regular_digest},
        execution::{CommandSpec, RunContext},
        iec61850,
        peers::source::{verify_file, Build, Pin},
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    fs,
    path::{Path, PathBuf},
    str,
    time::Duration,
};

const OPEN62541: Pin = Pin {
    repository: "https://github.com/open62541/open62541.git",
    commit: "0efcedd79fde32de822acac48d1fc38007cea9ea",
};

// The original fixture and workload stay byte-identical. The new source is
// derived in an empty private directory. Never patch the reference library.
const SAMPLING_PATCH: &str = "19f447fe68e0f475fee633f883145998b6c988bf04ea87eb475921e819dc0475";
const TIMED_STATION: &str = "e798fc72592ef40717ea7554d2d5549c3f702802a031c1f1ee0a02a428a923dd";

// The model, report membership and reference source remain unmodified.
const REPORT_PATCH: &str = "94bad1e84f6f93ffe25fa0ce98c3ed2844cdeda80ddd037050df8acf5b155f88";
const TIMED_REPORTS: &str = "25874aadaae4cbc11d08519702e84440bf0c8902bcabe371854ce971039d737d";
// Independent follow-up to the original timed station. An update schedules a
// report tick. Do not insert an optional socket wait ahead of already queued work.
const DISPATCH_PATCH: &str = "7fce97d257a6bda90c1df1cded84cb544454a7c9c252bb0c796f4ba5143a8e83";
const REPORT_STATION: &str = "6c8f78d340d8204b0aa2fa6501b61b7c845909134d238f8f1ed6430796ae5907";
// Only the private publisher's control pipe may interrupt its idle socket wait.
const WAKE_PATCH: &str = "b5919f4d73dcfdb6390925d517f0d54e168339de5ec8ba5b763c8ad8fccff3be";
const NOTIFIED_STATION: &str = "5811959161ff77c4e727872b95f10a8c7a06c091b5cc4b04e2b9a479e5ba0ed4";

pub(super) struct Issuer {
    pub image: PathBuf,
    pub sha256: String,
    pub proof: Value,
}

impl Issuer {
    pub fn build(
        run: &RunContext,
        root: &Path,
        work: &Path,
        family: Family,
        checkout: Option<&Path>,
    ) -> AnyhowResult<Self> {
        let origin = work.join("independent");
        fs::create_dir(&origin)?;
        let mut builder = Build::new(&origin, run)?;
        let (pin, notice, license, fixture) = match family {
            Family::Opcua => (
                OPEN62541,
                "LICENSE",
                "fab3dd6bdab226f1c08630b1dd917e11fcb4ec5e1e020e2c16f83a0a13863e85",
                "subscription.c",
            ),
            Family::Iec61850 => (
                iec61850::UPSTREAM,
                "COPYING",
                "8ceb4b9ee5adedde47b31e975c1d90c73ad27b6b165a1dcd80c7c545eb65b903",
                "reports.c",
            ),
        };
        let script = root.join(REGISTRY_DIR).join(fixture);
        let fixture_sha = regular_digest(&script, 65536)?;
        let (delta, approved, timed) = match family {
            Family::Opcua => ("sampling.patch", SAMPLING_PATCH, TIMED_STATION),
            Family::Iec61850 => ("report-cost.patch", REPORT_PATCH, TIMED_REPORTS),
        };
        let folder = origin.join("publisher");
        fs::create_dir(&folder)?;
        let patch = root.join(REGISTRY_DIR).join(delta);
        let input = folder.join(fixture);
        fs::copy(&script, &input)?;
        builder.apply(&folder, &patch, approved)?;
        verify_file(&input, timed)?;
        let dispatch = root.join(REGISTRY_DIR).join("report-dispatch.patch");
        let wake = root.join(REGISTRY_DIR).join("report-wake.patch");
        let derived = match family {
            Family::Opcua => timed,
            Family::Iec61850 => {
                builder.apply(&folder, &dispatch, DISPATCH_PATCH)?;
                verify_file(&input, REPORT_STATION)?;
                builder.apply(&folder, &wake, WAKE_PATCH)?;
                verify_file(&input, NOTIFIED_STATION)?;
                NOTIFIED_STATION
            }
        };
        let stimulus = match family {
            Family::Opcua => json!({"patch_sha256":approved,"source_sha256":derived,
                "period_ns":100_000_000,"station_slots_ms":[55,65,75,85,95,5,15,25,35,45],
                "full_change_phase_ns":0,"slot_half_width_ns":5_000_000}),
            Family::Iec61850 => json!({"patch_sha256":approved,"source_sha256":derived,
                "timed_source_sha256":timed, "dispatch_patch_sha256":DISPATCH_PATCH,
                "dispatch_source_sha256":REPORT_STATION,"command_wake_sha256":WAKE_PATCH,
                "cost":"per-publisher process CPU clock and resource counters, no time subtracted",
                "library_build":"release_full_lto"}),
        };
        let archive = match checkout {
            None => builder.fetch(pin)?,
            Some(original) => builder.archive(&original.canonicalize()?, pin)?,
        };
        // open62541 populates BuildNumber using __DATE__ and __TIME__.
        // Scope the reproducible build epoch to the compiler processes only.
        let stamp = builder.git(
            archive.original(),
            "log",
            &["-1", "--format=%ct", pin.commit],
        )?;
        let raw_epoch = bounded_bytes(&stamp, 32)?;
        let epoch = str::from_utf8(&raw_epoch)?.trim().parse::<u64>()?;
        ensure!(
            epoch > 0 && raw_epoch == format!("{epoch}\n").as_bytes(),
            "Unbound upstream commit time"
        );
        let prefix = MacroPrefix::try_from(origin.as_path())?;
        let source = origin.join("original");
        archive.stage(&source)?;
        ensure!(
            regular_digest(&source.join(notice), 1024 * 1024)? == license,
            "Unexpected C reference license"
        );
        let base = origin.join("install");
        let mut options = CommandSpec::tool("cmake", &origin, Duration::from_secs(180))?;
        let config = options
            .command()
            .args([
                "-S",
                "original",
                "-B",
                "compiled",
                "-DCMAKE_BUILD_TYPE=Release",
                "-DCMAKE_INSTALL_LIBDIR=lib",
            ])
            .arg(format!("-DCMAKE_INSTALL_PREFIX={}", base.display()))
            .arg(prefix.cmake());
        let target = match family {
            Family::Opcua => {
                config.args([
                    "-DUA_LOGLEVEL=400",
                    "-DUA_ENABLE_SUBSCRIPTIONS=ON",
                    "-DUA_ENABLE_DISCOVERY_MULTICAST=OFF",
                    "-DUA_NAMESPACE_ZERO=REDUCED",
                    "-DBUILD_SHARED_LIBS=OFF",
                    "-DUA_BUILD_EXAMPLES=OFF",
                    "-DUA_ENABLE_PUBSUB=OFF",
                ]);
                "open62541"
            }
            Family::Iec61850 => {
                // Full LTO lets the compiler inline the cross-object accesses used
                // in the unmodified upstream report membership traversal.
                config.args([
                    "-DBUILD_EXAMPLES=OFF",
                    "-DCONFIG_MMS_THREADLESS_STACK=ON",
                    "-DCMAKE_C_FLAGS_RELEASE=-O3 -DNDEBUG -flto",
                ]);
                "iec61850"
            }
        };
        builder.execute("configure-events", options)?;
        let mut build = CommandSpec::tool("cmake", &origin, Duration::from_secs(600))?;
        build
            .command()
            .env("SOURCE_DATE_EPOCH", epoch.to_string())
            .args(["--build", "compiled", "--target", target, "--parallel", "2"]);
        builder.execute("compile-issuer-lib", build)?;
        let installed: &[&str] = match family {
            Family::Opcua => &["--install", "compiled"],
            Family::Iec61850 => &["--install", "compiled", "--component", "Development"],
        };
        builder.tool(
            &origin,
            "install-issuer-headers",
            "cmake",
            installed,
            Duration::from_secs(90),
        )?;
        let (headers, libraries) = match family {
            Family::Opcua => (base.join("include"), vec![base.join("lib/libopen62541.a")]),
            Family::Iec61850 => (
                base.join("include/libiec61850"),
                vec![
                    origin.join("compiled/src/libiec61850.a"),
                    origin.join("compiled/hal/libhal.a"),
                ],
            ),
        };
        let before = libraries
            .iter()
            .map(|path| regular_digest(path, 128 * 1024 * 1024))
            .collect::<AnyhowResult<Vec<_>>>()?;
        let mut cc = CommandSpec::tool("cc", &origin, Duration::from_secs(90))?;
        let image = origin.join("event-issuer");
        if family == Family::Iec61850 {
            cc.command().arg("-flto");
        }
        cc.command()
            .env("SOURCE_DATE_EPOCH", epoch.to_string())
            .arg(prefix.compiler())
            .args([
                "-std=gnu11",
                "-O2",
                "-Wall",
                "-Wextra",
                "-Werror",
                "-isystem",
            ])
            .arg(&headers)
            .arg(&input)
            .args(&libraries)
            .args(["-lm", "-lpthread", "-o"])
            .arg(&image);
        builder.execute("link-event-issuer", cc)?;
        archive.recheck(&mut builder)?;
        verify_file(&patch, approved)?;
        if family == Family::Iec61850 {
            verify_file(&dispatch, DISPATCH_PATCH)?;
            verify_file(&wake, WAKE_PATCH)?;
        }
        verify_file(&input, derived)?;
        ensure!(
            digest(&script)? == fixture_sha && headers.canonicalize()? == headers,
            "Event source or header directory replaced"
        );
        for (file, sha) in libraries.iter().zip(&before) {
            ensure!(digest(file)? == *sha, "Event library was replaced");
        }
        let sha256 = regular_digest(&image, 64 * 1024 * 1024)?;
        let proof = json!({"repository":pin,"archive_sha256":archive.sha256,"license_sha256":license,
            "fixture":fixture,"fixture_sha256":fixture_sha,"stimulus":stimulus,
            "linked":before,"image_sha256":sha256, "source_date_epoch":epoch, "cmake_source_mapping":prefix.cmake(),
            "steps":builder.steps});
        Ok(Self {
            image,
            sha256,
            proof,
        })
    }

    pub fn install(&self, dir: &Path) -> AnyhowResult<()> {
        let destination = dir.join("event-issuer");
        fs::copy(&self.image, &destination).context("Install local reference station")?;
        ensure!(
            digest(&destination)? == self.sha256 && digest(&self.image)? == self.sha256,
            "Replaced independent event station"
        );
        Ok(())
    }
}
