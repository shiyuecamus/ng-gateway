//! Bounded public-certificate upload preview for operator trust decisions.

use crate::rbac::{has_any_role, has_resource_operation, has_scope};
use actix_multipart::Multipart;
use actix_web::{http::Method, web};
use base64::Engine as _;
use futures::StreamExt;
use ng_gateway_common::permission::NGPermChecker;
use ng_gateway_error::{rbac::RBACError, web::WebError, WebResult};
use ng_gateway_models::{
    constants::SYSTEM_ADMIN_ROLE_CODE,
    enums::common::{EntityType, Operation},
    rbac::PermRule,
    web::WebResponse,
    PermChecker,
};
use serde::Serialize;
use std::net::{Ipv4Addr, Ipv6Addr};
use x509_parser::{extensions::GeneralName, parse_x509_certificate, pem::parse_x509_pem};

pub(super) const ROUTER_PREFIX: &str = "/certificate";
const MAX_UPLOAD_BYTES: usize = 128 * 1024;
const MAX_DER_BYTES: usize = 64 * 1024;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CertificatePreview {
    subject: String,
    issuer: String,
    serial: String,
    application_uris: Vec<String>,
    dns_names: Vec<String>,
    ip_addresses: Vec<String>,
    not_before: String,
    not_after: String,
    valid_now: bool,
    sha256_hex: String,
    der_base64: String,
}

impl CertificatePreview {
    pub(super) fn sha256_hex(&self) -> &str {
        &self.sha256_hex
    }
}

pub(crate) fn configure_routes(cfg: &mut web::ServiceConfig) {
    cfg.route("/preview", web::post().to(preview));
}

pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &NGPermChecker,
) -> WebResult<(), RBACError> {
    perm_checker
        .register(
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/preview"),
            has_any_role(&[SYSTEM_ADMIN_ROLE_CODE])?
                .or(has_resource_operation(EntityType::App, Operation::Write)?)
                .or(has_resource_operation(
                    EntityType::Channel,
                    Operation::Write,
                )?)
                .or(has_scope("certificate:preview")?),
        )
        .await
}

async fn preview(mut multipart: Multipart) -> WebResult<WebResponse<CertificatePreview>> {
    let mut field = multipart
        .next()
        .await
        .ok_or_else(|| WebError::BadRequest("Certificate file is required".into()))??;
    let mut bytes = Vec::new();
    while let Some(chunk) = field.next().await {
        let chunk = chunk?;
        if bytes.len().saturating_add(chunk.len()) > MAX_UPLOAD_BYTES {
            return Err(WebError::BadRequest(
                "Certificate upload is too large".into(),
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    drop(field);
    if multipart.next().await.is_some() {
        return Err(WebError::BadRequest(
            "Exactly one certificate file is required".into(),
        ));
    }
    Ok(WebResponse::ok(parse_preview(&bytes)?))
}

pub(super) fn parse_preview(input: &[u8]) -> WebResult<CertificatePreview> {
    let pem_start = input
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(input.len());
    let pem_content = &input[pem_start..];
    let der = if pem_content.starts_with(b"-----BEGIN CERTIFICATE-----") {
        let (remainder, pem) = parse_x509_pem(pem_content)
            .map_err(|_| WebError::BadRequest("Invalid certificate PEM".into()))?;
        if !remainder.iter().all(u8::is_ascii_whitespace) || pem.label != "CERTIFICATE" {
            return Err(WebError::BadRequest(
                "Upload exactly one public CERTIFICATE block".into(),
            ));
        }
        pem.contents
    } else {
        // DER is binary. Its signature may legitimately end in an ASCII
        // whitespace octet; trimming it corrupts the certificate.
        input.to_vec()
    };
    if der.is_empty() || der.len() > MAX_DER_BYTES {
        return Err(WebError::BadRequest(
            "Certificate DER size is invalid".into(),
        ));
    }
    let (remainder, certificate) = parse_x509_certificate(&der)
        .map_err(|_| WebError::BadRequest("Invalid X.509 certificate".into()))?;
    if !remainder.is_empty() {
        return Err(WebError::BadRequest(
            "Trailing data after certificate".into(),
        ));
    }
    let mut application_uris = Vec::new();
    let mut dns_names = Vec::new();
    let mut ip_addresses = Vec::new();
    if let Some(san) = certificate
        .subject_alternative_name()
        .map_err(|_| WebError::BadRequest("Invalid certificate SAN extension".into()))?
    {
        for name in &san.value.general_names {
            match name {
                GeneralName::URI(uri) => application_uris.push((*uri).to_owned()),
                GeneralName::DNSName(name) => dns_names.push((*name).to_owned()),
                GeneralName::IPAddress(bytes) => match bytes.len() {
                    4 => ip_addresses
                        .push(Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3]).to_string()),
                    16 => {
                        let octets: [u8; 16] = (*bytes)
                            .try_into()
                            .map_err(|_| WebError::BadRequest("Invalid IPv6 SAN length".into()))?;
                        ip_addresses.push(Ipv6Addr::from(octets).to_string());
                    }
                    _ => return Err(WebError::BadRequest("Invalid IP SAN length".into())),
                },
                _ => {}
            }
        }
    }
    Ok(CertificatePreview {
        subject: certificate.subject().to_string(),
        issuer: certificate.issuer().to_string(),
        serial: certificate.raw_serial_as_string(),
        application_uris,
        dns_names,
        ip_addresses,
        not_before: certificate.validity().not_before.to_string(),
        not_after: certificate.validity().not_after.to_string(),
        valid_now: certificate.validity().is_valid(),
        sha256_hex: ng_gateway_utils::hash::sha256_bytes(&der),
        der_base64: base64::engine::general_purpose::STANDARD.encode(der),
    })
}

#[cfg(test)]
mod tests {
    use super::parse_preview;
    use base64::Engine as _;

    #[test]
    fn preview_accepts_one_public_certificate_and_rejects_key_or_trailing_data(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let generated = rcgen::generate_simple_self_signed(vec!["ied.example".into()])?;
        let der = generated.cert.der();
        let from_der = parse_preview(der.as_ref())?;
        let from_pem = parse_preview(generated.cert.pem().as_bytes())?;
        assert_eq!(from_der.sha256_hex, from_pem.sha256_hex);
        assert_eq!(from_pem.dns_names, vec!["ied.example"]);
        assert!(from_pem.valid_now);
        assert_eq!(
            base64::engine::general_purpose::STANDARD.decode(from_pem.der_base64)?,
            der.as_ref()
        );
        assert!(parse_preview(generated.signing_key.serialize_pem().as_bytes()).is_err());
        let mut extra = der.as_ref().to_vec();
        extra.extend_from_slice(b"extra");
        assert!(parse_preview(&extra).is_err());
        Ok(())
    }

    #[test]
    fn preview_never_trims_binary_der_signature_octets() -> Result<(), Box<dyn std::error::Error>> {
        let generated = rcgen::generate_simple_self_signed(vec!["ied.example".into()])?;
        let original = generated.cert.der();
        for final_octet in [0x09, 0x0a, 0x0d, 0x20] {
            let mut der = original.as_ref().to_vec();
            let signature_end = der.last_mut().ok_or("empty generated certificate")?;
            *signature_end = final_octet;
            let preview = parse_preview(&der)?;
            assert_eq!(
                base64::engine::general_purpose::STANDARD.decode(preview.der_base64)?,
                der
            );
            assert_eq!(
                preview.sha256_hex,
                ng_gateway_utils::hash::sha256_bytes(&der)
            );
        }
        let pem = format!("\n{}\n", generated.cert.pem());
        assert!(parse_preview(pem.as_bytes())?.valid_now);
        Ok(())
    }
}
