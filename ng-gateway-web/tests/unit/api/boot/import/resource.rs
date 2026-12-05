//! Workbook producer bounds and HTTP worker retirement, independent of a Gateway.

use super::tests::workbook;
use crate::{
    api::boot::{
        device::fixture::{arrival, web_owner, OwnedSystem},
        import::{transport::Service, ExportBody},
    },
    response::{error::WebError, WebResult},
};
use actix_multipart::Multipart;
use actix_web::{http::header, test as http_test, FromRequest};
use bytes::Bytes;
use http_test::TestRequest;
use ng_gateway_domain::{
    domain::{
        driver::TemplateQuery, resource_quota::web_template_transport::WebTemplateQuotaSource,
    },
    settings::TemplateImport,
};
use ng_gateway_sdk::ui_schema::{
    workbook::TemplateReadLimits, DriverSchemas, FlattenEntity, TemplateMetadata,
};
use std::{
    error::Error,
    io::ErrorKind as StdErrorKind,
    sync::{mpsc, Arc},
    time::{Duration, Instant},
};
use tokio::{sync::oneshot, time};

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

pub(super) fn policy() -> TemplateImport {
    TemplateImport {
        max_jobs: 1,
        capacity_bytes: 2 * 1024 * 1024,
        max_export_bytes: 1024 * 1024,
        limits: TemplateReadLimits {
            max_file_bytes: 256 * 1024,
            max_expanded_bytes: 256 * 1024,
            max_entry_bytes: 128 * 1024,
            max_rows: 64,
            max_columns: 64,
            max_cells: 512,
            max_cell_data_bytes: 128 * 1024,
            max_mapped_bytes: 128 * 1024,
            max_shared_strings: 1024,
            max_shared_string_bytes: 64 * 1024,
            max_styles: 128,
            max_style_bytes: 32 * 1024,
            max_xml_nodes: 4096,
            max_xml_token_bytes: 16 * 1024,
            ..Default::default()
        },
        ..Default::default()
    }
}

async fn multipart(bytes: &[u8]) -> TestResult<Multipart> {
    let mut body =
        b"--file\r\nContent-Disposition: form-data; name=\"file\"; filename=\"input.xlsx\"\r\n\r\n"
            .to_vec();
    body.extend_from_slice(bytes);
    body.extend_from_slice(b"\r\n--file--\r\n");
    let (request, mut payload) = TestRequest::post()
        .insert_header((header::CONTENT_TYPE, "multipart/form-data; boundary=file"))
        .set_payload(body)
        .to_http_parts();
    Ok(Multipart::from_request(&request, &mut payload).await?)
}

#[test]
fn file_boundary_and_exhausted_original_domain_refuse_before_work_then_recover() -> TestResult {
    OwnedSystem::new().block_on(async {
        let owner = web_owner()?;
        let bytes = workbook(FlattenEntity::Device, "en-US", &[false, false])?;
        let mut settings = policy();
        settings.limits.max_file_bytes = bytes.len();
        let service = Service::new(settings, owner.allocation_budget())?;
        let entry = arrival(&owner)?;
        let input = service
            .upload(&entry, &mut multipart(&bytes).await?)
            .await?;
        assert_eq!(input.storage_credit().bytes(), 0);
        let parsed = service
            .prepare(
                &entry,
                input,
                serde_json::to_value(DriverSchemas::default())?,
                "import-fixture".into(),
                FlattenEntity::Device,
                |parsed, _, _| Ok(vec![0_u8; parsed.rows.len() * 4096]),
            )
            .await
            .transpose()
            .map_err(|error| error.into_parts().value)?;
        assert_eq!(parsed.len(), 8192);
        assert_eq!(parsed.storage_credit().bytes(), parsed.capacity());
        assert!(owner.allocation_budget().used_bytes() < settings.capacity_bytes);
        drop(parsed);
        let mut oversized = bytes.clone();
        oversized.push(0);
        let refused = service
            .upload(&arrival(&owner)?, &mut multipart(&oversized).await?)
            .await;
        assert!(matches!(refused, Err(WebError::PayloadTooLarge)));
        let original = owner.allocation_budget().clone();
        let pressure = original
            .reserve(original.limit() - original.used_bytes())
            .ok_or("could not occupy the original domain")?;
        // No replacement domain or reset can make this original arrival admissible.
        assert!(arrival(&owner).is_err());
        drop(pressure);
        let input = service
            .upload(&arrival(&owner)?, &mut multipart(&bytes).await?)
            .await?;
        drop(input);
        let quota = service.sample_template_transport();
        assert_eq!(quota.peak_upload_bytes.0, bytes.len() as u64);
        assert_eq!(quota.refused_upload_bytes.0, 1);
        assert_eq!(quota.jobs.used.0, 0);
        assert_eq!(quota.jobs.peak.0, 1);
        drop(entry);
        time::timeout(Duration::from_secs(2), owner.stop()).await??;
        Ok(())
    })
}

#[test]
fn workbook_cannot_renew_the_original_business_deadline_after_upload() -> TestResult {
    OwnedSystem::new().block_on(async {
        let owner = web_owner()?;
        let entry = arrival(&owner)?;
        let bytes = workbook(FlattenEntity::Device, "en-US", &[false])?;
        let settings = TemplateImport {
            timeout_ms: 250,
            ..policy()
        };
        let deadline = entry.received_at + Duration::from_millis(settings.timeout_ms);
        let service = Service::new(settings, owner.allocation_budget())?;
        let input = service
            .upload(&entry, &mut multipart(&bytes).await?)
            .await?;
        assert_eq!(input.origin().deadline(), Some(deadline));
        let renewed = entry
            .origin
            .bind_business_deadline(deadline + Duration::from_secs(1));
        assert!(renewed.is_err_and(|error| error.kind() == StdErrorKind::InvalidInput));
        time::sleep_until(deadline.into()).await;
        assert!(Instant::now() >= deadline);
        let result = service
            .prepare(
                &entry,
                input,
                serde_json::to_value(DriverSchemas::default())?,
                "import-fixture".into(),
                FlattenEntity::Device,
                |_, _, _| -> WebResult<usize> { panic!("expired workbook ran") },
            )
            .await;
        assert!(matches!(&*result, Err(WebError::RequestTimeout)));
        assert_eq!(result.origin().deadline(), Some(deadline));
        assert_eq!(result.storage_credit().bytes(), 0);
        assert_eq!(service.sample_template_transport().refused_deadline.0, 1);
        assert_eq!(service.sample_template_transport().jobs.used.0, 0);
        drop(result);
        drop(entry);
        time::timeout(Duration::from_secs(2), owner.stop()).await??;
        Ok(())
    })
}

#[test]
fn aborted_import_waiter_keeps_real_job_slot_and_capacity_until_the_native_join() -> TestResult {
    OwnedSystem::new().block_on(async {
        let owner = web_owner()?;
        let original = owner.allocation_budget().clone();
        let settings = policy();
        let reserved = settings.capacity_bytes;
        let service = Arc::new(Service::new(settings, &original)?);
        let bytes = workbook(FlattenEntity::Device, "en-US", &[false, false])?;
        let entry = arrival(&owner)?;
        let input = service
            .upload(&entry, &mut multipart(&bytes).await?)
            .await?;
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        let worker_service = Arc::clone(&service);
        let waiter = tokio::spawn(async move {
            worker_service
                .prepare(
                    &entry,
                    input,
                    serde_json::to_value(DriverSchemas::default())
                        .map_err(|error| WebError::InternalError(error.to_string()))?,
                    "import-fixture".into(),
                    FlattenEntity::Device,
                    move |parsed, _, _| {
                        let _ = entered_tx.send(());
                        release_rx
                            .recv_timeout(Duration::from_secs(5))
                            .map_err(|error| WebError::InternalError(error.to_string()))?;
                        Ok(parsed.rows.len())
                    },
                )
                .await
                .transpose()
                .map_err(|error| error.into_parts().value)
        });
        time::timeout(Duration::from_secs(2), entered_rx).await??;
        waiter.abort();
        assert!(waiter.await.is_err_and(|error| error.is_cancelled()));
        assert!(original.used_bytes() >= reserved);
        let refused = service
            .upload(&arrival(&owner)?, &mut multipart(&bytes).await?)
            .await;
        assert!(matches!(refused, Err(WebError::TooManyRequests)));
        let pressured = service.sample_template_transport();
        assert_eq!(pressured.jobs.used.0, 1);
        assert_eq!(pressured.refused_jobs.0, 1);
        let mut stopping = Box::pin(owner.stop());
        assert!(futures_util::poll!(stopping.as_mut()).is_pending());
        assert!(!owner.is_retired());
        drop(stopping);
        release_tx.send(())?;
        time::timeout(Duration::from_secs(2), owner.stop()).await??;
        assert!(owner.is_retired());
        // Reuse the same service/semaphore after proved retirement, with a new
        // original HTTP owner in the same process domain. No capacity reset occurs.
        let next_owner = web_owner()?;
        let input = service
            .upload(&arrival(&next_owner)?, &mut multipart(&bytes).await?)
            .await?;
        drop(input);
        time::timeout(Duration::from_secs(2), next_owner.stop()).await??;
        Ok(())
    })
}

#[test]
fn original_workbook_decoder_quota_refuses_and_releases_a_valid_workbook() -> TestResult {
    OwnedSystem::new().block_on(async {
        let owner = web_owner()?;
        let entry = arrival(&owner)?;
        let bytes = workbook(FlattenEntity::Device, "en-US", &[false, false])?;
        let mut restricted = policy();
        restricted.limits.max_entries = 1;
        let service = Service::new(restricted, owner.allocation_budget())?;
        let input = service.upload(&entry, &mut multipart(&bytes).await?).await?;
        let parsed = service.prepare(
            &entry,
            input,
            serde_json::to_value(DriverSchemas::default())?,
            "import-fixture".into(),
            FlattenEntity::Device,
            |parsed, _, _| Ok(parsed.rows.len()),
        ).await;
        let Err(rejected) = parsed.transpose() else {
            return Err("the original decode cap admitted a workbook with multiple parts".into());
        };
        assert!(matches!(&*rejected, WebError::UnprocessableEntity(message) if message.contains("workbook archive entries")));
        let WebError::UnprocessableEntity(message) = &*rejected else {
            return Err("expected a retained workbook diagnostic".into());
        };
        assert_eq!(rejected.storage_credit().bytes(), message.capacity());
        drop(rejected);
        let denied = service.sample_template_workbook();
        assert_eq!(denied.refused_workbook_resources.0, 1);
        assert_eq!(denied.refused_upload_bytes.0, 0);
        assert_eq!(denied.parsed_workbooks.0, 0);
        assert_eq!(denied.peak_parsed_data_row, None);
        assert_eq!(denied.peak_uploaded_bytes.0, bytes.len() as u64);
        assert_eq!(service.sample_template_transport().jobs.used.0, 0);

        let replacement = Service::new(policy(), owner.allocation_budget())?;
        let input = replacement.upload(&entry, &mut multipart(&bytes).await?).await?;
        let parsed = replacement.prepare(
            &entry,
            input,
            serde_json::to_value(DriverSchemas::default())?,
            "import-fixture".into(),
            FlattenEntity::Device,
            |parsed, _, _| Ok(parsed.rows.len()),
        ).await.transpose().map_err(|error| error.into_parts().value)?;
        assert_eq!(*parsed, 2);
        drop(parsed);
        let recovered = replacement.sample_template_workbook();
        assert_ne!(recovered.owner_id, denied.owner_id);
        assert_eq!(recovered.parsed_workbooks.0, 1);
        assert!(recovered.peak_parsed_data_row.is_some_and(|row| row.0 >= 3));
        assert_eq!(recovered.refused_workbook_resources.0, 0);
        assert_eq!(replacement.sample_template_transport().jobs.used.0, 0);
        drop(entry);
        time::timeout(Duration::from_secs(2), owner.stop()).await??;
        Ok(())
    })
}

#[test]
fn extra_form_part_is_rejected_and_the_next_single_file_request_recovers() -> TestResult {
    OwnedSystem::new().block_on(async {
        let owner = web_owner()?;
        let service = Service::new(policy(), owner.allocation_budget())?;
        let bytes = workbook(FlattenEntity::Device, "en-US", &[false, false])?;
        let mut body = b"--file\r\nContent-Disposition: form-data; name=\"file\"; filename=\"input.xlsx\"\r\n\r\n".to_vec();
        body.extend_from_slice(&bytes);
        body.extend_from_slice(b"\r\n--file\r\nContent-Disposition: form-data; name=\"extra\"\r\n\r\nignored\r\n--file--\r\n");
        let (request, mut payload) = TestRequest::post()
            .insert_header((header::CONTENT_TYPE, "multipart/form-data; boundary=file"))
            .set_payload(body).to_http_parts();
        let mut parts = Multipart::from_request(&request, &mut payload).await?;
        let rejected = service.upload(&arrival(&owner)?, &mut parts).await;
        assert!(matches!(rejected, Err(WebError::BadRequest(_))));
        let input = service.upload(&arrival(&owner)?, &mut multipart(&bytes).await?).await?;
        drop(input);
        time::timeout(Duration::from_secs(2), owner.stop()).await??;
        Ok(())
    })
}

#[test]
fn actual_export_writer_refuses_growth_and_last_byte_alias_retains_its_original_credit(
) -> TestResult {
    OwnedSystem::new().block_on(async {
        let owner = web_owner()?;
        let original = owner.allocation_budget().clone();
        let mut restricted = policy(); restricted.max_export_bytes = 128;
        let service = Service::new(restricted, &original)?;
        let entry = arrival(&owner)?;
        let query = entry.fixed(())?;
        query.reserve(256)?;
        let query = query.map(|()| TemplateQuery { locale: Some("en-US".into()) });
        let meta = || TemplateMetadata { driver_type: "import-fixture".into(), driver_version: Some("1.0.0".into()),
            boot_contract: "boot".into(), entity: "device".into(), locale: String::new() };
        let output = service.export_template(&entry, query, serde_json::to_value(DriverSchemas::default())?, meta(), FlattenEntity::Device).await;
        let error = match output.transpose() {
            Ok(_) => return Err("oversized template output was published".into()),
            Err(error) => error,
        };
        assert!(matches!(&*error, WebError::UnprocessableEntity(message) if message.contains("encoded output bytes")));
        assert_eq!(service.sample_template_transport().refused_export_bytes.0, 1);
        assert_eq!(service.sample_template_transport().peak_export_bytes.0, 0);
        drop(error);
        // A new immutable service binding changes policy only after the previous real job joined.
        let normal = policy();
        let service = Service::new(normal, &original)?;
        let query = entry.fixed(())?; query.reserve(256)?;
        let query = query.map(|()| TemplateQuery { locale: Some("en-US".into()) });
        let output = service.export_template(&entry, query, serde_json::to_value(DriverSchemas::default())?, meta(), FlattenEntity::Device).await
            .transpose().map_err(|error| error.into_parts().value)?;
        let retained_bytes = output.capacity() + 256;
        assert_eq!(output.storage_credit().bytes(), retained_bytes);
        assert!(original.used_bytes() < normal.capacity_bytes);
        let held = original.used_bytes();
        let bytes = Bytes::from_owner(ExportBody::from(output));
        assert!(bytes.starts_with(b"PK"));
        assert_eq!(service.sample_template_transport().peak_export_bytes.0, bytes.len() as u64);
        let alias = bytes.clone(); drop(bytes);
        assert_eq!(original.used_bytes(), held);
        drop(alias);
        assert!(original.used_bytes() <= held - retained_bytes);
        drop(entry);
        time::timeout(Duration::from_secs(2), owner.stop()).await??;
        Ok(())
    })
}
