//! Pin directory and file descriptors across validation, writing and no-replace publication.
use super::{
    label::{self, Record, Request},
    Arguments,
};
use rustix::{
    fs::{linkat, openat, statat, AtFlags, Mode, OFlags, CWD},
    io::Errno,
    process::geteuid,
};
use std::{
    ffi::OsString,
    fs::{File, Metadata, Permissions},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    str,
};
use zeroize::Zeroizing;

const ROOT: &str = "/var/lib/ng-gateway";
const LIMIT: u64 = 64 * 1024;
const INPUT_ERROR: &str = "Device material is incomplete, changed or not private";
const OUTPUT_ERROR: &str = "Cannot publish a new private label";
const AFTER_LINK: &str =
    "Publication started but durability is unconfirmed. Inspect the destination before retrying.";

#[derive(Eq, PartialEq)]
struct Generation {
    device: u64,
    inode: u64,
    changed: (i64, i64),
    size: u64,
}

impl From<&Metadata> for Generation {
    fn from(meta: &Metadata) -> Self {
        Self {
            device: meta.dev(),
            inode: meta.ino(),
            changed: (meta.ctime(), meta.ctime_nsec()),
            size: meta.len(),
        }
    }
}

fn directory(path: &Path, private: bool) -> Result<File, &'static str> {
    let flags =
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::DIRECTORY | OFlags::NONBLOCK;
    let mut handle = File::from(openat(CWD, "/", flags, Mode::empty()).map_err(|_| INPUT_ERROR)?);
    if !path.is_absolute() {
        return Err(INPUT_ERROR);
    }
    for part in path.components() {
        match part {
            Component::RootDir => continue,
            Component::Normal(name) => {
                handle = File::from(
                    openat(&handle, name, flags, Mode::empty()).map_err(|_| INPUT_ERROR)?,
                )
            }
            _ => return Err(INPUT_ERROR),
        }
    }
    let meta = handle.metadata().map_err(|_| INPUT_ERROR)?;
    let forbidden = if private { 0o7077 } else { 0o7022 };
    if !meta.is_dir() || meta.uid() != geteuid().as_raw() || meta.mode() & forbidden != 0 {
        return Err(INPUT_ERROR);
    }
    Ok(handle)
}

fn absent(parent: &File, leaf: &str) -> Result<(), &'static str> {
    match statat(parent, leaf, AtFlags::SYMLINK_NOFOLLOW) {
        Err(Errno::NOENT) => Ok(()),
        _ => Err(INPUT_ERROR),
    }
}

struct Material {
    handle: File,
    identity: Generation,
    bytes: Zeroizing<Vec<u8>>,
}

impl Material {
    fn open(parent: &File, leaf: &str, secret: bool) -> Result<Self, &'static str> {
        let flags =
            OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY;
        let handle =
            File::from(openat(parent, leaf, flags, Mode::empty()).map_err(|_| INPUT_ERROR)?);
        let stat = handle.metadata().map_err(|_| INPUT_ERROR)?;
        let forbidden = if secret { 0o7077 } else { 0o7022 };
        if !stat.is_file()
            || stat.nlink() != 1
            || stat.uid() != geteuid().as_raw()
            || stat.mode() & forbidden != 0
            || stat.len() > LIMIT
        {
            return Err(INPUT_ERROR);
        }
        let identity = Generation::from(&stat);
        let mut bytes = Zeroizing::new(Vec::with_capacity(stat.len() as usize + 1));
        (&handle)
            .take(LIMIT + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| INPUT_ERROR)?;
        let after = handle.metadata().map_err(|_| INPUT_ERROR)?;
        if bytes.len() as u64 != identity.size || Generation::from(&after) != identity {
            return Err(INPUT_ERROR);
        }
        Ok(Self {
            handle,
            identity,
            bytes,
        })
    }

    fn text(&self) -> Result<&str, &'static str> {
        str::from_utf8(&self.bytes).map_err(|_| INPUT_ERROR)
    }

    fn still_current(&self, other: &Self) -> Result<(), &'static str> {
        let current = self.handle.metadata().map_err(|_| INPUT_ERROR)?;
        if self.identity != Generation::from(&current)
            || self.identity != other.identity
            || self.bytes != other.bytes
        {
            return Err(INPUT_ERROR);
        }
        Ok(())
    }
}

struct Inputs {
    marker: Material,
    ap: Material,
    host: Material,
    installation: Material,
    credential: Material,
    folders: [Generation; 4],
}

impl Inputs {
    fn load(root: &Path) -> Result<Self, &'static str> {
        let runtime = directory(root, false)?;
        absent(&runtime, ".ap-bootstrap-pending")?;
        let marker = Material::open(&runtime, ".first-boot-done", false)?;
        let radio = directory(&root.join("ap"), true)?;
        let data = directory(&root.join("data"), true)?;
        let bindings = directory(&root.join("data/ng-gateway.db.identity"), true)?;
        let stamp = |dir: &File| {
            dir.metadata()
                .map(|m| Generation::from(&m))
                .map_err(|_| INPUT_ERROR)
        };
        let folders = [
            stamp(&runtime)?,
            stamp(&radio)?,
            stamp(&data)?,
            stamp(&bindings)?,
        ];
        let inputs = Self {
            marker,
            ap: Material::open(&radio, "ap-env", true)?,
            host: Material::open(&radio, "hostapd.conf", true)?,
            installation: Material::open(&bindings, "installation.json", true)?,
            credential: Material::open(&bindings, "bootstrap-admin.json", true)?,
            folders,
        };
        absent(&runtime, ".ap-bootstrap-pending")?;
        Ok(inputs)
    }

    fn verify(&self, root: &Path) -> Result<(), &'static str> {
        let after = Self::load(root)?;
        if self.folders != after.folders {
            return Err(INPUT_ERROR);
        }
        self.marker.still_current(&after.marker)?;
        self.ap.still_current(&after.ap)?;
        self.host.still_current(&after.host)?;
        self.installation.still_current(&after.installation)?;
        self.credential.still_current(&after.credential)
    }

    fn record(&self, args: &Arguments) -> Result<Record, &'static str> {
        label::issue(Request {
            serial: &args.serial,
            port: args.url_port,
            ap: self.ap.text()?,
            host: self.host.text()?,
            installation: self.installation.text()?,
            admin: self.credential.text()?,
        })
    }
}

/// No visible staging name exists, even if interrupted while writing the private bytes.
struct Publication {
    parent: PathBuf,
    directory: File,
    name: OsString,
    draft: File,
}

impl Publication {
    fn begin(path: &Path) -> Result<Self, &'static str> {
        let destination = std::path::absolute(path).map_err(|_| OUTPUT_ERROR)?;
        let parent = destination.parent().ok_or(OUTPUT_ERROR)?.to_owned();
        let name = destination.file_name().ok_or(OUTPUT_ERROR)?.to_os_string();
        let directory = directory(&parent, true).map_err(|_| OUTPUT_ERROR)?;
        let flags = OFlags::WRONLY | OFlags::CLOEXEC | OFlags::TMPFILE;
        let draft = File::from(
            openat(&directory, ".", flags, Mode::RUSR | Mode::WUSR).map_err(|_| OUTPUT_ERROR)?,
        );
        draft
            .set_permissions(Permissions::from_mode(0o600))
            .map_err(|_| OUTPUT_ERROR)?;
        Ok(Self {
            parent,
            directory,
            name,
            draft,
        })
    }

    fn commit(mut self, contents: &[u8], inputs: &Inputs, root: &Path) -> Result<(), &'static str> {
        self.draft.write_all(contents).map_err(|_| OUTPUT_ERROR)?;
        self.draft.sync_all().map_err(|_| OUTPUT_ERROR)?;
        let file = self.draft.metadata().map_err(|_| OUTPUT_ERROR)?;
        if file.mode() & 0o7777 != 0o600
            || file.uid() != geteuid().as_raw()
            || file.nlink() != 0
            || file.len() != contents.len() as u64
        {
            return Err(OUTPUT_ERROR);
        }
        inputs.verify(root)?;
        let pinned = self.directory.metadata().map_err(|_| OUTPUT_ERROR)?;
        let live = directory(&self.parent, true)
            .and_then(|dir| dir.metadata().map_err(|_| OUTPUT_ERROR))?;
        if (live.dev(), live.ino()) != (pinned.dev(), pinned.ino()) {
            return Err(OUTPUT_ERROR);
        }
        linkat(
            &self.draft,
            "",
            &self.directory,
            self.name.as_os_str(),
            AtFlags::EMPTY_PATH,
        )
        .map_err(|_| OUTPUT_ERROR)?;
        self.directory.sync_all().map_err(|_| AFTER_LINK)?;
        let published = statat(
            &self.directory,
            self.name.as_os_str(),
            AtFlags::SYMLINK_NOFOLLOW,
        )
        .map_err(|_| AFTER_LINK)?;
        if published.st_ino != file.ino()
            || published.st_dev != file.dev()
            || published.st_nlink != 1
        {
            return Err(AFTER_LINK);
        }
        Ok(())
    }
}

pub(super) fn create(args: Arguments) -> Result<(), &'static str> {
    if !geteuid().is_root() {
        return Err("Authorized Linux root maintenance is required");
    }
    if !label::valid_serial(&args.serial) {
        return Err("Invalid serial");
    }
    let root = Path::new(ROOT);
    let inputs = Inputs::load(root)?;
    let record = inputs.record(&args)?;
    Publication::begin(&args.output)?.commit(record.private.as_bytes(), &inputs, root)?;
    writeln!(io::stdout().lock(), "{}", record.public).map_err(|_| AFTER_LINK)
}

#[cfg(test)]
#[path = "../../tests/unit/atomic_publication.rs"]
mod tests;
