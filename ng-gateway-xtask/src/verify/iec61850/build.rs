//! Compile the fixed C reference and the application models in isolated trees.
use super::{Window, CONTROL, ENGINEERING, FIXTURES, MMS, UPSTREAM};
use crate::{
    package::native::{ImageKind, Target},
    verify::{
        abi::digest,
        evidence::read_json,
        execution::{CommandSpec, RunContext},
        peers::source::{verify_file, Build, GitArchive},
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs::{self, File, Permissions},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    time::Duration,
};

const CALLING: &str = "CONFIG_DEFAULT_MAX_SERV_OUTSTANDING_CALLING";
pub(super) const DEFAULT: u8 = 5;
const HEADER: &str = "config/stack_config.h";
const MODELS: [(&str, &str); 2] = [
    (
        "server_example_simple",
        "f5eddb7da53c0a9788589dff13cddc945f1ac832f07b888ceffe316a1f45901e",
    ),
    (
        "server_example_control",
        "93ead66c3a94205e53379d494cb3ff557f51e2c5c7f2d7bdadf1feac31bd9893",
    ),
];

fn definitions<'a>(text: &'a str, name: &str) -> Vec<&'a str> {
    text.lines()
        .filter(|line| {
            line.trim_start()
                .strip_prefix('#')
                .is_some_and(|directive| {
                    let mut parts = directive.split_ascii_whitespace();
                    matches!(parts.next(), Some("define" | "undef")) && parts.next() == Some(name)
                })
        })
        .collect()
}

fn select_window(text: &str, window: Option<Window>) -> AnyhowResult<String> {
    let original = format!("#define {CALLING} {DEFAULT}");
    ensure!(
        definitions(text, CALLING) == [original.as_str()],
        "Missing, duplicated or non-default reference calling window"
    );
    let requested = window.map_or(DEFAULT, Window::size);
    let selected = format!("#define {CALLING} {requested}");
    let changed = text.replacen(&original, &selected, 1);
    ensure!(
        definitions(&changed, CALLING) == [selected.as_str()],
        "Ambiguous calling window definition"
    );
    Ok(changed)
}

fn checked_header(path: &Path, text: &str) -> AnyhowResult<String> {
    ensure!(
        path.is_file() && path.canonicalize()? == path && fs::read_to_string(path)? == text,
        "CMake regenerated the reference window or changed another setting"
    );
    digest(path)
}

/// A codemodel reply is a filename, not an arbitrary path or a command string.
fn reply(dir: &Path, record: &Value) -> AnyhowResult<Value> {
    let name = record["jsonFile"].as_str().context("No CMake reply file")?;
    ensure!(
        name.ends_with(".json") && !name.contains(['/', '\\']) && !name.starts_with('.'),
        "Invalid CMake reply"
    );
    let path = dir.join(name);
    ensure!(
        path.is_file() && path.canonicalize()? == path,
        "Redirected CMake reply"
    );
    read_json(&path)
}

fn includes(tree: &Path, build: &Path, example: &str) -> AnyhowResult<Vec<PathBuf>> {
    let dir = build.join(".cmake/api/v1/reply");
    let mut indices = fs::read_dir(&dir)?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|entry| entry.file_name().as_encoded_bytes().starts_with(b"index-"));
    let index = indices.next().context("No CMake codemodel index")?.path();
    ensure!(
        indices.next().is_none() && index.canonicalize()? == index,
        "Stale CMake index"
    );
    let index: Value = read_json(&index)?;
    let model = reply(&dir, &index["reply"]["codemodel-v2"])?;
    ensure!(
        model["kind"] == "codemodel"
            && model["version"]["major"] == 2
            && model["paths"]["build"] == json!(build)
            && model["paths"]["source"] == json!(tree),
        "Different reference build"
    );
    let [configuration] = model["configurations"]
        .as_array()
        .context("No CMake configuration")?
        .as_slice()
    else {
        anyhow::bail!("Ambiguous CMake configuration")
    };
    let mut targets = configuration["targets"]
        .as_array()
        .context("No CMake targets")?
        .iter()
        .filter(|t| t["name"] == example);
    let target = reply(&dir, targets.next().context("Missing model target")?)?;
    ensure!(
        targets.next().is_none() && target["name"] == example && target["type"] == "EXECUTABLE",
        "Unexpected model target"
    );
    let [group] = target["compileGroups"]
        .as_array()
        .context("Missing C flags")?
        .as_slice()
    else {
        anyhow::bail!("Ambiguous model flags")
    };
    ensure!(group["language"] == "C", "Non-C model build");
    let mut result = Vec::new();
    for include in group["includes"]
        .as_array()
        .context("No independent model includes")?
    {
        let path = PathBuf::from(include["path"].as_str().context("Invalid include")?);
        ensure!(
            path.starts_with(tree) || path.starts_with(build),
            "External C include directory"
        );
        if !path.try_exists()? {
            // The upstream CMakeLists also declares this absent pre-move HAL location.
            ensure!(
                path == tree.join("src/hal/inc"),
                "Missing reference include {}",
                path.display()
            );
            continue;
        }
        let path = path.canonicalize()?;
        ensure!(
            path.is_dir() && (path.starts_with(tree) || path.starts_with(build)),
            "Redirected reference include"
        );
        if !result.contains(&path) {
            result.push(path);
        }
    }
    ensure!(
        result.contains(&build.join("config"))
            && result.contains(&tree.join("hal/inc"))
            && result.contains(&tree.join("examples").join(example)),
        "Incomplete reference include directories"
    );
    Ok(result)
}

#[derive(Clone, Copy)]
pub(super) enum Application {
    Mms,
    Control,
    Engineering,
    Goose,
}

impl Application {
    pub(super) fn source(self) -> &'static str {
        match self {
            Self::Mms => "mms_peer_driver.c",
            Self::Control => "control_peer_driver.c",
            Self::Engineering => "engineering_peer_driver.c",
            Self::Goose => "goose_engineering_peer.c",
        }
    }
    pub(super) fn file(self) -> &'static str {
        match self {
            Self::Mms => MMS,
            Self::Control => CONTROL,
            Self::Engineering => ENGINEERING,
            Self::Goose => "goose_engineering_peer",
        }
    }
}

pub(super) struct Images {
    base: PathBuf,
    pub(super) window: Option<Window>,
    pub(super) hashes: BTreeMap<String, String>,
    pub(super) proof: Value,
}

impl Images {
    pub(super) fn prepared(
        refs: &crate::verify::peers::prepare::References,
        archive: &GitArchive,
    ) -> AnyhowResult<Self> {
        let role = crate::verify::peers::prepare::Protocol::Iec61850;
        let mut record = refs.receipt(role)?;
        let proof = record["build"].take();
        ensure!(
            proof["commit"] == UPSTREAM.commit
                && proof["source_archive_sha256"] == archive.sha256
                && proof["window"] == DEFAULT
                && proof["tls"].is_null(),
            "Different collection MMS source"
        );
        let base = refs
            .file(role, MMS)?
            .parent()
            .context("Missing application directory")?
            .to_owned();
        let mut hashes = BTreeMap::new();
        for app in [
            Application::Mms,
            Application::Control,
            Application::Engineering,
            Application::Goose,
        ] {
            let file = refs.file(role, app.file())?;
            let sha = digest(&file)?;
            ensure!(
                proof["programs"][app.file()] == sha
                    && proof["fixtures"][app.source()]
                        == record["programs"][app.file()]["fixture_sha256"],
                "Different MMS or application build"
            );
            hashes.insert(app.file().to_owned(), sha);
        }
        Ok(Self {
            base,
            window: None,
            hashes,
            proof,
        })
    }

    pub(super) fn select(&self, app: Application) -> AnyhowResult<PathBuf> {
        let path = self.base.join(app.file());
        let expected = self
            .hashes
            .get(app.file())
            .context("Wrong reference build or window")?;
        verify_file(&path, expected)?;
        ensure!(
            path.metadata()?.permissions().mode() & 0o111 != 0,
            "Non-executable IEC peer"
        );
        Ok(path)
    }
}

fn inputs(tree: &Path) -> AnyhowResult<()> {
    for (example, sha) in MODELS {
        verify_file(
            &tree.join("examples").join(example).join("static_model.c"),
            sha,
        )?;
    }
    verify_file(
        &tree.join("config/stack_config.h.cmake"),
        "9e556c8c879e06602c389cc4e8cfd6b3b347645d82f28943696f6cb0d5216b88",
    )?;
    verify_file(
        &tree.join("COPYING"),
        "8ceb4b9ee5adedde47b31e975c1d90c73ad27b6b165a1dcd80c7c545eb65b903",
    )
}

pub(super) enum Variant<'a> {
    Default,
    Restricted(Window),
    Tls(&'a GitArchive),
}

/// Every window has a fresh source extraction and a new binary/config directory.
pub(super) fn compile(
    root: &Path,
    base: &Path,
    source: &GitArchive,
    variant: Variant<'_>,
    run: &RunContext,
) -> AnyhowResult<Images> {
    let window = match variant {
        Variant::Restricted(w) => Some(w),
        _ => None,
    };
    ensure!(
        source.pin.commit == UPSTREAM.commit,
        "Unregistered IEC source"
    );
    let mut build = Build::new(base, run)?;
    let tree = base.join("source");
    source.stage(&tree)?;
    inputs(&tree)?;
    let tls = if let Variant::Tls(archive) = variant {
        ensure!(
            archive.pin.commit == super::MBED_TLS.commit,
            "Different TLS provider"
        );
        let destination = tree.join("third_party/mbedtls/mbedtls-3.6.0");
        archive.stage(&destination)?;
        verify_file(&destination.join("LICENSE"), super::MBED_LICENSE)?;
        let version = fs::read_to_string(destination.join("include/mbedtls/build_info.h"))?;
        ensure!(
            version.lines().any(|s| s.split_whitespace().eq([
                "#define",
                "MBEDTLS_VERSION_STRING",
                "\"3.6.0\""
            ])),
            "Wrong independent Mbed TLS branch"
        );
        Some(json!({"source":archive.pin,"archive_sha256":archive.sha256,
            "license_sha256":super::MBED_LICENSE,"version":"3.6.0"}))
    } else {
        None
    };
    let binary = base.join("build");
    let query = binary.join(".cmake/api/v1/query");
    fs::create_dir_all(&query)?;
    File::create_new(query.join("codemodel-v2"))?;
    build.tool(
        base,
        "configure",
        "cmake",
        &[
            "-G",
            "Unix Makefiles",
            "-S",
            "source",
            "-B",
            "build",
            "-DBUILD_EXAMPLES=ON",
            "-DCONFIG_INCLUDE_GOOSE_SUPPORT=OFF",
            "-DCONFIG_IEC61850_L2_GOOSE=OFF",
            "-DCONFIG_IEC61850_L2_SMV=OFF",
            "-DCONFIG_IEC61850_R_GOOSE=OFF",
            "-DCONFIG_IEC61850_R_SMV=OFF",
            "-DCONFIG_MMS_RAW_MESSAGE_LOGGING=ON",
            "-DCMAKE_POLICY_VERSION_MINIMUM=3.5",
        ],
        Duration::from_secs(60),
    )?;
    let header = binary.join(HEADER);
    let text = fs::read_to_string(&header)?;
    let selected = select_window(&text, window)?;
    if window.is_some() {
        fs::write(&header, &selected)?;
    }
    let config_sha = checked_header(&header, &selected)?;
    build.tool(
        base,
        "compile-library",
        "cmake",
        &[
            "--build",
            "build",
            "--target",
            "iec61850",
            "--parallel",
            "1",
        ],
        Duration::from_secs(120),
    )?;
    ensure!(
        checked_header(&header, &selected)? == config_sha,
        "Window header not preserved"
    );
    let main = binary.join("src/libiec61850.a");
    let hal = binary.join("hal/libhal.a");
    let library_sha = digest(&main)?;
    let hal_sha = digest(&hal)?;
    let mut hashes = BTreeMap::new();
    let mut fixtures = BTreeMap::new();
    let programs: &[Application] = if tls.is_some() {
        &[Application::Engineering]
    } else if window.is_some() {
        &[Application::Control]
    } else {
        &[
            Application::Mms,
            Application::Control,
            Application::Engineering,
            Application::Goose,
        ]
    };
    for &app in programs {
        let example = if matches!(app, Application::Mms) {
            MODELS[0].0
        } else {
            MODELS[1].0
        };
        let c_source = root.join(FIXTURES).join(app.source());
        let original = digest(&c_source)?;
        let program = base.join(app.file());
        let mut cc = CommandSpec::tool("cc", base, Duration::from_secs(60))?;
        let options = cc
            .command()
            .args(["-std=c11", "-Wall", "-Wextra", "-Werror"]);
        if tls.is_some() {
            let flags = fs::read_to_string(binary.join("hal/CMakeFiles/hal.dir/flags.make"))?;
            ensure!(
                flags.contains("-DCONFIG_MMS_SUPPORT_TLS=1") && flags.contains("mbedtls-3.6.0"),
                "The independent HAL was not built with Mbed TLS 3.6.0"
            );
            options.args(["-DNG_REFERENCE_NATIVE_TLS=1", "-DCONFIG_MMS_SUPPORT_TLS=1"]);
        }
        for dir in includes(&tree, &binary, example)? {
            options.arg("-I").arg(dir);
        }
        options.arg(&c_source);
        if matches!(app, Application::Mms | Application::Control) {
            options.arg(tree.join("examples").join(example).join("static_model.c"));
        }
        options
            .arg(&main)
            .arg(&hal)
            .args(["-lpthread", "-lm", "-o"])
            .arg(&program);
        build.execute("compile-peer", cc)?;
        verify_file(&c_source, &original)?;
        Target::host()?.verify(&mut File::open(&program)?, ImageKind::Program)?;
        fs::set_permissions(&program, Permissions::from_mode(0o500))?;
        hashes.insert(app.file().to_owned(), digest(&program)?);
        fixtures.insert(app.source(), original);
    }
    verify_file(&main, &library_sha)?;
    verify_file(&hal, &hal_sha)?;
    ensure!(
        checked_header(&header, &selected)? == config_sha,
        "Changed peer header"
    );
    inputs(&tree)?;
    let proof = json!({"commit":source.pin.commit,"source_archive_sha256":source.sha256,
        "window":window.map_or(DEFAULT,Window::size),"header_sha256":config_sha,"library_sha256":library_sha,
        "hal_sha256":hal_sha,"tls":tls,"fixtures":fixtures,"programs":hashes,"steps":build.steps});
    Ok(Images {
        base: base.to_owned(),
        window,
        hashes,
        proof,
    })
}

#[cfg(test)]
mod tests {
    use super::{select_window, Window};
    use anyhow::Result as AnyhowResult;

    #[test]
    fn never_reuse_a_reduced_or_ambiguous_header() -> AnyhowResult<()> {
        let raw = "#define CONFIG_DEFAULT_MAX_SERV_OUTSTANDING_CALLING 5\n";
        let two = select_window(raw, Some(Window::Double))?;
        assert!(two.ends_with(" 2\n"));
        assert!(select_window(&two, Some(Window::Single)).is_err());
        assert!(select_window(&format!("{raw}{raw}"), Some(Window::Double)).is_err());
        assert!(select_window(&format!("// {raw}{raw}"), Some(Window::Double)).is_err());
        assert!(select_window(
            &format!("{raw}# undef CONFIG_DEFAULT_MAX_SERV_OUTSTANDING_CALLING\n"),
            None
        )
        .is_err());
        Ok(())
    }
}
