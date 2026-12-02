//! Bounded public-certificate upload preview for operator trust decisions.

pub(super) mod preview;

mod upload;

use crate::{
    capability::ObservationBody,
    middleware::RequestContext,
    rbac::has_permission,
    response::{error::WebError, WebResponse, WebResult},
    ManagementServices,
};
use actix_web::{
    http::{header, Method},
    web, HttpRequest, HttpResponse,
};
use ng_gateway_domain::{
    domain::capability::preview::CertificatePreviewContract,
    error::rbac::RBACError,
    ports::capability::{Observation, ObservationResponse},
    PermChecker,
};
use preview::CertificatePreview;
use upload::Upload;

pub(super) const ROUTER_PREFIX: &str = "/certificate";

pub(crate) fn configure_routes(cfg: &mut web::ServiceConfig) {
    cfg.route("/preview", web::post().to(preview));
}

pub(crate) async fn init_rbac_rules(
    router_prefix: &str,
    perm_checker: &dyn PermChecker,
) -> WebResult<(), RBACError> {
    perm_checker
        .register(
            Method::POST,
            format!("{router_prefix}{ROUTER_PREFIX}/preview"),
            Box::new(has_permission(CertificatePreviewContract.into())),
        )
        .await
}

/// Admit original host authority before consuming or parsing multipart input.
async fn preview(
    request: HttpRequest,
    payload: web::Payload,
    state: web::Data<ManagementServices>,
    context: RequestContext,
) -> WebResult<HttpResponse> {
    let publication = state
        .capabilities
        .admit_certificate_preview(Observation {
            principal: context.principal.ok_or(WebError::Unauthorized)?,
            received_at: context.received_at,
        })
        .await
        .map_err(WebError::from)?;
    let upload = Upload::read(request.headers(), payload, &publication).await?;
    let der = upload.der()?;
    let preview = CertificatePreview::parse(der.as_ref())?;
    publication.verify().await.map_err(WebError::from)?;
    let reply = publication
        .context()
        .respond(&WebResponse::ok(preview))
        .map_err(|cause| WebError::from(ng_gateway_domain::error::NGError::from(cause)))?;
    let response = ObservationResponse::new(reply, publication).map_err(WebError::from)?;
    ObservationBody::from(response).into_response(
        HttpResponse::Ok()
            .insert_header((header::CACHE_CONTROL, "no-store"))
            .insert_header((
                header::HeaderName::from_static("x-content-type-options"),
                "nosniff",
            )),
    )
}

#[cfg(test)]
mod tests {
    use super::{preview::CertificatePreview, upload::Upload};
    use base64::Engine as _;
    use ng_gateway_error::capability::CapabilityError;
    use ng_gateway_native::budget::HostBudgetProvider;
    use ng_gateway_runtime::admission::ByteBudget;
    use ng_gateway_sdk::{
        admission::{ByteBudget as SdkBudget, ByteLease},
        cancellation::Authority,
        capability::{Context, ResponseReservation},
    };
    use serde::Deserialize;
    use std::{
        sync::Arc,
        time::{Duration, Instant},
    };
    use tokio::sync::{OwnedSemaphorePermit, Semaphore};

    /// Tests deliberately own the wire observation, independently of the borrowed product view.
    #[derive(Deserialize)]
    struct ObservedPreview {
        subject: String,
        issuer: String,
        serial: String,
        dns_names: Vec<String>,
        not_before: String,
        not_after: String,
        valid_now: bool,
        sha256_hex: String,
        der_base64: String,
    }
    fn parse_preview(input: &[u8]) -> Result<ObservedPreview, Box<dyn std::error::Error>> {
        let publication = fixture_publication()?;
        let upload = Upload::fixture(input, &publication)?;
        let der = upload.der()?;
        let preview = CertificatePreview::parse(der.as_ref())?;
        Ok(serde_json::from_slice(&serde_json::to_vec(&preview)?)?)
    }

    /// Decoder fixtures retain an actual original context; persistent host authority is tested in Core.
    struct Publication(Context, ByteBudget);
    #[async_trait::async_trait]
    impl ng_gateway_domain::ports::capability::ObservationPublication for Publication {
        /// This parsing-only fixture has no host executor and refuses native submission.
        fn spawn_blocking(
            self: Arc<Self>,
            _work: ng_gateway_runtime::admission::blocking::BlockingWork,
        ) -> ng_gateway_domain::error::NGResult<
            ng_gateway_runtime::admission::future::AdmittedFuture<
                'static,
                ng_gateway_domain::error::NGResult<()>,
            >,
        > {
            Err(ng_gateway_domain::error::NGError::ServiceUnavailable)
        }

        fn context(&self) -> &Context {
            &self.0
        }
        fn host_budget(&self) -> &ByteBudget {
            &self.1
        }
        fn check(&self) -> ng_gateway_domain::error::NGResult<()> {
            self.0.check().map_err(Into::into)
        }
        async fn verify(&self) -> ng_gateway_domain::error::NGResult<()> {
            self.check()
        }
        fn revoked(
            self: Arc<Self>,
        ) -> ng_gateway_domain::error::NGResult<
            ng_gateway_runtime::admission::future::AdmittedFuture<'static, ()>,
        > {
            let budget = self.host_budget().clone();
            ng_gateway_runtime::admission::future::AdmittedFuture::new(
                &budget,
                move || async move {
                    tokio::select! {
                        _ = self.0.cancellation().cancelled() => {},
                        _ = tokio::time::sleep_until(self.0.deadline().into()) => {},
                    }
                },
            )
            .ok_or_else(|| {
                ng_gateway_domain::error::NGError::ResourceExhausted(
                    "publication revocation future".into(),
                )
            })
        }
    }
    fn fixture_publication() -> Result<
        Arc<dyn ng_gateway_domain::ports::capability::ObservationPublication>,
        Box<dyn std::error::Error>,
    > {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(
                root.checked_add(16 * 1024 * 1024)
                    .expect("test quota total"),
            )
            .expect("test budget admission")
        };
        let count = Arc::new(Semaphore::new(1));
        let sdk_budget = HostBudgetProvider::retained_sdk(&budget)?;
        let context = Context::new(
            Instant::now() + Duration::from_secs(30),
            Authority::new(sdk_budget.clone())?,
            Arc::new(PreviewReservation {
                budget: sdk_budget,
                _count: count.try_acquire_owned()?,
            }),
        )?;
        Ok(Arc::new(Publication(context, budget)))
    }

    /// The real SDK output owns this exact aggregate and operation permit through its last alias.
    struct PreviewReservation {
        budget: SdkBudget,
        _count: OwnedSemaphorePermit,
    }
    impl ResponseReservation for PreviewReservation {
        fn response_limit(&self) -> usize {
            512 * 1024
        }
        fn allocation_budget(&self) -> &SdkBudget {
            &self.budget
        }
        fn reserve_response(&self, size: usize) -> Result<ByteLease, CapabilityError> {
            self.budget
                .reserve(size)
                .ok_or(CapabilityError::ResourceExhausted {
                    resource: "preview original fixture",
                })
        }
    }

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
            assert_eq!(preview.sha256_hex, ng_gateway_utils::hash::sha256_hex(&der));
        }
        let pem = format!("\n{}\n", generated.cert.pem());
        assert!(parse_preview(pem.as_bytes())?.valid_now);
        Ok(())
    }
    /// Historical expired dates remain preview facts even when a native validation profile differs.
    #[test]
    fn preview_preserves_historical_time_name_and_raw_serial_representation(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut parameters = rcgen::CertificateParams::new(vec!["ied.example".to_string()])?;
        parameters.not_before = rcgen::date_time_ymd(1960, 1, 2);
        parameters.not_after = rcgen::date_time_ymd(1961, 12, 3);
        parameters.serial_number = Some(rcgen::SerialNumber::from(0x8001u64));
        parameters.distinguished_name = rcgen::DistinguishedName::new();
        parameters
            .distinguished_name
            .push(rcgen::DnType::OrganizationName, "Example");
        parameters
            .distinguished_name
            .push(rcgen::DnType::CommonName, "Gateway, +中文");
        let key = rcgen::KeyPair::generate()?;
        let certificate = parameters.self_signed(&key)?;
        let preview = parse_preview(certificate.der().as_ref())?;
        let shared =
            ng_gateway_pki::certificate::CertificateView::parse(certificate.der().as_ref())?;
        let validity = shared.validity()?;
        assert_eq!(
            validity.not_before.timestamp(),
            parameters.not_before.unix_timestamp()
        );
        assert_eq!(
            validity.not_after.timestamp(),
            parameters.not_after.unix_timestamp()
        );
        assert!(validity.not_before.timestamp() < 0);
        assert_eq!(preview.subject, "O=Example, CN=Gateway, +中文");
        assert_eq!(preview.issuer, preview.subject);
        assert_eq!(preview.serial, "00:80:01");
        assert_eq!(preview.not_before, "Jan  2 00:00:00 1960 +00:00");
        assert_eq!(preview.not_after, "Dec  3 00:00:00 1961 +00:00");
        assert!(!preview.valid_now);
        assert_eq!(preview.dns_names, vec!["ied.example"]);
        assert_eq!(
            base64::engine::general_purpose::STANDARD.decode(preview.der_base64)?,
            certificate.der().as_ref()
        );
        Ok(())
    }

    /// Compare the complete borrowed wire representation with the independently owned old parser.
    #[test]
    fn borrowed_preview_matches_owned_name_and_san_representations(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut parameters = rcgen::CertificateParams::new(vec!["ied.example".to_string()])?;
        parameters
            .subject_alt_names
            .push(rcgen::SanType::URI("urn:ng:preview:unit".try_into()?));
        parameters
            .subject_alt_names
            .push(rcgen::SanType::IpAddress("192.0.2.7".parse()?));
        parameters
            .subject_alt_names
            .push(rcgen::SanType::IpAddress("2001:db8::7".parse()?));
        parameters.distinguished_name.push(
            rcgen::DnType::CommonName,
            rcgen::DnValue::BmpString("中文, +".try_into()?),
        );
        parameters.distinguished_name.push(
            rcgen::DnType::CustomDnType(vec![1, 2, 3, 4]),
            rcgen::DnValue::UniversalString("AB".try_into()?),
        );
        let key = rcgen::KeyPair::generate()?;
        let certificate = parameters.self_signed(&key)?;
        let der = certificate.der();
        let (_, old) = x509_parser::parse_x509_certificate(der.as_ref())?;
        let preview = CertificatePreview::parse(der.as_ref())?;
        let wire = serde_json::to_value(&preview)?;
        assert_eq!(wire["subject"], old.subject().to_string());
        assert_eq!(wire["issuer"], old.issuer().to_string());
        assert_eq!(wire["serial"], old.raw_serial_as_string());
        assert_eq!(wire["not_before"], old.validity().not_before.to_string());
        assert_eq!(wire["not_after"], old.validity().not_after.to_string());
        assert_eq!(
            wire["application_uris"],
            serde_json::json!(["urn:ng:preview:unit"])
        );
        assert_eq!(wire["dns_names"], serde_json::json!(["ied.example"]));
        assert_eq!(
            wire["ip_addresses"],
            serde_json::json!(["192.0.2.7", "2001:db8::7"])
        );
        assert_eq!(
            wire["sha256_hex"],
            ng_gateway_utils::hash::sha256_hex(der.as_ref())
        );
        assert_eq!(
            wire["der_base64"],
            base64::engine::general_purpose::STANDARD.encode(der)
        );
        Ok(())
    }

    /// Quota refusal and final JSON aliases use the same actual context, byte pool and count owner.
    #[test]
    fn borrowed_preview_response_refuses_and_recovers_in_its_original_domain(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let generated = rcgen::generate_simple_self_signed(vec!["ied.example".into()])?;
        let preview = CertificatePreview::parse(generated.cert.der().as_ref())?;
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        };
        let count = Arc::new(Semaphore::new(1));
        let sdk = HostBudgetProvider::retained_sdk(&budget)?;
        let control = budget.used_bytes();
        let context = Context::new(
            Instant::now() + Duration::from_secs(30),
            Authority::new(sdk.clone())?,
            Arc::new(PreviewReservation {
                budget: sdk,
                _count: Arc::clone(&count).try_acquire_owned()?,
            }),
        )?;
        let context_charge = budget.used_bytes();
        let blocker = budget
            .reserve(budget.limit() - context_charge)
            .ok_or("fixture quota unavailable")?;
        assert!(matches!(
            context.respond(&preview),
            Err(CapabilityError::ResourceExhausted { .. })
        ));
        assert_eq!(budget.used_bytes(), budget.limit());
        assert_eq!(count.available_permits(), 0);
        drop(blocker);
        // Charge the complete encoded body through its final backing alias.
        let reply = context.respond(&preview)?;
        let bytes = bytes::Bytes::from(reply);
        let retained_bytes = bytes.len();
        assert_eq!(budget.used_bytes(), context_charge + retained_bytes);
        let alias = bytes.slice(1..bytes.len() - 1);
        drop(context);
        drop(bytes);
        assert_eq!(budget.used_bytes(), retained_bytes + control);
        assert_eq!(count.available_permits(), 0);
        drop(alias);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        assert_eq!(count.available_permits(), 1);
        Ok(())
    }
    /// Exercise the maintained multipart parser with actual chunk boundaries and original credit.
    async fn form_upload(
        data: Vec<u8>,
        chunk_size: usize,
        publication: &Arc<dyn ng_gateway_domain::ports::capability::ObservationPublication>,
    ) -> Result<Upload, Box<dyn std::error::Error>> {
        let request = actix_web::test::TestRequest::post()
            .insert_header((
                actix_web::http::header::CONTENT_TYPE,
                "multipart/form-data; boundary=ng-preview-test",
            ))
            .to_http_request();
        let chunks = data
            .chunks(chunk_size)
            .map(|part| {
                Ok::<_, actix_web::error::PayloadError>(bytes::Bytes::copy_from_slice(part))
            })
            .collect::<Vec<_>>();
        let stream: std::pin::Pin<
            Box<
                dyn futures_util::Stream<
                    Item = Result<bytes::Bytes, actix_web::error::PayloadError>,
                >,
            >,
        > = Box::pin(futures_util::stream::iter(chunks));
        let mut payload = actix_web::dev::Payload::from(stream);
        let payload = <actix_web::web::Payload as actix_web::FromRequest>::from_request(
            &request,
            &mut payload,
        )
        .await?;
        Ok(Upload::read(request.headers(), payload, publication).await?)
    }

    /// Build a wire fixture independently of the multipart implementation under test.
    fn form_bytes(file: &[u8], parameters: &str) -> Vec<u8> {
        let mut body = format!("--ng-preview-test\r\nContent-Disposition: form-data; name=\"file\"; filename=\"certificate.der\"{parameters}\r\nContent-Type: application/octet-stream\r\n\r\n").into_bytes();
        body.extend_from_slice(file);
        body.extend_from_slice(b"\r\n--ng-preview-test--\r\n");
        body
    }

    /// DER is borrowed and PEM has one admitted decoded owner; both retire in the original domain.
    #[actix_web::test]
    async fn multipart_der_pem_and_dense_parameters_keep_original_credit(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let generated = rcgen::generate_simple_self_signed(vec!["ied.example".into()])?;
        let publication = fixture_publication()?;
        let budget = publication.host_budget().clone();
        let context_bytes = budget.used_bytes();
        let parameters = "; a=b".repeat(2048);
        for file in [
            generated.cert.der().as_ref().to_vec(),
            generated.cert.pem().into_bytes(),
        ] {
            let upload = form_upload(form_bytes(&file, &parameters), 7, &publication).await?;
            assert_eq!(
                budget.used_bytes(),
                context_bytes + ng_gateway_domain::domain::capability::preview::CertificatePreviewContract::MAX_UPLOAD_BYTES

            );
            let der = upload.der()?;
            assert_eq!(der.as_ref(), generated.cert.der().as_ref());
            let _facts = CertificatePreview::parse(der.as_ref())?;
            drop(der);
            drop(upload);
            assert_eq!(budget.used_bytes(), context_bytes);
        }
        println!(
            "MULTIPART_DISPOSITION_PARAM_BYTES={}",
            std::mem::size_of::<actix_web::http::header::DispositionParam>()
        );
        drop(publication);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// Parser scratch exhaustion destroys partial input and a healthy request reuses the same domain.
    #[actix_web::test]
    async fn multipart_work_refusal_and_decode_refusal_recover_without_a_new_domain(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let generated = rcgen::generate_simple_self_signed(vec!["ied.example".into()])?;
        let publication = fixture_publication()?;
        let budget = publication.host_budget().clone();
        let context_bytes = budget.used_bytes();
        let held = budget
            .reserve(budget.limit() - context_bytes - 280 * 1024)
            .ok_or("fixture scratch quota")?;
        assert!(form_upload(
            form_bytes(generated.cert.der().as_ref(), ""),
            3,
            &publication
        )
        .await
        .is_err());
        assert_eq!(budget.used_bytes(), context_bytes + held.bytes());
        drop(held);
        let file = form_upload(
            form_bytes(generated.cert.pem().as_bytes(), ""),
            11,
            &publication,
        )
        .await?;
        let baseline = budget.used_bytes();
        let held = budget
            .reserve(budget.limit() - baseline)
            .ok_or("fixture PEM quota")?;
        assert!(file.der().is_err());
        assert_eq!(budget.used_bytes(), baseline + held.bytes());
        drop(held);
        let der = file.der()?;
        assert_eq!(der.as_ref(), generated.cert.der().as_ref());
        drop(der);
        drop(file);
        assert_eq!(budget.used_bytes(), context_bytes);
        drop(publication);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    /// A pending raw upload is cancelled by its original context without detached parsing work.
    #[actix_web::test]
    async fn pending_multipart_cancellation_releases_original_input_credit(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let publication = fixture_publication()?;
        let budget = publication.host_budget().clone();
        let context_bytes = budget.used_bytes();
        let request = actix_web::test::TestRequest::post()
            .insert_header((
                actix_web::http::header::CONTENT_TYPE,
                "multipart/form-data; boundary=ng-preview-test",
            ))
            .to_http_request();
        let stream: std::pin::Pin<
            Box<
                dyn futures_util::Stream<
                    Item = Result<bytes::Bytes, actix_web::error::PayloadError>,
                >,
            >,
        > = Box::pin(futures_util::stream::pending());
        let mut payload = actix_web::dev::Payload::from(stream);
        let payload = <actix_web::web::Payload as actix_web::FromRequest>::from_request(
            &request,
            &mut payload,
        )
        .await?;
        {
            let read = Upload::read(request.headers(), payload, &publication);
            tokio::pin!(read);
            tokio::select! {
                result = &mut read => return Err(format!("pending upload completed unexpectedly: {}", result.is_ok()).into()),
                _ = tokio::time::sleep(Duration::from_millis(10)) => {},
            }
            assert!(budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
            publication.context().cancellation().cancel();
            assert!(tokio::time::timeout(Duration::from_secs(1), read)
                .await?
                .is_err());
        }
        assert_eq!(budget.used_bytes(), context_bytes);
        drop(publication);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
    /// A legitimate certificate near the64KiB boundary remains usable in DER and PEM form.
    #[actix_web::test]
    async fn large_public_certificate_remains_usable_with_the_original_limits(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut parameters = rcgen::CertificateParams::new(vec!["ied.example".to_string()])?;
        parameters
            .custom_extensions
            .push(rcgen::CustomExtension::from_oid_content(
                &[1, 2, 3, 4],
                vec![0; 60 * 1024],
            ));
        let key = rcgen::KeyPair::generate()?;
        let certificate = parameters.self_signed(&key)?;
        assert!(certificate.der().len() > 60 * 1024);
        assert!(certificate.der().len() < 64 * 1024);
        let publication = fixture_publication()?;
        let budget = publication.host_budget().clone();
        let context_bytes = budget.used_bytes();
        for file in [
            certificate.der().as_ref().to_vec(),
            certificate.pem().into_bytes(),
        ] {
            let upload = form_upload(form_bytes(&file, ""), 1021, &publication).await?;
            let der = upload.der()?;
            let preview = CertificatePreview::parse(der.as_ref())?;
            let reply = publication.context().respond(&preview)?;
            assert!(reply.as_ref().len() > 80 * 1024);
            drop(reply);
            drop(der);
            drop(upload);
            assert_eq!(budget.used_bytes(), context_bytes);
        }
        drop(publication);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
