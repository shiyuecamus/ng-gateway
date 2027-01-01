//! Physical text sharing, independent logical transforms and failed-group fencing.

use super::*;
use crate::{
    association,
    config::{Association, Limits as ConfigLimits, TlsConfig, TlsFile, TlsVersion},
};
use ::anyhow::Result as AnyhowResult;
use data::AccessResult;
use mms::Limits;
use ng_gateway_models::commissioning::Acquisition;
use ng_gateway_sdk::{
    admission::ByteBudget,
    cancellation::Authority,
    southward::commissioning::{
        Command as ObserveCommand, Context as ObserveContext, Limits as ObserveLimits,
        ObservationScope,
    },
};
use report::{
    order::{Decision, Disposition},
    Limits as ReportLimits,
};
use std::{
    alloc::Layout,
    path::{Path, PathBuf},
};

#[test]
fn channel_retains_nested_report_and_tls_capacity_without_conversion_scratch() {
    // Deliberately distinct reserves catch charging lengths and missing nested buffers.
    let field = |name: &str| {
        let mut value = String::with_capacity(32);
        value.push_str(name);
        value
    };
    let reference = |item| MmsReference {
        domain: field("IEDLD0"),
        item: field(item),
    };
    let mut selection = Vec::with_capacity(11);
    selection.extend([PathStep::Index(1), PathStep::Component(field("f"))]);
    let mut members = Vec::with_capacity(9);
    members.push(ReportMember {
        variable: reference("MMXU1$MX$A"),
        selection,
    });
    let mut points = Vec::with_capacity(7);
    points.push(ReportPoint {
        point_id: 1,
        value_member: 0,
        quality_member: None,
        time_member: None,
    });
    let mut report_sources = Vec::with_capacity(5);
    report_sources.push(ReportSource {
        rcb: reference("LLN0$RP$Readings"),
        kind: ReportKind::Unbuffered,
        report_id: field("readings"),
        data_set: reference("LLN0$Analog"),
        conf_rev: 1,
        reservation: ReservationPolicy::UrUnreserved,
        members,
        points,
    });
    let mut channel = MmsChannel {
        id: 1,
        name: field("report"),
        driver_id: 1,
        collection_type: CollectionType::Report,
        report_type: ReportType::Change,
        period: None,
        status: Status::Enabled,
        connection_policy: ConnectionPolicy::default(),
        config: MmsConfig {
            transport: Transport::Tcp {
                host: field("127.0.0.1"),
                port: 102,
            },
            association: Association {
                calling_transport: Some(field("01")),
                called_transport: Some(field("02")),
                calling_session: Some(field("03")),
                called_session: Some(field("04")),
                calling_presentation: Some(field("05")),
                called_presentation: Some(field("06")),
                calling_ap_title: Some(field("1.2.3")),
                called_ap_title: Some(field("1.2.4")),
                ..Association::default()
            },
            report_sources,
            limits: ConfigLimits::default(),
        },
    };
    // Name, host, 8 selectors/titles, 3 references, report ID and path component.
    let base = 18 * 32
        + 5 * size_of::<ReportSource>()
        + 7 * size_of::<ReportPoint>()
        + 9 * size_of::<ReportMember>()
        + 11 * size_of::<PathStep>();
    assert_eq!(channel.retained_backing_bytes(), Some(base));
    let file = |name: &str| {
        let mut path = PathBuf::with_capacity(128);
        path.push(name);
        TlsFile {
            path,
            sha256: "0".repeat(64),
        }
    };
    let files = |size, name| {
        let mut loaded = Vec::with_capacity(size);
        loaded.push(file(name));
        loaded
    };
    let mut versions = Vec::with_capacity(4);
    versions.extend([TlsVersion::Tls12, TlsVersion::Tls13]);
    channel.config.transport = Transport::Tls {
        host: field("127.0.0.1"),
        port: 3782,
        security: Box::new(TlsConfig {
            server_name: field("ied.test"),
            client_certificate: file("/client"),
            private_key: file("/key"),
            trust_anchors: files(2, "/root"),
            revocation_lists: files(3, "/crl"),
            revocation_issuers: files(5, "/issuer"),
            versions,
            material_check_interval_ms: 1000,
            material_timeout_ms: 5000,
            limits: Default::default(),
        }),
    };
    let security = size_of::<TlsConfig>()
        + 32
        + 5 * (128 + 64)
        + 10 * size_of::<TlsFile>()
        + 4 * size_of::<TlsVersion>();
    assert_eq!(channel.retained_backing_bytes(), Some(base + security));
}

/// A real configured private VisibleString member supports both text and numeric views.
fn text_projection(
    transforms: &[Transform],
) -> AnyhowResult<(MmsCatalog, ReportProjection, ByteBudget)> {
    let mut configured = Vec::new();
    for (index, transform) in transforms.iter().enumerate() {
        let id = 3 + i32::try_from(index)?;
        let mut point = Arc::try_unwrap(point(id, DataType::String, false)?)
            .map_err(|_| anyhow!("text report point is shared before configuration"))?;
        point.config.object_reference = "SampleIEDDevice1/LLN0.SegBlob".into();
        point.config.value_path = vec![PathStep::Component("b0".into())];
        point.root = point.config.validate()?;
        point.source_id = point.config.source_id(&point.root)?;
        point.transform = *transform;
        configured.push(Arc::new(point) as Arc<dyn RuntimePoint>);
    }
    let (mut context, _) =
        report_context(102, ReportKind::Unbuffered, ReservationPolicy::UrUnreserved)?;
    context.points_by_device.insert(2, configured);
    let previous = Arc::clone(&context.runtime_channel)
        .downcast_arc::<MmsChannel>()
        .map_err(|_| anyhow!("text report channel"))?;
    let mut config = previous.config.clone();
    config.report_sources[0].members[0].variable.item = "LLN0$ST$SegBlob$b0".into();
    config.report_sources[0].points = (0..transforms.len())
        .map(|index| {
            Ok(ReportPoint {
                point_id: 3 + i32::try_from(index)?,
                value_member: 0,
                quality_member: None,
                time_member: None,
            })
        })
        .collect::<AnyhowResult<Vec<_>>>()?;
    let channel = MmsChannel {
        id: previous.id,
        name: previous.name.clone(),
        driver_id: previous.driver_id,
        collection_type: CollectionType::Report,
        report_type: previous.report_type,
        period: None,
        status: previous.status,
        connection_policy: previous.connection_policy.clone(),
        config,
    };
    let catalog = MmsCatalog::new(&context, &channel)?;
    let budget = context.pending_ingress.clone();
    let projection = compile_text(&catalog, &channel.config.limits, &budget, &mut 0)?;
    Ok((catalog, projection, budget))
}

fn compile_text(
    catalog: &MmsCatalog,
    limits: &ConfigLimits,
    budget: &ByteBudget,
    charged: &mut usize,
) -> DriverResult<ReportProjection> {
    ReportProjection::compile(
        vec![Shape::Visible(-255), Shape::Bits(-13), Shape::Signed(8)]
            .into_iter()
            .map(|shape| MemberType::new(Arc::new(shape), &[], limits, &mut 0))
            .collect::<DriverResult<Vec<_>>>()?,
        &catalog.reports[0],
        catalog,
        charged,
        limits,
        budget.clone(),
    )
}

#[test]
fn buffered_positions_are_local_to_one_catalog_and_cannot_be_rewound_by_late_receipts(
) -> AnyhowResult<()> {
    let make = || {
        report_handle(
            102,
            ReportKind::Buffered,
            ReservationPolicy::BrTimed { seconds: 60 },
        )
    };
    let (handle, _) = make()?;
    let source = &handle.catalog.reports[0];
    let original = GENERATION;
    let next = IngressGeneration {
        session_epoch: original
            .session_epoch
            .checked_next()
            .context("test session overflow")?,
        ..original
    };
    assert_eq!(source.begin_session(original)?, None);
    assert!(source.record_entry(original, Some([0; 8])).is_err());
    source.record_entry(original, Some([0xa3; 8]))?;
    assert_eq!(source.begin_session(next)?, Some([0xa3; 8]));
    assert!(source.begin_session(original).is_err());
    assert!(source.record_entry(original, Some([0xff; 8])).is_err());
    assert!(source.record_entry(original, None).is_err());
    let retry = IngressGeneration {
        session_epoch: next
            .session_epoch
            .checked_next()
            .context("test session overflow")?,
        ..next
    };
    assert_eq!(source.begin_session(retry)?, Some([0xa3; 8]));
    source.record_entry(retry, Some([1; 8]))?;
    let replacement = IngressGeneration {
        config_epoch: original
            .config_epoch
            .checked_next()
            .context("test configuration overflow")?,
        ..original
    };
    assert_eq!(source.begin_session(replacement)?, None);
    assert!(source.record_entry(retry, Some([2; 8])).is_err());
    source.record_entry(replacement, Some([3; 8]))?;
    let (new_handle, _) = make()?;
    assert_eq!(
        new_handle.catalog.reports[0].begin_session(replacement)?,
        None
    );
    let (unbuffered, _) =
        report_handle(102, ReportKind::Unbuffered, ReservationPolicy::UrUnreserved)?;
    assert!(unbuffered.catalog.reports[0]
        .record_entry(next, Some([1; 8]))
        .is_err());
    Ok(())
}

#[test]
fn invalid_catalog_index_is_rejected_before_grouping_or_charging() -> AnyhowResult<()> {
    let (mut catalog, _, budget) = text_projection(&[Transform::default(); 2])?;
    let initial = budget.used_bytes();
    catalog.reports[0].points[1].point_index = catalog.points.len();
    let mut charged = 37;
    let result = compile_text(&catalog, &ConfigLimits::default(), &budget, &mut charged);
    assert!(matches!(result, Err(DriverError::ConfigurationError(_))));
    assert_eq!(charged, 37);
    assert_eq!(budget.used_bytes(), initial);
    Ok(())
}

#[tokio::test]
async fn accepted_aliases_use_their_report_slots_in_emission_order() -> AnyhowResult<()> {
    let (mut catalog, _, pending) = text_projection(&[Transform::default(); 3])?;
    catalog.reports[0].points.reverse();
    let projection = compile_text(&catalog, &ConfigLimits::default(), &pending, &mut 0)?;
    let initial = pending.used_bytes();
    let mut staged = StagedFields::new(&projection)?;
    let budget = ByteBudget::try_new(1024 * 1024)?;
    let ctx = ObserveContext {
        generation: 1,
        revocations: None,
        deadline: Instant::now() + Duration::from_secs(10),
        cancel: Authority::new(budget.clone())?,
        installation: InstallationRoot::new(Path::new("/"), &budget)?,
        budget,
        response_bytes: 65536,
    };
    let base = ctx.budget.used_bytes();
    for (domain, count) in [("other", 0), ("SampleIEDDevice1", 3)] {
        let window = catalog.tap.prepare(ObservationScope {
            channel_id: 1,
            revision: 1,
            device: Some(domain.into()),
            duration_ms: 30000,
            limits: ObserveLimits {
                items: 16,
                page: 8,
                bytes: 65536,
                work: 64,
            },
        })?;
        window.execute(ObserveCommand::Open, ctx.clone()).await?;
        stage_text(&projection, &catalog, &mut staged, "same leaf")?;
        let patches = projection.take_patches(&mut staged, &catalog, GENERATION, 1)?;
        assert_eq!(
            patches
                .data()
                .iter()
                .map(|p| p.point_id)
                .collect::<Vec<_>>(),
            [5, 4, 3]
        );
        patches.observe();
        drop(patches);
        let page = window.execute(ObserveCommand::Stop, ctx.clone()).await?;
        assert!(page.coverage.complete && !page.more);
        assert_eq!(page.coverage.gaps, 0);
        assert_eq!(page.entries.len(), count);
        for (entry, id) in page.entries.iter().zip([5, 4, 3]) {
            assert_eq!(entry.configuration["installedPointId"], id);
            assert_eq!(entry.configuration["installedDeviceId"], 2);
            assert_eq!(entry.key.as_deref(), Some(format!("p{id}").as_str()));
            let sample = entry.sample.as_ref().context("no observed sample")?;
            assert_eq!(sample.acquisition, Acquisition::MmsReport);
            assert!(sample.value_present);
            assert_eq!(sample.value, "same leaf");
        }
        window.execute(ObserveCommand::Close, ctx.clone()).await?;
        assert_eq!(ctx.budget.used_bytes(), base);
    }
    drop(staged);
    assert_eq!(pending.used_bytes(), initial);
    Ok(())
}

/// Decode the existing independent captured envelope, replacing only its declared leaf.
fn stage_text(
    projection: &ReportProjection,
    catalog: &MmsCatalog,
    staged: &mut StagedFields,
    text: &str,
) -> AnyhowResult<()> {
    let raw = captured_report_vector("information_report_urcb_ed2")?;
    let frame = UnconfirmedFrame::decode(&raw, Limits::default(), &mut association::budget()?)?;
    let mut report = report::decode(frame.into_report(), 3, ReportLimits::default())?;
    report.members.retain(|member| member.index == 0);
    report.members[0].value = AccessResult::Success(Data::VisibleString(text.into()));
    projection.stage(
        &[report],
        &[Decision {
            member_index: 0,
            disposition: Disposition::Use,
        }],
        Utc::now(),
        staged,
        catalog,
    )?;
    Ok(())
}

/// Observe retained backing layout independently of the producer's group counter.
fn text_bytes(length: usize) -> AnyhowResult<usize> {
    let (layout, _) = Layout::new::<[usize; 2]>().extend(Layout::array::<u8>(length)?)?;
    Ok(layout.pad_to_align().size())
}

#[test]
fn aliases_keep_one_text_body_while_applying_distinct_numeric_views() -> AnyhowResult<()> {
    let (catalog, projection, budget) = text_projection(&[
        Transform::default(),
        Transform {
            transform_data_type: Some(DataType::Float64),
            transform_scale: Some(2.0),
            transform_offset: Some(1.0),
            ..Transform::default()
        },
    ])?;
    let mut staged = StagedFields::new(&projection)?;
    let descriptors = budget.used_bytes();
    stage_text(&projection, &catalog, &mut staged, "1.5")?;
    assert_eq!(budget.used_bytes(), descriptors + text_bytes(3)?);
    let baseline = projection.baseline(staged, &catalog, GENERATION, 1)?;
    let [NorthwardData::Telemetry(data)] = baseline.data() else {
        return Err(anyhow!("text group changed envelope kind"));
    };
    assert!(matches!(&data.values[0].value,Some(NGValue::String(value)) if value.as_ref()=="1.5"));
    assert_eq!(data.values[1].value, Some(NGValue::Float64(4.0)));
    drop(baseline);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn scalar_only_views_drop_the_unused_physical_text_backing() -> AnyhowResult<()> {
    let (catalog, projection, budget) = text_projection(&[
        Transform {
            transform_data_type: Some(DataType::Float64),
            ..Transform::default()
        },
        Transform {
            transform_data_type: Some(DataType::Float64),
            transform_scale: Some(2.0),
            ..Transform::default()
        },
    ])?;
    let mut staged = StagedFields::new(&projection)?;
    let descriptors = budget.used_bytes();
    stage_text(&projection, &catalog, &mut staged, "1.5")?;
    assert_eq!(
        budget.used_bytes(),
        descriptors,
        "unused wire text backing stayed charged"
    );
    let baseline = projection.baseline(staged, &catalog, GENERATION, 1)?;
    let [NorthwardData::Telemetry(data)] = baseline.data() else {
        return Err(anyhow!("numeric report group disappeared"));
    };
    assert_eq!(data.values[0].value, Some(NGValue::Float64(1.5)));
    assert_eq!(data.values[1].value, Some(NGValue::Float64(3.0)));
    drop(baseline);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn denied_replacement_preserves_all_aliases_then_reuses_one_new_body() -> AnyhowResult<()> {
    let (catalog, projection, budget) =
        text_projection(&[Transform::default(), Transform::default()])?;
    let mut staged = StagedFields::new(&projection)?;
    let descriptors = budget.used_bytes();
    stage_text(&projection, &catalog, &mut staged, "first")?;
    let retained = descriptors + text_bytes(5)?;
    assert_eq!(budget.used_bytes(), retained);
    let held = budget
        .reserve(budget.limit() - retained)
        .context("remaining physical report quota")?;
    let cause = stage_text(&projection, &catalog, &mut staged, "second")
        .err()
        .context("replacement should exhaust the global pending domain")?;
    assert!(matches!(
        cause.downcast_ref::<DriverError>(),
        Some(DriverError::ResourceExhausted { resource })
            if resource == "MMS report pending ingress bytes"
    ));
    assert_eq!(budget.used_bytes(), budget.limit());
    drop(held);
    let patches = projection.take_patches(&mut staged, &catalog, GENERATION, 1)?;
    assert_eq!(patches.data().len(), 2);
    for patch in patches.data() {
        assert!(matches!(&patch.value, Some(NGValue::String(value)) if value.as_ref() == "first"));
    }
    drop(patches);
    assert_eq!(budget.used_bytes(), descriptors);
    stage_text(&projection, &catalog, &mut staged, "second")?;
    stage_text(&projection, &catalog, &mut staged, "third")?;
    assert_eq!(budget.used_bytes(), descriptors + text_bytes(5)?);
    let baseline = projection.baseline(staged, &catalog, GENERATION, 1)?;
    let [NorthwardData::Telemetry(data)] = baseline.data() else {
        return Err(anyhow!("replacement lost report group"));
    };
    let (Some(NGValue::String(first)), Some(NGValue::String(second))) =
        (&data.values[0].value, &data.values[1].value)
    else {
        return Err(anyhow!("replacement lost text type"));
    };
    assert_eq!(first.as_ref(), "third");
    assert!(Arc::ptr_eq(first, second));
    drop(baseline);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn a_later_invalid_alias_cannot_publish_a_partial_physical_group() -> AnyhowResult<()> {
    let (catalog, projection, budget) = text_projection(&[
        Transform::default(),
        Transform {
            transform_data_type: Some(DataType::Float64),
            ..Transform::default()
        },
    ])?;
    let mut staged = StagedFields::new(&projection)?;
    stage_text(&projection, &catalog, &mut staged, "2.5")?;
    assert!(stage_text(&projection, &catalog, &mut staged, "not-a-number").is_err());
    assert!(projection
        .take_patches(&mut staged, &catalog, GENERATION, 1)
        .is_err());
    assert!(projection
        .baseline(staged, &catalog, GENERATION, 1)
        .is_err());
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}

#[test]
fn repeated_patch_receipts_retire_the_shared_body_and_reuse_descriptors() -> AnyhowResult<()> {
    let (catalog, projection, budget) =
        text_projection(&[Transform::default(), Transform::default()])?;
    let mut staged = StagedFields::new(&projection)?;
    let descriptors = budget.used_bytes();
    for text in ["first", "second body with a different length", "third"] {
        stage_text(&projection, &catalog, &mut staged, text)?;
        assert_eq!(budget.used_bytes(), descriptors + text_bytes(text.len())?);
        let patches = projection.take_patches(&mut staged, &catalog, GENERATION, 1)?;
        assert_eq!(patches.data().len(), 2);
        let (Some(NGValue::String(first)), Some(NGValue::String(second))) =
            (&patches.data()[0].value, &patches.data()[1].value)
        else {
            return Err(anyhow!(
                "patch aliases lost their physical text representation"
            ));
        };
        assert_eq!(first.as_ref(), text);
        assert!(Arc::ptr_eq(first, second));
        drop(patches);
        assert_eq!(budget.used_bytes(), descriptors);
    }
    drop(staged);
    assert_eq!(
        budget.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    Ok(())
}
