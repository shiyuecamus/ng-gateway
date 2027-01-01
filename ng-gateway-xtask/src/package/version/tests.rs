//! Exercise a real workspace version bump without building or publishing a product.
use super::{sdk_version, GatewayVersion, Target};
use crate::workspace_root;
use anyhow::Context;
use semver::Version;
use std::{fs, process::Command};
use toml_edit::DocumentMut;

#[test]
fn only_numeric_prerelease_segments_preserve_the_order_on_all_package_managers(
) -> anyhow::Result<()> {
    let older = Version::parse("0.4.0-rc10")?;
    let newer = Version::parse("0.4.0-rc2")?;
    assert!(older < newer);
    for invalid in [
        "0.4.0-rc10",
        "0.4.0-rc2",
        "0.4.0-rc.1a",
        "0.4.0-RC.1",
        "0.4.0-dev.3",
        "0.4.0-beta",
        "0.4.0-rc.1.2",
        "0.4.0-rc.999999999999999999999",
        "0.4.0-boot",
    ] {
        assert!(
            invalid.parse::<GatewayVersion>().is_err(),
            "Ambiguous distribution {invalid}"
        );
    }
    let mut history = String::new();
    for text in [
        "0.4.0-alpha.0",
        "0.4.0-alpha.2",
        "0.4.0-alpha.10",
        "0.4.0-beta.1",
        "0.4.0-rc.1",
        "0.4.0",
    ] {
        let version = text.parse::<GatewayVersion>()?;
        version.accepts_release(&format!("v{text}"), &history)?;
        history.push_str(&format!("v{text}\n"));
    }
    Ok(())
}

#[test]
fn release_tags_and_package_channels_preserve_prerelease_order() -> anyhow::Result<()> {
    let revisions = [
        ("0.3.0", "0.3.0"),
        ("0.4.0-rc.2", "0.4.0~rc.2"),
        ("0.4.0-rc.10", "0.4.0~rc.10"),
        ("0.4.0", "0.4.0"),
        ("0.4.1", "0.4.1"),
    ];
    let mut history = String::new();
    for (edition, linux) in revisions {
        let product = edition.parse::<GatewayVersion>()?;
        let next = format!("v{edition}");
        product.accepts_release(&next, &history)?;
        assert!(product.accepts_release(edition, &history).is_err());
        assert!(product
            .accepts_release(&format!("v{next}"), &history)
            .is_err());
        assert_eq!(product.linux(), linux);
        for target in Target::ALL {
            let result = product.distribution(Some(target));
            assert_eq!(result.git_tag, next);
            let platform = result.target.context("Missing platform projection")?;
            match target {
                Target::LinuxArm => {
                    assert_eq!(
                        platform.deb.context("No DEB")?,
                        format!("ng-gateway_{linux}_arm64.deb")
                    );
                    assert_eq!(
                        platform.rpm.context("No RPM")?,
                        format!("ng-gateway-{linux}-1.aarch64.rpm")
                    );
                    assert!(platform.homebrew.is_none());
                }
                Target::LinuxIntel => assert_eq!(
                    platform.deb.context("No DEB")?,
                    format!("ng-gateway_{linux}_amd64.deb")
                ),
                Target::MacArm => assert_eq!(
                    platform.homebrew.context("No Darwin archive")?,
                    format!("ng-gateway-{edition}-darwin-arm64.tar.gz")
                ),
                Target::MacIntel => assert_eq!(
                    platform.homebrew.context("No Darwin archive")?,
                    format!("ng-gateway-{edition}-darwin-amd64.tar.gz")
                ),
            }
        }
        history.push_str(&next);
        history.push('\n');
    }
    for input in [
        "v1.2.3",
        "latest",
        "0.1.0+rebuilt",
        "3.1.0-rc-1",
        "20261214",
        "0.4.0-rc.01",
        "",
    ] {
        assert!(input.parse::<GatewayVersion>().is_err(), "{input}");
    }
    let rollback = "0.4.0-rc.2".parse::<GatewayVersion>()?;
    assert!(rollback.accepts_release("v0.4.0-rc.2", &history).is_err());
    assert!("0.0.0-boot".parse::<GatewayVersion>().is_err());
    Ok(())
}

#[test]
fn the_actual_runtime_declaration_allows_product_upgrades() -> anyhow::Result<()> {
    let root = workspace_root()?;
    let workspace = fs::read_to_string(root.join("Cargo.toml"))?.parse::<DocumentMut>()?;
    let runtime = &workspace["workspace"]["dependencies"]["ng-gateway-runtime"];
    assert_eq!(runtime["path"].as_str(), Some("./ng-gateway-runtime"));
    assert!(
        runtime.get("version").is_none(),
        "Internal dependency would reject later releases"
    );
    let sandbox = tempfile::tempdir()?;
    let dir = sandbox.path().canonicalize()?;
    for name in ["ng-gateway-runtime", "ng-gateway-bin"] {
        let file = dir.join(name);
        fs::create_dir_all(file.join("src"))?;
        let (source, dependencies) = if name == "ng-gateway-bin" {
            (
                "main.rs",
                "[dependencies]\nng-gateway-runtime.workspace = true",
            )
        } else {
            ("lib.rs", "")
        };
        fs::write(file.join("src").join(source), "pub fn main() {}\n")?;
        fs::write(file.join("Cargo.toml"),format!("[package]\nname = \"{name}\"\nversion.workspace = true\nedition = \"2021\"\n{dependencies}\n"))?;
    }
    let chart = dir.join("deploy/helm/ng-gateway");
    fs::create_dir_all(&chart)?;
    let chart = chart.join("Chart.yaml");
    for version in ["0.4.0-rc.2", "0.4.0", "1.2.3"] {
        let mut manifest=format!("[workspace]\nmembers = [\"ng-gateway-bin\", \"ng-gateway-runtime\"]\nresolver = \"2\"\n[workspace.package]\nversion = \"{version}\"\n").parse::<DocumentMut>()?;
        manifest["workspace"]["dependencies"]["ng-gateway-runtime"] = runtime.clone();
        fs::write(dir.join("Cargo.toml"), manifest.to_string())?;
        assert!(Command::new("cargo")
            .current_dir(&dir)
            .args(["generate-lockfile", "--offline"])
            .status()?
            .success());
        fs::write(&chart, format!("appVersion: '{version}'\n"))?;
        let original = fs::read(dir.join("Cargo.lock"))?;
        assert_eq!(GatewayVersion::resolve(&dir)?.to_string(), version);
        assert_eq!(original, fs::read(dir.join("Cargo.lock"))?);
    }
    fs::write(&chart, "appVersion: '1.2.4'\n")?;
    assert!(GatewayVersion::resolve(&dir).is_err());
    fs::write(&chart, "appVersion: '1.2.3'\n")?;
    let manifest = dir.join("ng-gateway-bin/Cargo.toml");
    fs::write(
        &manifest,
        fs::read_to_string(&manifest)?.replace("version.workspace = true", "version = \"1.2.3\""),
    )?;
    assert!(GatewayVersion::resolve(&dir).is_err());
    Ok(())
}

#[test]
fn sdk_requires_one_wire_version_across_the_release() -> anyhow::Result<()> {
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    for release in ["0.7.0", "0.7.0-rc.1", "65536.1.0"] {
        for name in [
            "ng-gateway-sdk",
            "ng-gateway-error",
            "ng-gateway-models",
            "ng-gateway-plugin-wire",
        ] {
            fs::create_dir_all(root.join(name))?;
            fs::write(
                root.join(name).join("Cargo.toml"),
                format!("[package]\nname = '{name}'\nversion = '{release}'\n"),
            )?;
        }
        if release == "0.7.0" {
            assert_eq!(sdk_version(&root)?, Version::parse(release)?);
            fs::write(
                root.join("ng-gateway-error/Cargo.toml"),
                "[package]\nname = 'ng-gateway-error'\nversion = '0.7.1'\n",
            )?;
            assert!(sdk_version(&root).is_err());
        } else {
            assert!(sdk_version(&root).is_err());
        }
    }
    Ok(())
}
