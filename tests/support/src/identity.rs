use std::{
    env, fs,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicU64, Ordering},
};

static NEXT_FIXTURE: AtomicU64 = AtomicU64::new(0);

/// A real shared library whose non-identity exports abort if the gate calls them.
pub struct IdentityFixture {
    root: PathBuf,
    library: PathBuf,
}

impl IdentityFixture {
    pub fn compile(
        contract: &str,
        sdk: &str,
        build_id: Option<&str>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let id = NEXT_FIXTURE.fetch_add(1, Ordering::Relaxed);
        let root = env::temp_dir().join(format!("ng-plugin-identity-{}-{id}", std::process::id()));
        fs::create_dir(&root)?;
        let library = root.join(format!("identity.{}", env::consts::DLL_EXTENSION));
        let fixture = Self { root, library };
        let mut source =
            format!("#[no_mangle] pub extern \"C\" fn fixture_instance() -> u64 {{ {id} }}\n");
        for prefix in ["ng_driver", "ng_plugin"] {
            source.push_str(&format!(
                "#[no_mangle] pub extern \"C\" fn {prefix}_boot_contract() -> *const u8 {{ {contract:?}.as_ptr() }}\n\
                 #[no_mangle] pub extern \"C\" fn {prefix}_sdk_version() -> *const u8 {{ {sdk:?}.as_ptr() }}\n",
                contract = format!("{contract}\0"),
                sdk = format!("{sdk}\0"),
            ));
            if let Some(build_id) = build_id {
                source.push_str(&format!(
                    "#[no_mangle] pub extern \"C\" fn {prefix}_build_id() -> *const u8 {{ {build_id:?}.as_ptr() }}\n",
                    build_id = format!("{build_id}\0"),
                ));
            }
            for suffix in [
                "type",
                "name",
                "description",
                "version",
                "metadata_json_ptr",
                "set_log_sink",
                "init_tracing",
            ] {
                source.push_str(&format!(
                    "#[no_mangle] pub extern \"C\" fn {prefix}_{suffix}() {{ std::process::abort() }}\n"
                ));
            }
        }
        let source_path = fixture.root.join("identity.rs");
        fs::write(&source_path, source)?;
        let output = Command::new("rustc")
            .args(["--edition=2021", "--crate-type=cdylib"])
            .arg(&source_path)
            .arg("-o")
            .arg(&fixture.library)
            .output()?;
        if !output.status.success() {
            return Err(format!(
                "identity fixture failed to compile: {}",
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        Ok(fixture)
    }

    pub fn path(&self) -> &Path {
        &self.library
    }
}

impl Drop for IdentityFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}
