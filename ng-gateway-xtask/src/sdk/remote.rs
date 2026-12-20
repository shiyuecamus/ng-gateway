//! Read-only anonymous verification of Cargo and Docker objects. The network peer accepts GET only.
use super::{
    compilation::checksum,
    contract::{SdkVersion, PACKAGES},
    oci::{
        self,
        descriptor::{Index, Manifest},
        sha,
    },
    record::{Documents, Selection},
};
use crate::{
    build_artifacts::is_sha256,
    package::native::Target,
    verify::{
        abi::digest,
        evidence::{decode, read_json},
        execution::RunContext,
        peer::Peer,
    },
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use semver::{BuildMetadata, Version};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};
use tar::{Builder, Header};
use tempfile::TempDir;

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Request<'a> {
    Index { name: &'a str },
    Crate { name: &'a str, version: &'a str },
    Manifest { reference: &'a str },
    Blob { digest: &'a str, size: u64 },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Response {
    status: u16,
    bytes: u64,
    sha256: String,
    #[serde(deserialize_with = "Option::deserialize")]
    docker_digest: Option<String>,
}

/// The download is private to one request. Do not attach a registry body to an error.
struct Body {
    path: PathBuf,
    response: Response,
    directory: TempDir,
}

impl Body {
    fn text(&self) -> AnyhowResult<String> {
        ensure!(
            self.response.bytes <= oci::DESCRIPTOR,
            "Oversized public SDK metadata"
        );
        let text = fs::read_to_string(&self.path)?;
        ensure!(
            checksum(&text) == self.response.sha256,
            "Registry response changed"
        );
        Ok(text)
    }

    fn exact(&self, id: &str, size: Option<u64>) -> AnyhowResult<()> {
        ensure!(
            self.response.status == 200
                && self.response.bytes > 0
                && self.response.sha256 == id
                && size.is_none_or(|n| n == self.response.bytes),
            "Different or missing registry content"
        );
        Ok(())
    }

    fn manifest(&self, identity: &str) -> AnyhowResult<String> {
        self.exact(sha(identity)?, None)?;
        ensure!(
            self.response.docker_digest.as_deref() == Some(identity),
            "Registry manifest header mismatch"
        );
        self.text()
    }
}

// The public index and error bodies can carry extensions. Every observed
// version must still describe a well-formed release, including non-selected rows.
#[derive(Deserialize)]
struct CrateEntry {
    name: String,
    vers: String,
    cksum: String,
    yanked: bool,
}

fn indexed(data: &str, name: &str, version: &str, expected: &str) -> AnyhowResult<bool> {
    let selected = Version::parse(version)?;
    ensure!(
        selected.build.is_empty() && is_sha256(expected),
        "Invalid selected SDK identity"
    );
    let mut versions = BTreeSet::new();
    let mut found = false;
    for line in data.lines() {
        let row: CrateEntry = decode(line.as_bytes())?;
        // Cargo requires version uniqueness even when build metadata differs.
        let mut release = Version::parse(&row.vers)?;
        release.build = BuildMetadata::EMPTY;
        let same = release == selected;
        ensure!(
            row.name == name && is_sha256(&row.cksum) && versions.insert(release),
            "Ambiguous Cargo registry entry for {name}"
        );
        if same {
            ensure!(
                row.vers == version && row.cksum == expected && !row.yanked,
                "Existing {name} {version} has another checksum or is yanked"
            );
            found = true;
        }
    }
    ensure!(!versions.is_empty(), "Empty public package index");
    Ok(found)
}

#[derive(Deserialize)]
struct RegistryFailure {
    errors: Vec<RegistryError>,
}
#[derive(Deserialize)]
struct RegistryError {
    code: String,
}

fn absent(text: &str) -> AnyhowResult<bool> {
    let reply: RegistryFailure = decode(text.as_bytes())?;
    Ok(matches!(reply.errors.as_slice(),[item] if item.code=="MANIFEST_UNKNOWN"))
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum State {
    Missing,
    Present,
    Pending,
}

pub(super) struct Remote<'a> {
    pub(super) work: &'a Path,
    pub(super) peer: &'a Peer,
    pub(super) run: &'a RunContext,
    pub(super) selected: &'a Selection,
    pub(super) version: &'a SdkVersion,
}

impl Remote<'_> {
    fn fetch(&self, request: Request<'_>) -> AnyhowResult<Body> {
        self.run.check_active()?;
        let directory = tempfile::tempdir_in(self.work)?;
        let cwd = directory.path();
        let mut get = self.peer.command(cwd, Duration::from_secs(300))?;
        get.command().arg("registry-fetch");
        get.limit_output(16384)?;
        let completed = get.run(
            self.run,
            &cwd.join("observe"),
            &serde_json::to_vec(&request)?,
        )?;
        completed
            .require_success()
            .context("Anonymous release read did not complete")?;
        let response: Response = read_json(
            &completed
                .log
                .context("Missing anonymous read receipt")?
                .path,
        )?;
        let path = cwd.join("body");
        ensure!(
            path.symlink_metadata()?.is_file()
                && path.canonicalize()? == path
                && path.metadata()?.len() == response.bytes
                && digest(&path)? == response.sha256,
            "Changed public response"
        );
        ensure!(
            matches!(response.status, 200 | 404),
            "Public registry returned HTTP {}",
            response.status
        );
        Ok(Body {
            path,
            response,
            directory,
        })
    }

    pub(super) fn package(&self, name: &str) -> AnyhowResult<State> {
        let version = self.version.as_str();
        let expected = self
            .selected
            .crates
            .get(name)
            .context("Unselected Cargo package")?;
        let index = self.fetch(Request::Index { name })?;
        if index.response.status == 404 || !indexed(&index.text()?, name, version, expected)? {
            return Ok(State::Missing);
        }
        let archive = self.fetch(Request::Crate { name, version })?;
        if archive.response.status == 404 {
            return Ok(State::Pending);
        }
        archive.exact(expected, None)?;
        Ok(State::Present)
    }

    pub(super) fn tag(&self) -> AnyhowResult<State> {
        let tag = format!("sdk-{}", self.version);
        let body = self.fetch(Request::Manifest { reference: &tag })?;
        if body.response.status == 404 {
            ensure!(
                absent(&body.text()?)?,
                "Registry did not confirm tag absence"
            );
            return Ok(State::Missing);
        }
        body.manifest(&self.selected.index)?;
        Ok(State::Present)
    }

    fn blob(&self, id: &str, size: u64) -> AnyhowResult<Body> {
        let hash = sha(id)?;
        let body = self.fetch(Request::Blob { digest: id, size })?;
        body.exact(hash, Some(size))?;
        Ok(body)
    }

    fn documents(&self) -> AnyhowResult<Documents> {
        let index = &self.selected.index;
        let mut set = Documents {
            index: self
                .fetch(Request::Manifest { reference: index })?
                .manifest(index)?,
            manifests: BTreeMap::new(),
            configs: BTreeMap::new(),
        };
        for target in Target::LINUX {
            let arch = target.architecture()?;
            let id = self
                .selected
                .children
                .get(target.platform()?)
                .context("No selected platform")?;
            let manifest = self
                .fetch(Request::Manifest { reference: id })?
                .manifest(id)?;
            let decoded = Manifest::read(&manifest, id)?;
            let config = &decoded.config;
            let bytes = self.blob(&config.digest, config.size)?.text()?;
            set.manifests.insert(arch.to_owned(), manifest);
            set.configs.insert(arch.to_owned(), bytes);
        }
        set.review(self.selected, self.version)?;
        Ok(set)
    }

    pub(super) fn verify_all(&self) -> AnyhowResult<Documents> {
        self.selected.validate()?;
        for name in PACKAGES {
            ensure!(
                self.package(name)? == State::Present,
                "Public verification requires {name} {}",
                self.version
            );
        }
        ensure!(
            self.tag()? == State::Present,
            "Public verification requires the reviewed SDK tag"
        );
        self.documents()
    }
    /// Recreate a private OCI layout without extracting layers. Both installed and public
    /// paths then go through the identical descriptor, diff ID and engine checks.
    pub(super) fn download(&self, archive: &Path) -> AnyhowResult<()> {
        let set = self.verify_all()?;
        let mut bundle = Builder::new(File::create_new(archive)?);
        append(
            &mut bundle,
            "oci-layout",
            br#"{"imageLayoutVersion":"1.0.0"}"#,
        )?;
        let root = json!({"schemaVersion":2,"manifests":[{"digest":self.selected.index,"mediaType":oci::INDEX,"size":set.index.len()}]});
        append(&mut bundle, "index.json", &serde_json::to_vec(&root)?)?;
        let key = |id: &str| -> AnyhowResult<String> { Ok(format!("blobs/sha256/{}", sha(id)?)) };
        append(
            &mut bundle,
            &key(&self.selected.index)?,
            set.index.as_bytes(),
        )?;
        let mut layers = BTreeMap::new();
        for target in Target::LINUX {
            let arch = target.architecture()?;
            let id = &self.selected.children[target.platform()?];
            let raw = &set.manifests[arch];
            append(&mut bundle, &key(id)?, raw.as_bytes())?;
            let manifest = Manifest::read(raw, id)?;
            append(
                &mut bundle,
                &key(&manifest.config.digest)?,
                set.configs[arch].as_bytes(),
            )?;
            for layer in manifest.layers {
                ensure!(
                    layers
                        .insert(layer.digest, layer.size)
                        .is_none_or(|old| old == layer.size),
                    "Inconsistent shared SDK layer"
                );
            }
        }
        let index = Index::read(&set.index, &self.selected.index)?;
        for row in index.manifests {
            if row.attestation()?.is_some() {
                let reference = &row.digest;
                let data = self
                    .fetch(Request::Manifest { reference })?
                    .manifest(reference)?;
                row.check(oci::MANIFEST, data.len() as u64)?;
                append(&mut bundle, &key(reference)?, data.as_bytes())?;
            }
        }
        let mut total = 0u64;
        for (id, size) in layers {
            total = total.checked_add(size).context("SDK download overflow")?;
            ensure!(total <= oci::MAXIMUM, "Oversized SDK layer set");
            let layer = self.blob(&id, size)?;
            let file = File::open(layer.directory.path().join("body"))?;
            entry(&mut bundle, &key(&id)?, size, file)?;
            layer.directory.close()?;
        }
        bundle.into_inner()?.sync_all()?;
        Ok(())
    }
}

fn append(bundle: &mut Builder<File>, name: &str, bytes: &[u8]) -> AnyhowResult<()> {
    entry(bundle, name, bytes.len() as u64, bytes)
}

fn entry(bundle: &mut Builder<File>, name: &str, size: u64, data: impl Read) -> AnyhowResult<()> {
    let mut header = Header::new_gnu();
    header.set_mode(0o600);
    header.set_size(size);
    header.set_cksum();
    bundle.append_data(&mut header, name, data)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{absent, indexed};
    use anyhow::Result as AnyhowResult;
    use serde_json::json;
    #[test]
    fn absence_is_distinct_from_a_yank_a_conflict_and_a_broken_index() -> AnyhowResult<()> {
        let hash = "7".repeat(64);
        let name = "ng-gateway-sdk";
        let row = json!({"name":name,"vers":"0.5.0","cksum":hash,"yanked":false}).to_string();
        let selected = |data: &str| indexed(data, name, "0.5.0", &hash);
        assert!(selected(&row)?);
        assert!(!selected(&row.replace("0.5.0", "0.4.0"))?);
        for invalid in [
            String::new(),
            row.replace("false", "true"),
            row.replace(&hash, &"8".repeat(64)),
            row.replace(name, "ng-gateway-models"),
            format!("{row}\n{row}"),
            row.replace("0.5.0", "bad"),
            row.replace("0.5.0", "0.5.0+other-build"),
            row.replace("0.5.0", "0.4.0+alpha") + "\n" + &row.replace("0.5.0", "0.4.0+beta"),
            format!("{row}\n{}", row.replace("0.5.0", "0.5.0+alternate")),
            row.replace("0.5.0", "0.4.0").replace(&hash, "not-a-digest"),
        ] {
            assert!(selected(&invalid).is_err());
        }
        assert!(absent(r#"{"errors":[{"code":"MANIFEST_UNKNOWN"}]}"#)?);
        assert!(!absent(r#"{"errors":[{"code":"DENIED"}]}"#)?);
        assert!(!absent(
            r#"{"errors":[{"code":"MANIFEST_UNKNOWN"},{"code":"UNAUTHORIZED"}]}"#
        )?);
        assert!(absent("not a registry").is_err());
        Ok(())
    }
}
