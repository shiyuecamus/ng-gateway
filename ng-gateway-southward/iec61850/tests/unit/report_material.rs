//! Physical text sharing, independent logical transforms and failed-group fencing.

use super::*;
use crate::association;
use ::anyhow::Result as AnyhowResult;
use data::AccessResult;
use mms::Limits;
use ng_gateway_sdk::admission::ByteBudget;
use report::{
    order::{Decision, Disposition},
    Limits as ReportLimits,
};
use std::alloc::Layout;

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
    let projection = ReportProjection::compile(
        vec![Shape::Visible(-255), Shape::Bits(-13), Shape::Signed(8)]
            .into_iter()
            .map(|shape| MemberType::new(Arc::new(shape), &[], &channel.config.limits, &mut 0))
            .collect::<DriverResult<Vec<_>>>()?,
        &catalog.reports[0],
        &catalog,
        &mut 0,
        &channel.config.limits,
        budget.clone(),
    )?;
    Ok((catalog, projection, budget))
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
