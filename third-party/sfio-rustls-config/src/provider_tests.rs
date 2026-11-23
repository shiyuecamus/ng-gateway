//! Constructor regression with a deliberately unrelated process-global backend.
use crate::{ClientNameVerification, ProtocolVersions, ServerNameVerification};
use std::{error::Error, path::PathBuf};

#[test]
#[ignore = "requires NG_SFIO_TEST_PKI_DIR with owned CA/server/client certificate and key fixtures"]
fn every_factory_uses_its_compiled_provider_instead_of_the_global_provider(
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let root = PathBuf::from(std::env::var("NG_SFIO_TEST_PKI_DIR")?);
    let unrelated = if cfg!(feature = "crypto-aws-lc") {
        rustls::crypto::ring::default_provider()
    } else {
        rustls::crypto::aws_lc_rs::default_provider()
    };
    unrelated
        .install_default()
        .map_err(|_| "provider fixture was not the first installation")?;
    let versions = || ProtocolVersions::new().enable_v12().enable_v13();
    let client = crate::client::authority(
        versions(),
        ServerNameVerification::SanExtOnly,
        &root.join("ca.pem"),
        &root.join("client.pem"),
        &root.join("client.key"),
        None,
    )?;
    let server = crate::server::authority(
        versions(),
        ClientNameVerification::None,
        &root.join("ca.pem"),
        &root.join("server.pem"),
        &root.join("server.key"),
        None,
    )?;
    let pinned_client = crate::client::self_signed(
        versions(),
        &root.join("server.pem"),
        &root.join("client.pem"),
        &root.join("client.key"),
        None,
    )?;
    let pinned_server = crate::server::self_signed(
        versions(),
        &root.join("client.pem"),
        &root.join("server.pem"),
        &root.join("server.key"),
        None,
    )?;
    let expected = crate::default_crypto_provider();
    for (name, provider) in [
        ("client-authority", client.crypto_provider()),
        ("server-authority", server.crypto_provider()),
        ("client-pinned", pinned_client.crypto_provider()),
        ("server-pinned", pinned_server.crypto_provider()),
    ] {
        assert!(
            std::ptr::eq(provider.secure_random, expected.secure_random),
            "{name} inherited the process-global provider"
        );
    }
    Ok(())
}

#[test]
#[ignore = "requires the owned file-role fixtures under NG_SFIO_TEST_PKI_DIR"]
fn constructors_require_complete_bounded_files_and_matching_identity(
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let root = PathBuf::from(std::env::var("NG_SFIO_TEST_PKI_DIR")?);
    let authority = |ca: &str, cert: &str, key: &str, password| {
        crate::client::authority(
            ProtocolVersions::new().enable_v12().enable_v13(),
            ServerNameVerification::SanExtOnly,
            &root.join(ca),
            &root.join(cert),
            &root.join(key),
            password,
        )
    };
    authority("ca.pem", "client-chain.pem", "client.key", None)?;
    authority("ca.pem", "client.pem", "client.sec1", None)?;
    authority(
        "ca.pem",
        "client.pem",
        "client.scrypt",
        Some("sfio-fixture"),
    )?;
    authority(
        "ca.pem",
        "client.pem",
        "client.encrypted",
        Some("sfio-fixture"),
    )?;
    for (ca, cert, key, expected) in [
        ("ca.trailing", "client.pem", "client.key", "framing"),
        ("ca.65", "client.pem", "client.key", "block count"),
        ("ca.large-der", "client.pem", "client.key", "decoded bytes"),
        ("ca.pem", "client.mixed", "client.key", "role"),
        ("ca.pem", "client.pem", "client.two-keys", "block count"),
        (
            "ca.pem",
            "client.pem",
            "client.too-large-key",
            "input exceeds",
        ),
        ("ca.pem", "client.pem", ".", "regular file"),
    ] {
        let error = authority(ca, cert, key, None)
            .err()
            .ok_or("unexpected PEM file admission")?;
        assert!(error.to_string().to_lowercase().contains(expected));
    }
    let wrong_password = authority("ca.pem", "client.pem", "client.encrypted", Some("wrong"));
    assert!(wrong_password.is_err());
    assert!(authority("ca.pem", "client.pem", "client.encrypted", None).is_err());
    assert!(authority("ca.pem", "client.pem", "server.key", None).is_err());
    let duplicate_peer = crate::server::self_signed(
        ProtocolVersions::v13_only(),
        &root.join("client-chain.pem"),
        &root.join("server.pem"),
        &root.join("server.key"),
        None,
    );
    assert!(duplicate_peer.is_err());
    Ok(())
}
