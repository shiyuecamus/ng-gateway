//! Retain only the reviewed members of the independent IEC catalogue releases.
use crate::verify::{
    abi::digest, evidence::read_json, execution::RunContext, peers::source::Build,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{self, Read},
    path::Path,
};
use zip::ZipArchive;

struct Archive {
    slug: &'static str,
    sha256: &'static str,
    members: &'static [(&'static str, &'static str)],
}

const RELEASES: &[Archive] = &[
    Archive {
        slug: "IEC_61850-7-2.NSD.2007B6.Light",
        sha256: "d2ecb929472fcad26b2c38e4501ad10a3a3cde03b609d9363c0e5a41febb498b",
        members: &[(
            "IEC_61850-7-2_2007B6.nsd",
            "19b129736e78abbc166135d9f02ba2a1535b38c4a3149bd74410ee785437e5b8",
        )],
    },
    Archive {
        slug: "IEC_61850-7-3.NSD.2007B6.Light",
        sha256: "5305aa90706db1ceb06f48f7769e1744122ab6f58452aee338d3f163e20b7382",
        members: &[(
            "IEC_61850-7-3_2007B6.nsd",
            "75cc3a4cad64e0ecf9062217e329f2b2a2e46f864a938600f9c3238f7a85e9f0",
        )],
    },
    Archive {
        slug: "IEC_61850-7-4.NSD.2007B6.Light",
        sha256: "429c9b5cad3e6e804c1e6cc0efdc59659bf03096b9693ff3cf920ff5caf8203a",
        members: &[(
            "IEC_61850-7-4_2007B6.nsd",
            "5acf1bdb3f4674be8556768b411e9d14fb4e01f38d7471235b9adb0e490b8bcb",
        )],
    },
    Archive {
        slug: "IEC_61850-8-1.NSD.2003A4.Light",
        sha256: "b5b54ab117319fa002276e3dc081c9fbadf0821148a46230ecf68cd95edf853b",
        members: &[
            (
                "ApplicableServiceNS.AppNS",
                "a59f083b6a45f70ac9cfdfdc4aca18808a7c06af168fa90ed0a3c1b4194b365f",
            ),
            (
                "IEC_61850-8-1_2003A4.snsd",
                "c0b939fd6d3d200df376377bbe612b06d9119338249e2877ae3811a4336c63cd",
            ),
        ],
    },
];

pub(in crate::verify) fn expected() -> BTreeMap<&'static str, &'static str> {
    RELEASES
        .iter()
        .flat_map(|a| a.members.iter().copied())
        .collect()
}

pub(super) fn prepare(root: &Path, dir: &Path, run: &RunContext) -> AnyhowResult<()> {
    fs::create_dir(dir)?;
    let mut build = Build::new(dir, run)?;
    let source: Value =
        read_json(&root.join("ng-gateway-protocols/iec61850/assets/nsd/2017B6/provenance.json"))?;
    for release in RELEASES {
        let file = format!("{}.zip", release.slug);
        let url = format!("https://assets.iec.ch/public/tc57/{file}");
        if release.slug.starts_with("IEC_61850-8-1.") {
            ensure!(
                source["origin"] == url && source["zip_sha256"] == release.sha256,
                "Independent NSD service release differs from the schema source"
            );
        }
        let path = build.download(&url, &file, 16 * 1024 * 1024)?;
        ensure!(
            digest(&path)? == release.sha256,
            "Changed IEC release {file}"
        );
        let mut archive = ZipArchive::new(File::open(&path)?)?;
        let folder = dir.join(release.slug);
        fs::create_dir(&folder)?;
        for i in 0..archive.len() {
            let entry = archive.by_index(i)?;
            let member = entry.enclosed_name().context("Unsafe NSD member")?;
            let Some(&(name, hash)) = release
                .members
                .iter()
                .find(|(file, _)| member.ends_with(file))
            else {
                continue;
            };
            ensure!(
                entry.is_file()
                    && !entry.is_symlink()
                    && (1..8 * 1024 * 1024).contains(&entry.size()),
                "Invalid original IEC member {name}"
            );
            let out = folder.join(name);
            let size = entry.size();
            let mut target = File::create_new(&out)?;
            ensure!(
                io::copy(&mut entry.take(size + 1), &mut target)? == size && digest(&out)? == hash,
                "Different original IEC member {name}"
            );
        }
        ensure!(
            digest(&path)? == release.sha256,
            "Changed IEC archive during extraction"
        );
    }
    verify(dir)
}

pub(super) fn verify(dir: &Path) -> AnyhowResult<()> {
    for release in RELEASES {
        let folder = dir.join(release.slug);
        ensure!(
            fs::read_dir(&folder)?.count() == release.members.len(),
            "Missing independent IEC component"
        );
        for &(name, sha) in release.members {
            let member = folder.join(name);
            ensure!(
                member.canonicalize()? == member && digest(&member)? == sha,
                "Missing original IEC component {name}"
            );
        }
    }
    Ok(())
}
