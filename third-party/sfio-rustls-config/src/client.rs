use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{CertificateError, DigitallySignedStruct, Error, RootCertStore, SignatureScheme};
use std::path::Path;
use std::sync::Arc;

use crate::name::ServerNameVerification;
use crate::pem::{self, CERTIFICATE_COUNT};
use crate::ProtocolVersions;

/// Create a client configuration based on a verifier that allows self-signed certificates
pub fn self_signed(
    versions: ProtocolVersions,
    peer_cert_path: &Path,
    local_cert_path: &Path,
    private_key_path: &Path,
    private_key_password: Option<&str>,
) -> Result<rustls::ClientConfig, crate::Error> {
    let peer_cert = pem::read_one_cert(peer_cert_path)?;
    let client_cert = pem::read_one_cert(local_cert_path)?;
    let provider = Arc::new(crate::default_crypto_provider());
    let identity = pem::read_identity(
        vec![client_cert],
        private_key_path,
        private_key_password,
        &provider,
    )?;
    let verifier =
        crate::self_signed::SelfSignedVerifier::create(peer_cert, Arc::clone(&provider))?;

    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(versions.versions())?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_client_cert_resolver(identity);

    Ok(config)
}

/// Create a client configuration based on a chain verifier with custom name verification
pub fn authority(
    versions: ProtocolVersions,
    name_verification: ServerNameVerification,
    ca_cert_path: &Path,
    local_cert_path: &Path,
    private_key_path: &Path,
    private_key_password: Option<&str>,
) -> Result<rustls::ClientConfig, crate::Error> {
    let ca_certs = pem::read_certificates(ca_cert_path, CERTIFICATE_COUNT)?;
    let cert_chain = pem::read_certificates(local_cert_path, CERTIFICATE_COUNT)?;
    let provider = Arc::new(crate::default_crypto_provider());
    let identity = pem::read_identity(
        cert_chain,
        private_key_path,
        private_key_password,
        &provider,
    )?;
    let verifier = {
        let mut root_cert_store = RootCertStore::empty();
        for cert in ca_certs {
            root_cert_store.add(cert)?;
        }
        WebPkiServerVerifier::builder_with_provider(
            Arc::new(root_cert_store),
            Arc::clone(&provider),
        )
        .build()?
    };

    let verifier = ModifiedNameVerifier {
        base_verifier: verifier,
        mode: name_verification,
    };

    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(versions.versions())?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_client_cert_resolver(identity);

    Ok(config)
}

/// Compile admitted CA, client-chain and private-key PEM using strict SAN verification.
///
/// Callers own the input byte budget and the lifetime of the compiled configuration.
pub fn authority_pem(
    versions: ProtocolVersions,
    ca_pem: &[u8],
    client_pem: &[u8],
    key_pem: &[u8],
) -> Result<rustls::ClientConfig, crate::Error> {
    let mut roots = RootCertStore::empty();
    for certificate in pem::certificates(ca_pem, CERTIFICATE_COUNT)? {
        roots.add(certificate)?;
    }
    let chain = pem::certificates(client_pem, CERTIFICATE_COUNT)?;
    let provider = Arc::new(crate::default_crypto_provider());
    let key = pem::parse_key(key_pem, None)?;
    let identity = pem::identity(chain, key, &provider)?;
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(versions.versions())?
        .with_root_certificates(roots)
        .with_client_cert_resolver(identity);
    config.resumption = rustls::client::Resumption::disabled();
    config.cert_compressors.clear();
    config.cert_decompressors.clear();
    Ok(config)
}

#[derive(Debug)]
struct ModifiedNameVerifier {
    base_verifier: Arc<dyn ServerCertVerifier>,
    mode: ServerNameVerification,
}

impl ServerCertVerifier for ModifiedNameVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let res = self.base_verifier.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        );

        match res {
            Err(Error::InvalidCertificate(CertificateError::NotValidForName))
            | Err(Error::InvalidCertificate(CertificateError::NotValidForNameContext { .. })) => {
                match self.mode {
                    ServerNameVerification::SanExtOnly => {}
                    ServerNameVerification::SanOrCommonName => {
                        // we have to reparse w/ rx509 to get the common name
                        crate::common_name::verify_name_from_subject(end_entity, server_name)?;
                        return Ok(ServerCertVerified::assertion());
                    }
                    ServerNameVerification::DisableNameVerification => {
                        return Ok(ServerCertVerified::assertion())
                    }
                }
            }
            _ => {}
        }

        res
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.base_verifier
            .verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.base_verifier
            .verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.base_verifier.supported_verify_schemes()
    }
}
