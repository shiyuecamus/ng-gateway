use sfio_rustls_config::ServerNameVerification;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;
use std::sync::Arc;

use crate::tcp::tls::{CertificateMode, MinTlsVersion, TlsError};
use crate::util::phys::PhysLayer;

use tokio::net::TcpStream;
use tokio_rustls::rustls;
use tokio_rustls::rustls::pki_types::{IpAddr, ServerName};

#[cfg(feature = "unstable")]
use {
    std::sync::atomic::{AtomicBool, Ordering},
    tokio_rustls::rustls::{client::ResolvesClientCert, sign::CertifiedKey, SignatureScheme},
};

#[cfg(all(test, feature = "unstable"))]
mod owner_tests;

/// TLS configuration for a client
pub struct TlsClientConfig {
    // server name used in SNI - if and only if it's a DNS name, does nothing for IP
    server_name: ServerName<'static>,
    config: Arc<rustls::ClientConfig>,
    #[cfg(feature = "unstable")]
    mutual_authentication: bool,
    #[cfg(feature = "unstable")]
    _material_owner: Option<Arc<dyn Send + Sync>>,
}

impl TlsClientConfig {
    /// Legacy method for creating a client TLS configuration
    #[deprecated(
        since = "1.4.1",
        note = "Please use `full_pki` or `self_signed` instead"
    )]
    pub fn new(
        server_name: &str,
        peer_cert_path: &Path,
        local_cert_path: &Path,
        private_key_path: &Path,
        password: Option<&str>,
        min_tls_version: MinTlsVersion,
        certificate_mode: CertificateMode,
    ) -> Result<Self, TlsError> {
        match certificate_mode {
            CertificateMode::AuthorityBased => Self::full_pki(
                Some(server_name.to_string()),
                peer_cert_path,
                local_cert_path,
                private_key_path,
                password,
                min_tls_version,
            ),
            CertificateMode::SelfSigned => Self::self_signed(
                peer_cert_path,
                local_cert_path,
                private_key_path,
                password,
                min_tls_version,
            ),
        }
    }

    /// Create a TLS client configuration that expects a full PKI with an authority, and possibly
    /// intermediate CA certificates.
    ///
    /// If `server_subject_name` is specified, than the client will verify that the name is present in the
    /// SAN extension or in the Common Name of the client certificate.
    ///
    /// If `server_subject_name` is set to None, then no server name validation is performed, and
    /// any authenticated server is allowed.
    pub fn full_pki(
        server_subject_name: Option<String>,
        peer_cert_path: &Path,
        local_cert_path: &Path,
        private_key_path: &Path,
        password: Option<&str>,
        min_tls_version: MinTlsVersion,
    ) -> Result<Self, TlsError> {
        let (name_verifier, server_name) = match server_subject_name {
            None => (
                ServerNameVerification::DisableNameVerification,
                ServerName::IpAddress(IpAddr::V4(Ipv4Addr::UNSPECIFIED.into())),
            ),
            Some(x) => {
                let server_name: ServerName<'static> = ServerName::try_from(x)?;
                (ServerNameVerification::SanOrCommonName, server_name)
            }
        };

        let config = sfio_rustls_config::client::authority(
            min_tls_version.into(),
            name_verifier,
            peer_cert_path,
            local_cert_path,
            private_key_path,
            password,
        )?;

        Ok(Self {
            server_name,
            config: Arc::new(config),
            #[cfg(feature = "unstable")]
            mutual_authentication: false,
            #[cfg(feature = "unstable")]
            _material_owner: None,
        })
    }

    /// Create a TLS client configuration that expects the client to present a single certificate.
    ///
    /// In lieu of performing server subject name validation, the client validates:
    ///
    /// 1) That the server presents a single certificate
    /// 2) That the certificate is a byte-for-byte match with the one loaded in `peer_cert_path`.
    /// 3) That the certificate's Validity (not before / not after) is currently valid.
    ///
    pub fn self_signed(
        peer_cert_path: &Path,
        local_cert_path: &Path,
        private_key_path: &Path,
        password: Option<&str>,
        min_tls_version: MinTlsVersion,
    ) -> Result<Self, TlsError> {
        let config = sfio_rustls_config::client::self_signed(
            min_tls_version.into(),
            peer_cert_path,
            local_cert_path,
            private_key_path,
            password,
        )?;

        Ok(Self {
            //  it doesn't matter what we put here, it just needs to be an IP so that the client won't send an SNI extension
            server_name: ServerName::IpAddress(IpAddr::V4(Ipv4Addr::UNSPECIFIED.into())),
            config: Arc::new(config),
            #[cfg(feature = "unstable")]
            mutual_authentication: false,
            #[cfg(feature = "unstable")]
            _material_owner: None,
        })
    }

    /// Compile pre-admitted PEM for an explicitly named, mutually authenticated peer.
    #[cfg(feature = "unstable")]
    pub fn authority_pem(
        server_name: ServerName<'static>,
        ca: &[u8],
        client_chain: &[u8],
        private_key: &[u8],
        minimum: MinTlsVersion,
    ) -> Result<Self, TlsError> {
        let config = sfio_rustls_config::client::authority_pem(
            minimum.into(),
            ca,
            client_chain,
            private_key,
        )?;
        Ok(Self {
            server_name,
            config: Arc::new(config),
            mutual_authentication: true,
            _material_owner: None,
        })
    }

    /// Share immutable crypto state and retain the host material receipt with the native attempt.
    #[cfg(feature = "unstable")]
    pub fn retain_material(&self, owner: Arc<dyn Send + Sync>) -> Self {
        Self {
            server_name: self.server_name.clone(),
            config: Arc::clone(&self.config),
            mutual_authentication: self.mutual_authentication,
            _material_owner: Some(owner),
        }
    }

    pub(crate) async fn handle_connection(
        &mut self,
        socket: TcpStream,
        endpoint: &SocketAddr,
    ) -> Option<PhysLayer> {
        let config = Arc::clone(&self.config);
        #[cfg(feature = "unstable")]
        let (config, evidence) = if self.mutual_authentication {
            let mut attempt = (*config).clone();
            let evidence = Arc::new(MutualAuthentication {
                delegate: Arc::clone(&attempt.client_auth_cert_resolver),
                requested: AtomicBool::new(false),
            });
            let resolver = Arc::clone(&evidence);
            attempt.client_auth_cert_resolver = resolver;
            (Arc::new(attempt), Some(evidence))
        } else {
            (config, None)
        };
        let connector = tokio_rustls::TlsConnector::from(config);
        match connector.connect(self.server_name.clone(), socket).await {
            Err(err) => {
                tracing::warn!("failed to establish TLS session with {endpoint}: {err}");
                None
            }
            Ok(stream) => {
                #[cfg(feature = "unstable")]
                if evidence.is_some_and(|auth| !auth.requested.load(Ordering::Acquire)) {
                    tracing::warn!("DNP3 TLS peer did not request the configured client identity");
                    return None;
                }
                Some(PhysLayer::tls(stream.into()))
            }
        }
    }
}

#[cfg(feature = "unstable")]
#[derive(Debug)]
struct MutualAuthentication {
    delegate: Arc<dyn ResolvesClientCert>,
    requested: AtomicBool,
}

#[cfg(feature = "unstable")]
impl ResolvesClientCert for MutualAuthentication {
    fn resolve(&self, roots: &[&[u8]], schemes: &[SignatureScheme]) -> Option<Arc<CertifiedKey>> {
        let identity = self.delegate.resolve(roots, schemes);
        if identity.is_some() {
            self.requested.store(true, Ordering::Release);
        }
        identity
    }

    fn has_certs(&self) -> bool {
        self.delegate.has_certs()
    }
}
