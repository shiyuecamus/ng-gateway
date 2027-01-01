use ng_gateway_pki::pem::{Document, Error as PemError, Kind, Limits, Role};
use rustls::{
    crypto::CryptoProvider,
    pki_types::{CertificateDer, PrivateKeyDer},
    sign::{CertifiedKey, SingleCertAndKey},
};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::{
    fs::OpenOptions,
    io::{self, Read},
    path::Path,
    sync::Arc,
};
use zeroize::Zeroizing;

mod kdf;

// pkcs5 delegates AES-CBC to these types. The caller's DER cleanup cannot erase their state.
const _: () = {
    const fn require_erasure<T: zeroize::ZeroizeOnDrop>() {}
    require_erasure::<cbc::Decryptor<aes::Aes128Dec>>();
    require_erasure::<cbc::Decryptor<aes::Aes192Dec>>();
    require_erasure::<cbc::Decryptor<aes::Aes256Dec>>();
};

const CERTIFICATE_FILE_BYTES: usize = 1024 * 1024;
const CERTIFICATE_DER_BYTES: usize = 64 * 1024;
const KEY_FILE_BYTES: usize = 128 * 1024;
const KEY_DER_BYTES: usize = 64 * 1024;
/// Maximum certificate blocks in one authority or local chain file.
pub(crate) const CERTIFICATE_COUNT: usize = 64;

/// Read certificate-only material with complete count and byte admission before decoding.
pub(crate) fn read_certificates(
    path: &Path,
    max_certificates: usize,
) -> Result<Vec<CertificateDer<'static>>, crate::Error> {
    let bytes = read_file(path, CERTIFICATE_FILE_BYTES)?;
    certificates(&bytes, max_certificates)
}

/// Decode already admitted certificate bytes without reopening a material path.
pub(crate) fn certificates(
    input: &[u8],
    max_certificates: usize,
) -> Result<Vec<CertificateDer<'static>>, crate::Error> {
    let document = Document::parse(
        input,
        Role::Certificates,
        Limits {
            encoded_bytes: CERTIFICATE_FILE_BYTES,
            decoded_block_bytes: CERTIFICATE_DER_BYTES,
            decoded_total_bytes: CERTIFICATE_FILE_BYTES,
            blocks: max_certificates,
        },
    )
    .map_err(Error::from)?;
    let mut certificates = Vec::new();
    certificates
        .try_reserve_exact(document.block_count())
        .map_err(io::Error::other)?;
    for block in document.blocks() {
        let block = block.map_err(Error::from)?;
        let mut bytes = destination(block.decoded_len())?;
        block.decode_into(&mut bytes).map_err(Error::from)?;
        certificates.push(CertificateDer::from(bytes));
    }
    Ok(certificates)
}

/// Read the single pinned or local certificate of a self-signed configuration.
pub(crate) fn read_one_cert(path: &Path) -> Result<CertificateDer<'static>, crate::Error> {
    read_certificates(path, 1)?
        .pop()
        .ok_or_else(|| Error::from(PemError::Empty).into())
}

/// Import the key with the selected native provider and require a matching leaf.
pub(crate) fn read_identity(
    certificates: Vec<CertificateDer<'static>>,
    key_path: &Path,
    password: Option<&str>,
    provider: &CryptoProvider,
) -> Result<Arc<SingleCertAndKey>, crate::Error> {
    // The native importer needs only the owned DER. Clear the encoded key first.
    let key_der = {
        let input = read_file(key_path, KEY_FILE_BYTES)?;
        parse_key(&input, password)?
    };
    identity(certificates, key_der, provider)
}

/// Import a decoded private key and validate it against the leaf.
pub(crate) fn identity(
    certificates: Vec<CertificateDer<'static>>,
    key_der: PrivateKeyDer<'static>,
    provider: &CryptoProvider,
) -> Result<Arc<SingleCertAndKey>, crate::Error> {
    // The ring and AWS-LC key providers zeroize the DER they take on success and failure.
    let key = provider.key_provider.load_private_key(key_der)?;
    let certified = CertifiedKey::new(certificates, key);
    certified.keys_match()?;
    Ok(Arc::new(SingleCertAndKey::from(certified)))
}

pub(crate) fn parse_key(
    input: &[u8],
    password: Option<&str>,
) -> Result<PrivateKeyDer<'static>, crate::Error> {
    let role = if password.is_some() {
        Role::EncryptedPrivateKey
    } else {
        Role::PrivateKey
    };
    let document = Document::parse(
        input,
        role,
        Limits {
            encoded_bytes: KEY_FILE_BYTES,
            decoded_block_bytes: KEY_DER_BYTES,
            decoded_total_bytes: KEY_DER_BYTES,
            blocks: 1,
        },
    )
    .map_err(Error::from)?;
    let block = document
        .blocks()
        .next()
        .ok_or_else(|| Error::from(PemError::Empty))?
        .map_err(Error::from)?;
    let kind = block.kind();
    let mut output = Zeroizing::new(destination(block.decoded_len())?);
    block.decode_into(&mut output).map_err(Error::from)?;
    let key = match (password, kind) {
        (None, Kind::Pkcs8PrivateKey) => PrivateKeyDer::Pkcs8(std::mem::take(&mut *output).into()),
        (None, Kind::Pkcs1PrivateKey) => PrivateKeyDer::Pkcs1(std::mem::take(&mut *output).into()),
        (None, Kind::Sec1PrivateKey) => PrivateKeyDer::Sec1(std::mem::take(&mut *output).into()),
        (Some(password), Kind::EncryptedPkcs8PrivateKey) => {
            let encrypted =
                pkcs8::EncryptedPrivateKeyInfo::try_from(output.as_slice()).map_err(Error::from)?;
            let _work = kdf::admit(&encrypted.encryption_algorithm, password.len())?;
            let mut decrypted = Zeroizing::new(destination(encrypted.encrypted_data.len())?);
            decrypted.copy_from_slice(encrypted.encrypted_data);
            let plaintext = encrypted
                .encryption_algorithm
                .decrypt_in_place(password, &mut decrypted)
                .map_err(pkcs8::Error::from)
                .map_err(Error::from)?;
            let length = plaintext.len();
            if length > KEY_DER_BYTES {
                return Err(Error::from(PemError::DecodedLimit).into());
            }
            pkcs8::PrivateKeyInfo::try_from(plaintext).map_err(Error::from)?;
            decrypted.truncate(length);
            PrivateKeyDer::Pkcs8(std::mem::take(&mut *decrypted).into())
        }
        _ => return Err(Error::from(PemError::Role).into()),
    };
    Ok(key)
}

fn read_file(path: &Path, limit: usize) -> Result<Zeroizing<Vec<u8>>, crate::Error> {
    let mut options = OpenOptions::new();
    options.read(true);
    // Opening an unexpected FIFO must not wait for a writer before the type check.
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);
    let mut file = options.open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "TLS material must be a regular file",
        )
        .into());
    }
    let length = usize::try_from(metadata.len()).map_err(|_| Error::from(PemError::InputLimit))?;
    if length > limit {
        return Err(Error::from(PemError::InputLimit).into());
    }
    let mut bytes = Zeroizing::new(destination(length)?);
    file.read_exact(&mut bytes)?;
    let mut extra = Zeroizing::new([0u8; 1]);
    if file.read(&mut *extra)? != 0 {
        return Err(
            io::Error::new(io::ErrorKind::InvalidData, "TLS material grew during read").into(),
        );
    }
    Ok(bytes)
}

fn destination(length: usize) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(length).map_err(io::Error::other)?;
    bytes.resize(length, 0);
    Ok(bytes)
}

/// Error for strict material framing or password-protected PKCS#8 import.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Error {
    /// Complete document or caller-buffer decode error.
    Pem(PemError),
    /// Encrypted PKCS#8 document or decryption error.
    Pkcs8(pkcs8::Error),
    /// Malformed or unsupported derivation parameters.
    InvalidKdf,
    /// Derivation parameters exceed their CPU or workspace ceiling.
    KdfLimit,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pem(error) => error.fmt(f),
            Self::Pkcs8(error) => write!(f, "PKCS#8 error: {error}"),
            Self::InvalidKdf => f.write_str("invalid or unsupported PKCS#8 derivation parameters"),
            Self::KdfLimit => f.write_str("PKCS#8 derivation exceeds the import work limit"),
        }
    }
}

impl std::error::Error for Error {}

impl From<PemError> for Error {
    fn from(error: PemError) -> Self {
        Self::Pem(error)
    }
}

impl From<pkcs8::Error> for Error {
    fn from(error: pkcs8::Error) -> Self {
        Self::Pkcs8(error)
    }
}

#[cfg(test)]
mod test {
    use super::parse_key;
    use rustls::pki_types::PrivateKeyDer;
    use zeroize::Zeroizing;

    const TEST_KEY: &str = r#"
-----BEGIN ENCRYPTED PRIVATE KEY-----
MIIFJTBPBgkqhkiG9w0BBQ0wQjAhBgkrBgEEAdpHBAswFAQIu0Ufk06Ty+ICAkAA
AgEIAgEBMB0GCWCGSAFlAwQBKgQQIP2MoQA/IuQ9YgoLJAHEnQSCBNBMF6XHpHn8
lKR0MfyeCPi1bGgpp39c6s3he9WdB57Z9r9SLrACbdMeLzOfbr5hF2JmCYk0T7Us
p6s20q5tiwd9zDWAHbGKOnzpVlLJhhz4GvfaTVt6K0onPt7Y3mfB9P44G3p3j83Z
3Ekg784DH26gYgIYK8uo0PNnBZbuoVTiBdj2BtsJpBysoztPeCEbF6xjw4p8obEo
YYOH2djLOfWipr0iqIdX6IAPQ/zKjAkZHy1VwEYcSmE5YS6UbzUkzFGEt4tV9RYJ
4ctJO2PVpFvmdmVvYCrzJI6BHX0a1AYd5FV/j+2Hd/wnRhp2srLv/rsYHF/J6VK0
E6FuLjLDHcG4TthQSlGJ/ewT6xiSZ7HdDn3BJfOJR9d9V8f+FfpEVL55lzPOh9Fl
Ad8cNClliziJCgkAJ7MhUenNwTnxOQYrnVDDUMTNYEiK6EoUWlSDbLp13n/uhmaw
huXvfLAMSmfJvWAEcnXn7X+/mHkEMWtrZkvHg2yDfyTk/8ZtRIw25+hp6MOBpbtn
7py2QlefjDMa5wAQGqACVNkMFUzEpNBNh1hj3CHBYdE1Jo5dyZPFcuGWY8ye75RI
F3Lq/z3NqbaebPUmXlpLh0YSvpyoZJM+Knr6bCGWj1Ik3oq0+gqbGmPQKULpmdkz
5JgD0TsD/yQL6Ldm1KMzhJmwovH25YIxcrbGmlQ2658XGNS/3kPR0UbdIgR4unWz
XcwV75HKT4Rc0E0fAYKzFVE9J08aQawhNKbaGGc8zNQiz9tGSVvpO3OLf35tHoPz
eRs4flWGR/b/seGeEcVzeO5RDNDxXblfoSc/gB7lPdA35ig9z6egQvUyJrmIUhGa
lRKg9UeXsT2gZZHZPCaYekWacBtNWYKzdrdgSHxxKkjvF/tWKxE62RaWzuwqs0qK
tEa7RBKwe+wYRp4KVWe15XO5dvfYYtGkza70QYhQw86foAtYHpI6nMv4ppBf/vkD
mcivoGnImRMGlt1Klo1I3VjKI3lvms9UpmNuI35THwxnz5O1aCvS1pBvXEs+D95y
4qvhVkcbYMF3anxgn0ZD+3LYTxWuPbRBxh6GxC4qbn9tPHtN/7Iop7pSqaQMBFt2
1pe/PuGpiswQY3mtU3WLVP4pC0Mu5KDShswRQmI7XLOIjQgT5ac3JrFogqgkX+rb
9ZS7jHDBNY7eGsI7sLiMVRnHltiOOwhBHu9+NAwi1jmJIvSPLJzf/MW6rRnpg10D
pHC/LdUlon31MBb5kqpidhQa1LD9gWzesMLq3DMkUbTAbY0sddSP8XkUidLsZEMx
mjmaNlfKhLNE0N7o59t40+l3W2bghnsd/VC9fZL66ShSISe3bzHjnJklpLNHhl3/
gFwoMvSG8u6Aboz5QfXFS5HliIf5Fnw8ed+deEb5z3fiSpKi0PbcVRzQWotzG152
FKueCGIlqyTzlh7j8wY8tnChbY/34kIGFUDtKQcAjR6mLSi80s53dBG/lIZAEsG5
P1x3xO3fzO5w9X5yrRxGnN6N6McMqTkF1V4DhUfwrb41QBR2UBdbed126ZhM52fc
9We9YmUyRcV38yXPJ6SB6I9xdNIa5Nv4tB/7DzvpaRS6FBUPVm+VsULxc2XIjHGp
LOCHvWcZO49jGhZErBtxk16H58koZVg5Zw==
-----END ENCRYPTED PRIVATE KEY-----"#;

    const DECYPTED_KEY: &str = r#"
-----BEGIN PRIVATE KEY-----
MIIEvQIBADANBgkqhkiG9w0BAQEFAASCBKcwggSjAgEAAoIBAQDOX/fVrsEE5ihY
BIi97q2u1j7lMx+3plyDBOzjK7uovVtmGadtmfLxtRvrFYG4tdUNZ6svhiFvutNW
GQxT4RWw//UkhnS3Znh+VhR0C4qsrMARP3svugFqLkwqS36jWLAy3bvVXlkxsKKi
Tjf5DQwrgM2s6s7QBYMJNN8+jBsYlZXf+5bUN4pFk6vSU7NFPZUSBZ/u3rSa4mR6
aD0QRMEYW4+fjj7+g+aZgUHHQT8Cz1FKCAbHSgVugOVC7Pwn3L9ozH2RC/cQdDhD
Arq+P1o7+4YyYG12bp/D5lFu+kdT6p0mHSx6l11sEAEIUGGeI/685K3GwZ4t2ip0
qQ+/xbVdAgMBAAECggEBAJjq8WgrWii4JjK6AVzDK3z+kZIhpKHfKnOGxcS6lg29
aako3y/OP/8r1KkHwZxNV7XcGDNZrxLsG0aTvte0U+9YaZwL6RYwXp42SGeIWdQD
GTpukGfX6s5zycoZMJf20nCObmz2wR6ZpJihXsYzDc56XWyAfIgVXXgH7leZV0aJ
08pEv0kAHGZSrxHGBT3n6+wrkHduTZ89Wx3kubwJRiRtHp8IdNhNoxlN44e5uizu
7ix6k/pg5TDaXOwsp4cE8SQ3zUa+kvazX693sCZdhCKlmrwYP9WZCAWLAy8sRFM+
SAj2cNWva1LL/hE3pgrCg4BV9zmr0UFMSLJxdcDAQZ0CgYEA69qUzzWU8KIKmXf5
J7yWKbUftXwIn4DrlabrpeWCYsvxfNsZWYEc+8VqZDczwwI2nf9useXQhfxH7VSc
q5d20ApNY3hHemp6s1p9224oj/6rKJtPBOdSIyAs1cOjNYK+YXcVjYlWHvHBpraL
ct2vo8yTkPkLAOJEqckPbadkVFsCgYEA4ADFJACr1uDK2aMqjR2fEz2GBm+om7j0
Omj6STyHuYxb4wlUzC58sqtNVXGTVB+ha1HZT+DM7NHkCtEQLN2dqVrFCgv39MzI
huxD59j0hsVrqnK23JswgsiJar8AUiEe2MY/ysgHVuUtkDzKEN+bgcVhqap0sn4C
q19oOcA/aqcCgYAefhcJJxtHdRu7tbgfvBEJ+WHNG+kdfhR3N6p1u1N9JHLnOohv
evLdViuoIz7s8mdPTAvqshSgjfpao7rRsHZq9ToGJzHOkN+mOofVC8vwufM0/8da
kfGbmvhQ9scuDuZAQZ4mu1/IBmeL/0POKP0hRzy43IngpmBMNzNocODWywKBgC/b
ukLw6cXlDTHmjIbN11jTAjmJzapHn9aC60aOaikYdeFR8w4UuIur0b/5nhKRF3nI
aPeJ/f5y8ZfmBuCvEKpIPGTjHbztq8I35GI6ljPdJh2qmKsVdQ3cLo/h8v2ZGfAS
mzqF9ht4p31zn3BvddgKBc2sH3arOYLHxYrhKittAoGAIpHK6rYu3O/1eF5Nimok
fRpT+FVOxgRX9fBL6IBuYzZPvtDfhq1kgzOYBo1oW+ObaF9BnFvYdE2CEX8Gr0+Z
s6psX64trGW6DcgvM8bQtQa1EfRSp/EifPGwa5tzPw0UVF/VdpFa9Lum7cAjTDsm
jKIQUja2I9E99ZWstIdBCUE=
-----END PRIVATE KEY-----"#;

    const RSA_PRIVATE_KEY: &str = r#"
-----BEGIN RSA PRIVATE KEY-----
MIIEpQIBAAKCAQEA3yFfiZ3YoKZS2MM9iyiI1c2GBzUVcHEvMV/F542Y+HzO6CXu
uI5Fcm9mPN9qNogQh0QMHXPPPjFGzWh69b6tzxhZtYJ4MJvNlet79ydXVtjguuA6
weTuTkflSw5vMCST856jHXzxJS56CC6/vNZ5XRalkbt0feOVAKFQPqFjfUZufG6B
t+TCUKs8waHWWbalw2cs8zzlVXWpx7qpM5VGuIF02U5DQgAXj0V3bFZvj+i1ev9c
9dOMBKc6J5RDTEsIl8lkPBO5PnwMtenzW+9Bx3XESg4FEO+U15j0lApk8jCFJx3i
YLBkqA+1qAJZS4C0SwdW/pt3ziivbdfXK2BB4wIDAQABAoIBAQDHLN5AVNOby/xm
HBoiz0MePwDmDB+gKJis5UYexUoIfjigB8RJoE4jsYc8zV3dYaYHaNm7rLYRWSFP
mHUySkyScbUajmVFVr60lekpnUeccaphhmlMzVNgM1NdpXvhKLWdIT2PxAjqXMt3
5GspYPYi/2U6am+5NF68mkKsNZo+puXToE46bMQ6TZ2voPj9Vzdjs0ToOy+Etzi+
JGGhsy0x903ufyiGzGXxNlK3LSYXYxjGlKcHVTYyzCi2/btKt2fu/uiT+NxeCJQU
F4W4kyjrMWSoY2Vn2gaWeZFca/KV5zhxBTEu2xxWOngXxAfN3NUzr4JWUs7fn1Dm
ljooF8nxAoGBAP5TODs/n54GvD3TlQtnwN5mBWHAWeS6yNm8nrMDAAKPkk8bOWZi
qgPf1GFfWVNzWy5qhYvihNv3qr9Lq3E8uqG+gZ9blWSA32lvycmn+5Tz7bB8eJlv
xe5kMPaO8jZ+3NdiKausH3M3TF2XlHsh/4enUA2MekZsQjWhpz3iH2F5AoGBAOCZ
j4mUyvctJ0INW3mLwgHwFHaA7GTzVpPMKPa4CvRl5fivC5FtFFHp5SWEh0AAR1p7
r5GY6gY+oD6vH6MriWf0QTGctRl2w8fS2/14T9yr/1mffJnHFmlSAyguwccFKX4h
mGipVgqZ2IJf58oM73C8iJK0fs7DXbBNEREFS2M7AoGBANh/JTYikhEm8KW88Hq2
BtQLivdMk/mHG6Vm0L3YhvCnIUhgB3vl746+wn9leJf2ch9QJIERAkJyUZLoqngJ
12IK1zM99i2JGyYZOHCGpD6Ha8Y6HzuWj6rA9YFd7EiBtCNRd+Gg82DUKRjfCVHM
fkcPIbF27Tv3umEHTGP8kvQZAoGABxgSlo/ikUgV01pEp2QorpL8snmD/fRJqcVr
Dc/mWK3XQ7GTtfYyDBxNJpA3DWh02IDLnNetnKDhwtkZMLgxUN1AKeb/OVys9mTM
mgbwztGH8Ta+YsUNCiqS+vPvHvAkzV0WSUf/9bnCQuvwkEs0TOVHkwqsbq9xCB6H
CXiXVv0CgYEA8neRBeiqO7337GrS+n456bvcQaBZhsrIpOE7+lCtMgTt5PTIIIDg
zMeBzj4b4shWrRaiOKoQop5QXWazx4Ma14PehEK8WXgqlHvaD6FMZF432DlpiApC
cr+jfC1zzDLXwxa69QcwOcFGkxtsl9QPToviY4+5PcjU5+ioaA7Hw14=
-----END RSA PRIVATE KEY-----"#;

    #[test]
    fn can_decrypt_pkcs8_key() -> Result<(), crate::Error> {
        let key = Zeroizing::new(parse_key(TEST_KEY.as_bytes(), Some("foobar"))?);
        let decrypted = Zeroizing::new(parse_key(DECYPTED_KEY.as_bytes(), None)?);
        assert!(key.secret_der() == decrypted.secret_der());
        assert!(parse_key(TEST_KEY.as_bytes(), Some("wrong test password")).is_err());
        assert!(parse_key(TEST_KEY.as_bytes(), None).is_err());
        assert!(parse_key(DECYPTED_KEY.as_bytes(), Some("foobar")).is_err());
        Ok(())
    }

    #[test]
    fn can_read_pkcs1_key() -> Result<(), crate::Error> {
        let key = Zeroizing::new(parse_key(RSA_PRIVATE_KEY.as_bytes(), None)?);
        assert!(matches!(&*key, PrivateKeyDer::Pkcs1(_)));
        Ok(())
    }
}
