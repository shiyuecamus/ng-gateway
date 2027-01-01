//! Bind independently built test processes to their expected executable and digest.

use sha2::{Digest, Sha256};
use std::{
    env,
    error::Error,
    fs::{self, File, Permissions},
    io::{self, Read},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Command,
};

/// Hash the opened file and refuse a path that changes identity while it is being read.
pub fn file_sha256(program: &Path) -> io::Result<String> {
    if program.canonicalize()? != program {
        return Err(io::Error::other("Redirected peer input"));
    }
    let mut file = File::open(program)?;
    let identity = file.metadata()?;
    if !identity.is_file() {
        return Err(io::Error::other("Expected regular peer input"));
    }
    let mut hash = Sha256::new();
    let mut buffer = [0_u8; 65_536];
    loop {
        let used = file.read(&mut buffer)?;
        if used == 0 {
            break;
        }
        hash.update(&buffer[..used]);
    }
    let current = program.symlink_metadata()?;
    if !current.is_file() || current.ino() != identity.ino() || current.dev() != identity.dev() {
        return Err(io::Error::other("Peer input identity changed"));
    }
    Ok(hex::encode(hash.finalize()))
}

fn check(program: &Path, expected: &str) -> Result<(), Box<dyn Error>> {
    if file_sha256(program)? != expected || program.metadata()?.permissions().mode() & 0o111 == 0 {
        return Err("Test executable identity changed".into());
    }
    Ok(())
}

/// Select the gateway-fixture example by absolute path and SHA-256 digest.
pub fn executable() -> Result<PathBuf, Box<dyn Error>> {
    let path = PathBuf::from(
        env::var_os("NG_GATEWAY_TEST_FIXTURE").ok_or("Missing NG_GATEWAY_TEST_FIXTURE")?,
    );
    let expected = env::var("NG_GATEWAY_TEST_FIXTURE_SHA256")?;
    check(&path, &expected)?;
    Ok(path)
}

/// The validator clears all environment variables, so it identifies a fault by private file name.
pub enum ValidatorFault {
    /// Reject an accepted unsigned whitespace probe after passing the classic probes.
    RejectWhitespace,
    /// Claim the supplied UUID is missing instead of the omitted Header id.
    WrongRejection,
    /// Return a success exit code without the required complete verdict.
    MissingVerdict,
    /// Return a valid marker with a refusal exit code.
    WrongVerdict,
    /// Keep a diagnostic writer alive after the consumer has closed the pipe.
    DiagnosticFlood,
    /// Keep the owner waiting until the production deadline.
    Deadline,
}

impl ValidatorFault {
    /// Publish a separate immutable image for each fault in the caller's own disposable directory.
    pub fn install(self, dir: &Path) -> Result<PathBuf, Box<dyn Error>> {
        let name = match self {
            Self::RejectWhitespace => "reject-whitespace",
            Self::WrongRejection => "wrong-rejection",
            Self::MissingVerdict => "missing-verdict",
            Self::WrongVerdict => "wrong-verdict",
            Self::DiagnosticFlood => "diagnostic-flood",
            Self::Deadline => "deadline",
        };
        let target = dir.canonicalize()?.join(name);
        let mut source = File::open(executable()?)?;
        let mut output = File::create_new(&target)?;
        io::copy(&mut source, &mut output)?;
        output.set_permissions(Permissions::from_mode(0o500))?;
        output.sync_all()?;
        drop(output);
        check(&target, &env::var("NG_GATEWAY_TEST_FIXTURE_SHA256")?)?;
        Ok(target)
    }
}

/// The TCP server and PTY bridge have separate executable identities.
pub enum Modbus {
    /// The reference implementation owns a loopback TCP socket.
    Tcp,
    /// The bridge allocates the PTYs, while the independent C server owns the serial protocol.
    Rtu,
}

impl Modbus {
    /// Build the command only after verifying the complete caller-selected peer identity.
    pub fn command(self) -> Result<Command, Box<dyn Error>> {
        let native = PathBuf::from(
            env::var_os("NG_MODBUS_REFERENCE_PEER").ok_or("Missing native Modbus peer")?,
        );
        let sha = env::var("NG_MODBUS_REFERENCE_PEER_SHA256")?;
        check(&native, &sha)?;
        let mut command = match self {
            Self::Tcp => Command::new(native),
            Self::Rtu => {
                let path = PathBuf::from(
                    env::var_os("NG_MODBUS_RTU_BRIDGE").ok_or("Missing NG_MODBUS_RTU_BRIDGE")?,
                );
                check(&path, &env::var("NG_MODBUS_RTU_BRIDGE_SHA256")?)?;
                let mut bridge = Command::new(path);
                bridge.arg("rtu").arg(native).arg(sha);
                bridge
            }
        };
        command.env_clear();
        Ok(command)
    }
}

/// Each protocol script has its own registered environment. The two meter peers
/// use only the standard library. MC loads the pinned VirtualMelsecR server.
pub enum ScriptPeer {
    /// CJ/T 188 meter profile.
    Cjt188,
    /// DL/T 645 edition and fault profile.
    Dlt645,
    /// Mitsubishi MC frame profiles.
    Mc,
}

impl ScriptPeer {
    /// Verify the venv entry and this crate's own script. Never replace the venv path with its base binary.
    pub fn command(self, manifest_dir: &str) -> io::Result<Command> {
        let (variable, filename) = match self {
            Self::Cjt188 => ("NG_CJT188_REFERENCE_PEER", "manual_peer.py"),
            Self::Dlt645 => ("NG_DLT645_REFERENCE_PEER", "manual_peer.py"),
            Self::Mc => ("NG_MC_REFERENCE_PEER", "vendor_peer.py"),
        };
        let fixture = Path::new(manifest_dir)
            .join("tests/fixtures")
            .join(filename);
        let interpreter = match self {
            Self::Mc => "NG_MC_REFERENCE_PYTHON",
            Self::Cjt188 | Self::Dlt645 => "NG_GATEWAY_MANUAL_PYTHON",
        };
        let python = PathBuf::from(
            env::var_os(interpreter)
                .ok_or_else(|| io::Error::other("Missing isolated reference interpreter"))?,
        );
        let config = python
            .parent()
            .and_then(Path::parent)
            .ok_or_else(|| io::Error::other("Missing virtual environment"))?
            .join("pyvenv.cfg");
        if !python.is_absolute()
            || !python.is_file()
            || python.file_name() != Some("python".as_ref())
            || !fs::read_to_string(config)?
                .lines()
                .any(|line| line == "include-system-site-packages = false")
            || env::var_os(variable).as_deref() != Some(fixture.as_os_str())
            || fixture.canonicalize()? != fixture
        {
            return Err(io::Error::other("Unbound protocol reference program"));
        }
        let mut command = Command::new(python);
        command.env_clear().args(["-I", "-B", "-u"]).arg(fixture);
        Ok(command)
    }
}
