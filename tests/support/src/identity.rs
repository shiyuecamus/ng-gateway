use env::consts;
use ng_gateway_sdk::{
    ffi::abi::{NG_PLUGIN_NORTHWARD, NG_PLUGIN_SOUTHWARD},
    sdk::NATIVE_ABI_FINGERPRINT,
};
use std::{
    env,
    error::Error as StdError,
    fs,
    path::{Path, PathBuf},
    process::{self, Command},
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

/// A real native ABI fixture. An absent schema makes premature metadata queries abort.
pub struct IdentityFixture {
    root: PathBuf,
    library: PathBuf,
}

impl IdentityFixture {
    /// Build a distinct library for one role using the exact current ABI types.
    pub fn compile(
        kind: u32,
        expose_logging: bool,
        contract: &str,
        sdk: &str,
        build_id: Option<&str>,
        schemas: Option<&str>,
    ) -> Result<Self, Box<dyn StdError>> {
        if !matches!(kind, NG_PLUGIN_SOUTHWARD | NG_PLUGIN_NORTHWARD) {
            return Err("unknown identity fixture kind".into());
        }
        let id = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
        let root = env::temp_dir().join(format!("ng-plugin-identity-{}-{id}", process::id()));
        fs::create_dir(&root)?;
        let library = root.join(format!("identity.{}", consts::DLL_EXTENSION));
        let fixture = Self { root, library };
        let source_path = fixture.root.join("identity.rs");
        fs::write(
            &source_path,
            include_str!("identity/native_plugin_identity.rs"),
        )?;
        fs::write(
            fixture.root.join("abi.rs"),
            include_str!("../../../ng-gateway-sdk/src/ffi/abi.rs"),
        )?;
        fs::write(fixture.root.join("fingerprint.bin"), NATIVE_ABI_FINGERPRINT)?;
        let mut command = Command::new("rustc");
        command
            .args(["--edition=2021", "--crate-type=cdylib"])
            .arg(&source_path)
            .arg("-o")
            .arg(&fixture.library)
            .env("NG_FIXTURE_ID", id.to_string())
            .env("NG_FIXTURE_CONTRACT", contract)
            .env("NG_FIXTURE_SDK", sdk)
            .env_remove("NG_FIXTURE_BUILD_ID")
            .env_remove("NG_FIXTURE_SCHEMAS");
        if expose_logging {
            command.args(["--cfg", "fixture_logging"]);
        }
        if kind == NG_PLUGIN_NORTHWARD {
            command.args(["--cfg", "fixture_northward"]);
        }
        if let Some(value) = build_id {
            command.env("NG_FIXTURE_BUILD_ID", value);
        }
        if let Some(value) = schemas {
            command.env("NG_FIXTURE_SCHEMAS", value);
        }
        let output = command.output()?;
        if !output.status.success() {
            return Err(format!(
                "identity fixture failed to compile: {}",
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        Ok(fixture)
    }

    /// Borrow the generated native image path.
    pub fn path(&self) -> &Path {
        &self.library
    }
}

impl Drop for IdentityFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
