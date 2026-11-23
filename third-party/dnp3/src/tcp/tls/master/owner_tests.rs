//! Observe the client and peer TLS owners through an actual master shutdown.

use super::{MinTlsVersion, TlsClientConfig};
use crate::{
    app::{ConnectStrategy, NullListener},
    link::LinkErrorMode,
    master::{control::OwnedMaster, MasterBuilder, MasterChannelConfig},
    tcp::{ConnectOptions, EndpointList},
};
use sfio_rustls_config::{ClientNameVerification, ProtocolVersions};
use std::{env, error::Error, path::PathBuf, sync::Arc, time::Duration};
use tokio::{io::AsyncReadExt, net::TcpListener, time::timeout};
use tokio_rustls::{rustls::SignatureScheme, TlsAcceptor};

/// The master join releases its config and key after a real mutual TLS connection.
#[tokio::test]
#[ignore = "requires the owned CA, client and server fixtures under NG_SFIO_TEST_PKI_DIR"]
async fn joined_tls_master_releases_its_signing_key_and_peer_socket(
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let material =
        PathBuf::from(env::var_os("NG_SFIO_TEST_PKI_DIR").ok_or("missing fixture path")?);
    let client = TlsClientConfig::full_pki(
        Some("localhost".into()),
        &material.join("ca.pem"),
        &material.join("client.pem"),
        &material.join("client.encrypted"),
        Some("sfio-fixture"),
        MinTlsVersion::V13,
    )?;
    let client_config = Arc::downgrade(&client.config);
    let signing_key = {
        let resolved = client
            .config
            .client_auth_cert_resolver
            .resolve(&[], &[SignatureScheme::ECDSA_NISTP256_SHA256])
            .ok_or("client key did not resolve")?;
        Arc::downgrade(&resolved.key)
    };
    let peer = sfio_rustls_config::server::authority(
        ProtocolVersions::v13_only(),
        ClientNameVerification::None,
        &material.join("ca.pem"),
        &material.join("server.pem"),
        &material.join("server.key"),
        None,
    )?;
    let peer_resolver = Arc::downgrade(&peer.cert_resolver);
    let acceptor = TlsAcceptor::from(Arc::new(peer));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = listener.local_addr()?;
    let (mut builder, channel) = MasterBuilder::new(MasterChannelConfig::new(
        crate::link::EndpointAddress::try_new(1)?,
    ));
    builder.enable();
    let task = builder.into_tls(
        LinkErrorMode::Close,
        EndpointList::single(endpoint.to_string()).into_connect_handler_with_options(
            ConnectStrategy::default(),
            ConnectOptions::default(),
        ),
        NullListener::create(),
        client,
    );
    let mut owner = OwnedMaster::spawn_task(channel, task, tracing::Span::none());
    let handshake = timeout(Duration::from_secs(5), async move {
        let (socket, _) = listener.accept().await?;
        acceptor.accept(socket).await
    })
    .await;
    let client_alive = client_config.upgrade().is_some() && signing_key.upgrade().is_some();
    timeout(Duration::from_secs(5), owner.shutdown()).await??;
    let mut peer_io = handshake??;
    assert!(client_alive);
    assert!(peer_io.get_ref().1.peer_certificates().is_some());
    assert!(client_config.upgrade().is_none());
    assert!(signing_key.upgrade().is_none());
    let read = timeout(Duration::from_secs(5), peer_io.read(&mut [0u8; 1])).await??;
    assert_eq!(read, 0);
    // Established traffic can retire the server handshake verifier before socket close.
    drop(peer_io);
    assert!(peer_resolver.upgrade().is_none());
    println!("native_tls_owner_joined=true signer_retired=true peer_close=close_notify");
    Ok(())
}
