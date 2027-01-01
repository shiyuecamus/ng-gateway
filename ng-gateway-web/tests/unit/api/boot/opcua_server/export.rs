//! Actual pure export, HTTP job and response owners; no Gateway, inspector or Session execution.

use super::{
    export, render_received_export,
    tests::{make_context, sample_node},
    ExportMetadata,
};
use crate::{
    api::boot::{
        device::fixture::{arrival, web_owner, OwnedSystem},
        import::transport::{self, Service},
    },
    capability::{tests::workbook_fixture, ObservationBody},
    response::{error::WebError, WebResult},
};
use actix_web::body::MessageBody;
use calamine::{open_workbook_from_rs, Data, Reader, Xlsx};
use chrono::{TimeZone, Utc};
use futures_util::{future::poll_fn, poll};
use mpsc::SyncSender;
use ng_gateway_domain::{settings::TemplateImport, web::input::RequestInput};
use ng_gateway_sdk::northward::opcua_server::OpcuaServerCertSummary;
use rust_xlsxwriter::Workbook;
use std::{
    error::Error as StdError,
    io::{Cursor, Read},
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    time::Duration,
};
use tokio::{sync::oneshot, time};
use zip::ZipArchive;

type TestResult = Result<(), Box<dyn StdError>>;

fn metadata() -> ExportMetadata {
    ExportMetadata {
        app_name: "导出 & <demo>".into(),
        plugin_type: "opcua-server".into(),
        plugin_version: "1.0.0".into(),
    }
}

fn policy() -> TemplateImport {
    TemplateImport {
        max_jobs: 1,
        max_export_bytes: 128 * 1024,
        ..Default::default()
    }
}

fn accepted<T>(value: RequestInput<WebResult<T>>) -> WebResult<RequestInput<T>> {
    value.transpose().map_err(|error| error.into_parts().value)
}

#[test]
fn actual_workbook_values_dates_types_formats_and_last_alias_owners() -> TestResult {
    OwnedSystem::new().block_on(async {
        let owner = web_owner()?;
        let original = owner.allocation_budget().clone();
        let service = Service::new(policy(), &original)?;
        let mut first = sample_node(1);
        first.point_key = "=SUM(A1:A2)".into();
        first.point_name = "温度 & <进口>".into();
        first.description = Some("first\nsecond".into());
        first.min_value = Some((-40.25_f64).try_into()?);
        first.max_value = Some(120.5_f64.try_into()?);
        first.transform_scale = Some(0.01);
        first.transform_offset = Some(-3.125);
        first.transform_negate = true;
        let mut second = sample_node(2);
        second.description = None;
        second.unit = None;
        second.min_value = None;
        second.max_value = None;
        second.transform_scale = None;
        second.transform_offset = None;
        let mut context = make_context(vec![first, second]);
        context.snapshot.cert_summary = Some(OpcuaServerCertSummary {
            thumbprint_hex: "0123abcd".into(),
            common_name: "演示 & <cert>".into(),
            san_uri: "urn:test:cert".into(),
            san_hostnames: vec!["first.local".into(), "second.local".into()],
            san_ips: vec!["192.0.2.1".into(), "2001:db8::1".into()],
            not_before: Utc
                .with_ymd_and_hms(2026, 1, 2, 3, 4, 5)
                .single()
                .ok_or("invalid fixture date")?,
            not_after: Utc
                .with_ymd_and_hms(2027, 2, 3, 4, 5, 6)
                .single()
                .ok_or("invalid fixture date")?,
            days_to_expiry: -7,
            health: "expired".into(),
        });
        let (raw, native, count, allowed) = workbook_fixture(&context.snapshot)?;
        let publication = Arc::clone(raw.publication());
        let entry = arrival(&owner)?;
        let input = entry.fixed(())?.map(|()| (metadata(), raw));
        let original_receipt = input.storage_credit().bytes();
        let bytes = accepted(
            service
                .export_workbook(&entry, input, |(metadata, raw), policy, check| {
                    let mut check = || {
                        check().map_err(transport::parse_error)?;
                        raw.publication().check().map_err(WebError::from)
                    };
                    let snapshot = export::decode(raw.as_ref(), policy, &mut check)?;
                    render_received_export(metadata, &snapshot, policy, &mut check)
                })
                .await,
        )?;
        let workbook_capacity = bytes.capacity();
        assert_eq!(
            bytes.storage_credit().bytes(),
            original_receipt + workbook_capacity
        );
        assert!(workbook_capacity < policy().capacity_bytes);
        let copied = bytes.to_vec();
        let mut workbook: Xlsx<_> = open_workbook_from_rs(Cursor::new(copied.clone()))?;
        assert_eq!(workbook.sheet_names(), &["Overview", "Points"]);
        let overview = workbook.worksheet_range("Overview")?;
        assert_eq!(
            overview.get_value((1, 1)),
            Some(&Data::String("导出 & <demo>".into()))
        );
        assert_eq!(
            overview.get_value((12, 1)),
            Some(&Data::String("first.local\nsecond.local".into()))
        );
        assert_eq!(
            overview.get_value((13, 1)),
            Some(&Data::String("192.0.2.1\n2001:db8::1".into()))
        );
        assert_eq!(
            overview.get_value((14, 1)),
            Some(&Data::String("2026-01-02T03:04:05+00:00".into()))
        );
        assert_eq!(
            overview.get_value((15, 1)),
            Some(&Data::String("2027-02-03T04:05:06+00:00".into()))
        );
        assert_eq!(
            overview.get_value((16, 1)),
            Some(&Data::String("expired (-7 days to expiry)".into()))
        );
        assert_eq!(overview.get_value((17, 1)), Some(&Data::Float(2.0)));
        let points = workbook.worksheet_range("Points")?;
        assert_eq!(
            points.get_value((1, 3)),
            Some(&Data::String("=SUM(A1:A2)".into()))
        );
        assert_eq!(
            points.get_value((1, 4)),
            Some(&Data::String("温度 & <进口>".into()))
        );
        assert_eq!(
            points.get_value((1, 5)),
            Some(&Data::String("first\nsecond".into()))
        );
        for (column, value) in [(15, "-40.25"), (16, "120.5")] {
            assert_eq!(
                points.get_value((1, column)),
                Some(&Data::String(value.into()))
            );
            assert_eq!(points.get_value((2, column)), Some(&Data::Empty));
        }
        for (column, value) in [(17, 0.01), (18, -3.125)] {
            assert_eq!(points.get_value((1, column)), Some(&Data::Float(value)));
            assert_eq!(points.get_value((2, column)), Some(&Data::Empty));
        }
        assert_eq!(points.get_value((1, 19)), Some(&Data::Bool(true)));
        assert_eq!(points.get_value((2, 19)), Some(&Data::Bool(false)));
        for column in [5, 14] {
            assert_eq!(points.get_value((2, column)), Some(&Data::Empty));
        }
        let mut archive = ZipArchive::new(Cursor::new(copied))?;
        let mut xml = String::new();
        archive
            .by_name("xl/worksheets/sheet2.xml")?
            .read_to_string(&mut xml)?;
        assert!(xml.contains("<autoFilter ref=\"A1:T3\""));
        assert!(xml.contains("state=\"frozen\""));
        assert!(
            !xml.contains("<f>"),
            "formula-shaped point keys must remain string cells"
        );
        let mut styles = String::new();
        archive
            .by_name("xl/styles.xml")?
            .read_to_string(&mut styles)?;
        assert!(styles.contains("Consolas"));
        let mut body = ObservationBody::from_workbook(bytes, publication)?;
        let alias = poll_fn(|cx| Pin::new(&mut body).poll_next(cx))
            .await
            .ok_or("missing workbook bytes")??;
        assert!(alias.starts_with(b"PK"));
        allowed.store(false, Ordering::Release);
        assert!(poll_fn(|cx| Pin::new(&mut body).poll_next(cx))
            .await
            .is_some_and(|result| result.is_err()));
        drop(body);
        drop(entry);
        let retained_before_release = original.used_bytes();
        assert!(retained_before_release >= workbook_capacity);
        assert_eq!(count.available_permits(), 0);
        assert!(native.used_bytes() > 0);
        drop(alias);
        assert_eq!(count.available_permits(), 1);
        assert!(retained_before_release - original.used_bytes() >= workbook_capacity);
        time::timeout(Duration::from_secs(2), owner.stop()).await??;
        Ok(())
    })
}

#[test]
fn snapshot_census_refuses_capacity_work_strings_syntax_and_preserves_native_types() -> TestResult {
    let snapshot = make_context(vec![sample_node(1)]).snapshot;
    let bytes = serde_json::to_vec(&snapshot)?;
    assert_eq!(
        export::decode(&bytes, &policy(), &mut || Ok(()))?
            .materialized
            .len(),
        1
    );
    let mut small = policy();
    small.capacity_bytes = bytes.len() * 2 + small.max_export_bytes * 2;
    assert!(matches!(
        export::decode(&bytes, &small, &mut || Ok(())),
        Err(WebError::UnprocessableEntity(_))
    ));
    small = policy();
    small.limits.max_validation_work = bytes.len();
    assert!(matches!(
        export::decode(&bytes, &small, &mut || Ok(())),
        Err(WebError::UnprocessableEntity(_))
    ));
    small = policy();
    small.limits.max_cell_bytes = 4;
    assert!(matches!(
        export::decode(&bytes, &small, &mut || Ok(())),
        Err(WebError::UnprocessableEntity(_))
    ));
    assert!(matches!(
        export::decode(&bytes[..bytes.len() - 1], &policy(), &mut || Ok(())),
        Err(WebError::InternalError(_))
    ));
    let mut wrong = serde_json::to_value(&snapshot)?;
    wrong["namespace_index"] = serde_json::json!("invalid");
    assert!(matches!(
        export::decode(&serde_json::to_vec(&wrong)?, &policy(), &mut || Ok(())),
        Err(WebError::InternalError(_))
    ));
    assert!(matches!(
        export::decode(&bytes, &policy(), &mut || Err(WebError::RequestTimeout)),
        Err(WebError::RequestTimeout)
    ));
    assert_eq!(
        export::decode(&bytes, &policy(), &mut || Ok(()))?
            .materialized
            .len(),
        1
    );
    Ok(())
}

#[test]
fn original_cell_rectangle_text_join_and_finite_numeric_limits_refuse_then_recover() -> TestResult {
    let context = make_context(vec![sample_node(1)]);
    let meta = metadata();
    for boundary in ["sheets", "rows", "columns", "cells", "text", "data"] {
        let mut small = policy();
        match boundary {
            "sheets" => small.limits.max_sheets = 1,
            "rows" => small.limits.max_rows = 17,
            "columns" => small.limits.max_columns = 19,
            "cells" => small.limits.max_cells = 75,
            "text" => small.limits.max_cell_bytes = 4,
            "data" => small.limits.max_cell_data_bytes = 1,
            _ => unreachable!("fixed boundary matrix"),
        }
        assert!(
            matches!(
                render_received_export(&meta, &context.snapshot, &small, &mut || Ok(())),
                Err(WebError::UnprocessableEntity(_))
            ),
            "{boundary}"
        );
    }
    let mut snapshot = context.snapshot;
    snapshot.materialized[0].transform_scale = Some(f64::INFINITY);
    assert!(matches!(
        render_received_export(&meta, &snapshot, &policy(), &mut || Ok(())),
        Err(WebError::UnprocessableEntity(_))
    ));
    snapshot.materialized[0].transform_scale = Some(1.0);
    snapshot.advertised_endpoints = vec!["x".repeat(100); 1000];
    assert!(matches!(
        render_received_export(&meta, &snapshot, &policy(), &mut || Ok(())),
        Err(WebError::UnprocessableEntity(_))
    ));
    snapshot.advertised_endpoints.clear();
    render_received_export(&meta, &snapshot, &policy(), &mut || Ok(()))?;
    Ok(())
}

#[test]
fn real_workbook_writer_refuses_output_before_growth_and_next_job_recovers() -> TestResult {
    OwnedSystem::new().block_on(async {
        let owner = web_owner()?;
        let mut small = policy();
        small.max_export_bytes = 1;
        let service = Service::new(small, owner.allocation_budget())?;
        let entry = arrival(&owner)?;
        let output = service
            .export_workbook(&entry, entry.fixed(())?, |(), policy, check| {
                check().map_err(transport::parse_error)?;
                render_received_export(
                    &metadata(),
                    &make_context(Vec::new()).snapshot,
                    policy,
                    &mut || Ok(()),
                )
            })
            .await;
        assert!(matches!(
            accepted(output),
            Err(WebError::UnprocessableEntity(_))
        ));
        let service = Service::new(policy(), owner.allocation_budget())?;
        let output = accepted(
            service
                .export_workbook(&entry, entry.fixed(())?, |(), policy, _| {
                    render_received_export(
                        &metadata(),
                        &make_context(Vec::new()).snapshot,
                        policy,
                        &mut || Ok(()),
                    )
                })
                .await,
        )?;
        assert!(output.starts_with(b"PK"));
        drop(output);
        drop(entry);
        time::timeout(Duration::from_secs(2), owner.stop()).await??;
        Ok(())
    })
}

/// Release an owned test worker even when a preceding assertion aborts its waiter.
struct Release(Option<SyncSender<()>>);
impl Drop for Release {
    fn drop(&mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(());
        }
    }
}

#[test]
fn cancelled_export_waiter_keeps_actual_job_slot_publication_and_capacity_until_join() -> TestResult
{
    OwnedSystem::new().block_on(async {
        let owner = web_owner()?;
        let original = owner.allocation_budget().clone();
        let service = Arc::new(Service::new(policy(), &original)?);
        let (raw, _, count, _) = workbook_fixture(&make_context(Vec::new()).snapshot)?;
        let entry = arrival(&owner)?;
        let input = entry.fixed(())?.map(|()| raw);
        let (entered, entering) = oneshot::channel();
        let (release, releasing) = mpsc::sync_channel(1);
        let release = Release(Some(release));
        let worker = Arc::clone(&service);
        let completed = Arc::new(AtomicBool::new(false));
        let finished = Arc::clone(&completed);
        let waiter = tokio::spawn(async move {
            worker
                .export_workbook(&entry, input, move |raw, _, check| {
                    let _ = entered.send(());
                    releasing.recv().map_err(|_| WebError::ServiceUnavailable)?;
                    raw.publication().check().map_err(WebError::from)?;
                    finished.store(true, Ordering::Release);
                    check().map_err(transport::parse_error)?;
                    Ok(Workbook::new())
                })
                .await
        });
        time::timeout(Duration::from_secs(2), entering).await??;
        waiter.abort();
        assert!(waiter.await.is_err_and(|error| error.is_cancelled()));
        assert!(!completed.load(Ordering::Acquire));
        assert!(original.used_bytes() >= policy().capacity_bytes);
        assert_eq!(count.available_permits(), 0);
        let next = arrival(&owner)?;
        let refused = service
            .export_workbook(&next, next.fixed(())?, |(), _, _| {
                Err(WebError::InternalError(
                    "a full job slot must not invoke the producer".into(),
                ))
            })
            .await;
        assert!(matches!(accepted(refused), Err(WebError::TooManyRequests)));
        drop(next);
        let mut stopped = Box::pin(owner.stop());
        assert!(poll!(stopped.as_mut()).is_pending());
        assert!(!owner.is_retired());
        drop(stopped);
        drop(release);
        time::timeout(Duration::from_secs(2), owner.stop()).await??;
        assert!(completed.load(Ordering::Acquire));
        assert!(owner.is_retired());
        assert_eq!(count.available_permits(), 1);
        assert!(original.used_bytes() < policy().capacity_bytes);
        Ok(())
    })
}

#[test]
fn export_does_not_renew_original_arrival_deadline() -> TestResult {
    OwnedSystem::new().block_on(async {
        let owner = web_owner()?;
        let mut settings = policy();
        settings.timeout_ms = 1;
        let service = Service::new(settings, owner.allocation_budget())?;
        let entry = arrival(&owner)?;
        let input = entry.fixed(())?;
        time::sleep(Duration::from_millis(10)).await;
        let invoked = Arc::new(AtomicBool::new(false));
        let called = Arc::clone(&invoked);
        let result = service
            .export_workbook(&entry, input, move |(), _, _| {
                called.store(true, Ordering::Release);
                Ok(Workbook::new())
            })
            .await;
        assert!(matches!(accepted(result), Err(WebError::RequestTimeout)));
        assert!(!invoked.load(Ordering::Acquire));
        drop(entry);
        time::timeout(Duration::from_secs(2), owner.stop()).await??;
        Ok(())
    })
}
