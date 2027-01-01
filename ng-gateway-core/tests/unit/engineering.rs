use super::{
    assets::Assets, browse::Browser, input::Source, mapping::Mapper,
    quota_meter::EngineeringQuotaMeter, service::EngineeringService, validator::SchemaValidator,
    worker_fixture::FAULT_WORKER,
};
use crate::{auth::tests::Fixture, request_input_fixture};
use bytes::Bytes;
use futures::executor;
use ng_gateway_domain::{
    authentication::AuthenticationAuthority,
    domain::engineering::{
        AssetSource, BrowseDeclaration, BrowseLocation, BrowseRequest, ControlPolicy,
        CountResolution, DataDeclaration, FieldTarget, MappingPurpose, MappingRequest,
        NodeComponent, PointMapping, PrimitiveOrigin, ReportMapping, ReportPointMapping,
        ReportReservation, SelectionClass, XmlEncoding,
    },
    enums::common::{AccessMode, DataPointType},
    error::{engineering::EngineeringError, lifecycle::StartupInterrupted, NGError},
    lifecycle::StartupContext,
    ports::engineering::Engineering,
    settings::EngineeringSettings,
};
use ng_gateway_runtime::admission::output::Buffer;
use ng_gateway_sdk::{
    engineering::{AssetDigest, Compiled, Originals, Provenance, ReadContext},
    error::DriverError,
};
#[cfg(unix)]
use ng_gateway_test_support::peer::ValidatorFault;
use ng_gateway_xsd::dialect::Dialect;
use ng_proto_iec61850::{
    engineering::{
        observation::{self, Fcd, Input as ObservedInput, Limits as ObservedLimits},
        FunctionalConstraint, Model,
    },
    mms::codec::{TypeComponent, TypeSpecification},
    scl::{Document, Limits, Profile},
};
use observation::{Fcd as ObservationFcd, Input, Limits as ObservationLimits};
use sha2::{Digest, Sha256};
use std::{
    error::Error as StdError,
    fs,
    io::Write,
    str as std_str,
    sync::Arc,
    thread,
    time::{Duration, Instant as TimeInstant},
};

use tokio::{runtime::Handle, task, time::Instant};
use tokio_util::sync::CancellationToken;

pub(super) const SOURCE: &str =
    include_str!("../../../ng-gateway-protocols/iec61850/tests/fixtures/scl/engineering.scd");

const SYMBOLIC_SOURCE: &str =
    include_str!("../../../ng-gateway-protocols/iec61850/tests/fixtures/scl/symbolic.scd");

/// Supporting bytes persist without a model, validator dependency or activation authority.
#[tokio::test]
async fn supporting_documents_keep_exact_bytes_and_never_compile_into_models(
) -> Result<(), Box<dyn StdError>> {
    let directory = tempfile::tempdir()?;
    let auth = Fixture::new().await?;
    let principal = auth.ready().await?;
    let database = auth.db.clone();
    let settings = EngineeringSettings {
        asset_dir: directory.path().join("assets"),
        ..EngineeringSettings::default()
    };
    let service = FAULT_WORKER
        .scope(
            directory.path().join("missing-worker"),
            EngineeringService::new(
                settings.clone(),
                auth.asset_reader(),
                auth.capture_store(),
                Handle::current(),
                Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
                auth.original_runtime.clone(),
            ),
        )
        .await?;
    assert!(service.status().document_import_available);
    assert!(!service.status().scl_import_available);
    assert!(!service.status().nsd_import_available);
    assert!(!service.status().goose_source_plan_available);
    assert!(service.status().mms_capture_available);
    let bytes = b"Opaque PICS laboratory material\0\xff".to_vec();
    let info = service
        .import_document(bytes.clone(), principal.clone())
        .await?;
    assert_eq!(info.source, AssetSource::Document {});
    assert_eq!(
        service.asset_info(info.digest).await?.source,
        AssetSource::Document {}
    );
    assert_eq!(service.original(info.digest).await?.bytes.as_ref(), bytes);
    assert!(matches!(
        service.preview(info.digest, 0, 1).await,
        Err(NGError::Engineering(EngineeringError::InvalidInput(_)))
    ));
    assert!(matches!(
        service
            .compile_mapping_fixture(info.digest, mapping_request())
            .await,
        Err(NGError::Engineering(EngineeringError::InvalidInput(_)))
    ));
    let duplicate = service
        .import_document(bytes.clone(), principal.clone())
        .await?;
    assert_eq!(duplicate.imported_by, format!("user:{}", principal.user_id));
    assert_eq!(auth.asset_reader().usage().await?, (1, bytes.len() as u64));
    service.shutdown().await?;
    drop(service);
    let restored = EngineeringService::new(
        settings,
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    assert_eq!(restored.original(info.digest).await?.bytes.as_ref(), bytes);
    assert_eq!(
        restored.asset_info(info.digest).await?.source,
        AssetSource::Document {}
    );
    restored.shutdown().await?;
    auth.service.stop().await?;
    database.close().await?;
    Ok(())
}

/// Length provenance survives presentation; missing evidence cannot admit element work.
#[test]
fn symbolic_array_browsing_exposes_instance_origin_and_fences_unknown_elements(
) -> Result<(), Box<dyn StdError>> {
    let model = Document::parse(SYMBOLIC_SOURCE.as_bytes(), Limits::default())?.compile()?;
    let browser = Browser::new(&model, AssetDigest::from([0; 32]), 64, 256 * 1024);
    let page = browser.page(BrowseRequest {
        location: data_location(&[("Vector", None)]),
        offset: 0,
        limit: 64,
    })?;
    let array = page
        .nodes
        .iter()
        .find(|node| node.name == "mag")
        .ok_or("array row")?;
    let BrowseDeclaration::Data {
        array_dimensions, ..
    } = &array.declaration
    else {
        return Err("expected an array declaration".into());
    };
    let axis = array_dimensions.first().ok_or("array dimension")?;
    let reference = axis.count_reference.as_ref().ok_or("count reference")?;
    assert_eq!(axis.count, Some(3));
    assert_eq!(reference.name, "numOfHar");
    assert_eq!(reference.value_kind.as_deref(), Some("RO"));
    assert!(matches!(
        reference.resolution,
        CountResolution::InstanceOverride
    ));
    assert_eq!(array.child_count, Some(3));
    assert!(array.target.is_some());
    let mapped = Mapper::new(&model, 8192, 16 * 1024 * 1024)
        .compile(AssetDigest::from([0; 32]), &mapping_request())?;
    assert_eq!(
        mapped.reports[0].members[3],
        serde_json::json!({
            "variable":{"domain":"PlantDomain","item":"GGIO1$MX$Vector$mag"},"selection":[1,"f"]
        })
    );
    let source = SYMBOLIC_SOURCE
        .replace("<Val>2</Val>", "")
        .replace("<DAI name=\"numOfHar\"><Val>3</Val></DAI>", "");
    let unknown = Document::parse(source.as_bytes(), Limits::default())?.compile()?;
    let browser = Browser::new(&unknown, AssetDigest::from([0; 32]), 64, 256 * 1024);
    let page = browser.page(BrowseRequest {
        location: data_location(&[("Vector", None)]),
        offset: 0,
        limit: 64,
    })?;
    let array = page
        .nodes
        .iter()
        .find(|node| node.name == "mag")
        .ok_or("unknown array row")?;
    let BrowseDeclaration::Data {
        array_dimensions, ..
    } = &array.declaration
    else {
        return Err("expected an unknown array declaration".into());
    };
    let axis = array_dimensions.first().ok_or("unknown array dimension")?;
    let reference = axis
        .count_reference
        .as_ref()
        .ok_or("unknown count reference")?;
    assert_eq!(axis.count, None);
    assert!(matches!(
        reference.resolution,
        CountResolution::MissingValue
    ));
    assert!(array.target.is_none());
    assert_eq!(array.child_count, None);
    assert!(matches!(
        browser.page(BrowseRequest {
            location: data_location(&[("Vector", None), ("mag", None)]),
            offset: 0,
            limit: 1,
        }),
        Err(EngineeringError::InvalidInput(_))
    ));
    assert!(matches!(
        Mapper::new(&unknown, 8192, 16 * 1024 * 1024)
            .compile(AssetDigest::from([0; 32]), &mapping_request()),
        Err(EngineeringError::InvalidInput(_))
    ));
    Ok(())
}

/// Original count evidence and activation denial survive real SQLite and service restart.
#[tokio::test]
async fn symbolic_array_sources_keep_durable_provenance_without_fabricating_missing_lengths(
) -> Result<(), Box<dyn StdError>> {
    let directory = tempfile::tempdir()?;
    let auth = Fixture::new().await?;
    let principal = auth.ready().await?;
    let database = auth.db.clone();
    let settings = EngineeringSettings {
        asset_dir: directory.path().join("assets"),
        ..EngineeringSettings::default()
    };
    let service = EngineeringService::new(
        settings.clone(),
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let known = service
        .import_scl(SYMBOLIC_SOURCE.as_bytes().to_vec(), principal.clone())
        .await?;
    let unknown_source = SYMBOLIC_SOURCE
        .replace("<Val>2</Val>", "")
        .replace("<DAI name=\"numOfHar\"><Val>3</Val></DAI>", "");
    let unknown = service
        .import_scl(unknown_source.as_bytes().to_vec(), principal.clone())
        .await?;
    let mapped = service
        .compile_mapping_fixture(known.digest, mapping_request())
        .await?;
    assert_eq!(
        mapped.page.points[1].driver_config["configuration"]["valuePath"],
        serde_json::json!(["mag", 1, "f"])
    );
    drop(mapped);
    assert!(matches!(
        service
            .compile_mapping_fixture(unknown.digest, mapping_request())
            .await,
        Err(NGError::Engineering(EngineeringError::InvalidInput(_)))
    ));
    service.shutdown().await?;
    drop(service);
    let restored = EngineeringService::new(
        settings,
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    assert_eq!(
        restored.original(known.digest).await?.bytes.as_ref(),
        SYMBOLIC_SOURCE.as_bytes()
    );
    assert_eq!(
        restored.original(unknown.digest).await?.bytes.as_ref(),
        unknown_source.as_bytes()
    );
    let page = restored
        .browse_fixture(
            known.digest,
            BrowseRequest {
                location: data_location(&[("Vector", None)]),
                offset: 0,
                limit: 64,
            },
        )
        .await?;
    let array = page
        .page
        .nodes
        .iter()
        .find(|node| node.name == "mag")
        .ok_or("restored array")?;
    let BrowseDeclaration::Data {
        array_dimensions, ..
    } = &array.declaration
    else {
        return Err("expected a restored array declaration".into());
    };
    let axis = array_dimensions.first().ok_or("restored array dimension")?;
    let reference = axis
        .count_reference
        .as_ref()
        .ok_or("restored count reference")?;
    assert!(matches!(
        reference.resolution,
        CountResolution::InstanceOverride
    ));
    drop(page);
    assert!(matches!(
        restored
            .compile_mapping_fixture(unknown.digest, mapping_request())
            .await,
        Err(NGError::Engineering(EngineeringError::InvalidInput(_)))
    ));
    assert_eq!(auth.asset_reader().usage().await?.0, 2);
    restored.shutdown().await?;
    auth.service.stop().await?;
    database.close().await?;
    Ok(())
}

/// Compact multidimensional MMS evidence for browsing and complete scalar mapping.
fn nested_model() -> Result<Model, Box<dyn StdError>> {
    let root = TypeSpecification::Structure {
        packed: false,
        components: vec![TypeComponent {
            name: Some("mag".into()),
            specification: TypeSpecification::Array {
                packed: false,
                elements: 2,
                element: Box::new(TypeSpecification::Array {
                    packed: true,
                    elements: 3,
                    element: Box::new(TypeSpecification::Structure {
                        packed: false,
                        components: vec![TypeComponent {
                            name: Some("f".into()),
                            specification: TypeSpecification::FloatingPoint {
                                format_width: 32,
                                exponent_width: 8,
                            },
                        }],
                    }),
                }),
            },
        }],
    };
    let fcds = [Fcd {
        read: None,
        domain: "PlantDomain",
        logical_node: "GGIO1",
        object: "Vector",
        functional_constraint: FunctionalConstraint::Mx,
        specification: &root,
    }];
    Ok(Model::from_observations(
        ObservedInput {
            variable_directories: &[],
            named_types: &[],
            domains: &["PlantDomain"],
            fcds: &fcds,
            data_sets: &[],
            reports: &[],
        },
        ObservedLimits::default(),
    )?)
}

/// Lazy pages select one axis at a time and never expose a partly selected scalar.
#[test]
fn nested_array_browse_pages_preserve_every_dimension_and_selected_index(
) -> Result<(), Box<dyn StdError>> {
    let model = nested_model()?;
    let browser = Browser::new(&model, AssetDigest::from([0; 32]), 64, 256 * 1024);
    let outer = browser.page(BrowseRequest {
        location: data_location(&[("Vector", None), ("mag", None)]),
        offset: 0,
        limit: 1,
    })?;
    assert_eq!(outer.total, 2);
    assert!(
        matches!(&outer.nodes[0].declaration,BrowseDeclaration::Data {array_dimensions,indices,path,..} if array_dimensions.iter().map(|axis|axis.count).collect::<Vec<_>>()==[Some(2),Some(3)] && indices==&[0] && path[1].indices==[0])
    );
    assert_eq!(outer.nodes[0].child_count, Some(3));
    let inner = browser.page(BrowseRequest {
        location: outer.nodes[0].target.clone().ok_or("inner array target")?,
        offset: 2,
        limit: 1,
    })?;
    assert_eq!(inner.total, 3);
    assert!(
        matches!(&inner.nodes[0].declaration,BrowseDeclaration::Data{indices,..} if indices==&[0,2])
    );
    let leaf = browser.page(BrowseRequest {
        location: inner.nodes[0].target.clone().ok_or("element target")?,
        offset: 0,
        limit: 1,
    })?;
    assert_eq!(leaf.nodes[0].name, "f");
    assert!(
        matches!(&leaf.nodes[0].declaration,BrowseDeclaration::Data{path,..} if path[1].indices==[0,2] && path[2].indices.is_empty())
    );
    assert!(leaf.nodes[0].target.is_none());
    let mut bad = data_location(&[("Vector", None), ("mag", None)]);
    if let BrowseLocation::Data { path, .. } = &mut bad {
        path[1].indices = vec![0, 3];
    }
    assert!(matches!(
        browser.page(BrowseRequest {
            location: bad,
            offset: 0,
            limit: 1
        }),
        Err(EngineeringError::InvalidInput(_))
    ));
    assert!(matches!(
        Browser::new(&model, AssetDigest::from([0; 32]), 64, 1).page(BrowseRequest {
            location: data_location(&[("Vector", None), ("mag", None)]),
            offset: 0,
            limit: 1
        }),
        Err(EngineeringError::Capacity(_))
    ));
    Ok(())
}

/// Multidimensional paths compile to consecutive native indices and reject the old wire field.
#[test]
fn nested_scalar_mapping_emits_complete_native_path_and_rejects_partial_or_legacy_selection(
) -> Result<(), Box<dyn StdError>> {
    let model = nested_model()?;
    let mut request = mapping_request();
    request.access_point = None;
    request.points.remove(0);
    request.reports.clear();
    let MappingPurpose::Read { value, .. } = &mut request.points[0].purpose else {
        return Err("read fixture".into());
    };
    value.path[1].indices = vec![0, 2];
    let mapped =
        Mapper::new(&model, 64, 256 * 1024).compile(AssetDigest::from([0; 32]), &request)?;
    assert_eq!(
        mapped.points[0].driver_config["configuration"]["valuePath"],
        serde_json::json!(["mag", 0, 2, "f"])
    );
    let mut wire = serde_json::to_value(&request)?;
    wire["points"][0]["purpose"]["value"]["path"][1]["index"] = serde_json::json!(0);
    assert!(serde_json::from_value::<MappingRequest>(wire).is_err());
    let MappingPurpose::Read { value, .. } = &mut request.points[0].purpose else {
        return Err("read fixture".into());
    };
    value.path[1].indices = vec![0];
    assert!(matches!(
        Mapper::new(&model, 64, 256 * 1024).compile(AssetDigest::from([0; 32]), &request),
        Err(EngineeringError::InvalidInput(_))
    ));
    let mut wire = serde_json::to_value(&request)?;
    wire["points"][0]["purpose"]["value"]["path"][1]["indices"] = serde_json::json!(vec![0; 65]);
    assert!(serde_json::from_value::<MappingRequest>(wire).is_err());
    Ok(())
}

pub(super) fn encoded(encoding: XmlEncoding) -> Vec<u8> {
    let name = if encoding == XmlEncoding::Utf16Le {
        "UTF-16LE"
    } else {
        "UTF-16BE"
    };
    let text = SOURCE.replace("encoding=\"UTF-8\"", &format!("encoding=\"{name}\""));
    let mut bytes = if encoding == XmlEncoding::Utf16Le {
        vec![0xff, 0xfe]
    } else {
        vec![0xfe, 0xff]
    };
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&if encoding == XmlEncoding::Utf16Le {
            unit.to_le_bytes()
        } else {
            unit.to_be_bytes()
        });
    }
    bytes
}

#[test]
fn original_utf16_identity_survives_canonical_parsing_and_contradictions_fail(
) -> Result<(), Box<dyn StdError>> {
    for encoding in [XmlEncoding::Utf16Le, XmlEncoding::Utf16Be] {
        let bytes = encoded(encoding);
        let source = Source::parse_scl(Bytes::from(bytes.clone()), Limits::default())?;
        assert_eq!(source.original.as_ref(), bytes);
        assert!(
            matches!(source.metadata(), AssetSource::Scl { encoding: actual, .. } if actual == encoding)
        );
        assert_eq!(
            source.scl_input().ok_or("SCL input")?.0,
            Profile::Edition2_1
        );
        let canonical = std_str::from_utf8(source.scl_input().ok_or("SCL input")?.1)?;
        assert!(canonical.contains("encoding=\"UTF-8\""));
        assert!(!canonical.contains("UTF-16"));
        assert_ne!(
            source.original.as_ref(),
            source.scl_input().ok_or("SCL input")?.1
        );
        let mut bad = bytes;
        bad.pop();
        assert!(Source::parse_scl(Bytes::from(bad), Limits::default()).is_err());
    }
    let mut bad = vec![0xff, 0xfe];
    for unit in SOURCE.encode_utf16() {
        bad.extend_from_slice(&unit.to_le_bytes());
    }
    assert!(matches!(
        Source::parse_scl(Bytes::from(bad), Limits::default()),
        Err(EngineeringError::InvalidInput(_))
    ));
    Ok(())
}

#[tokio::test]
async fn offline_asset_upload_preview_original_and_restart_use_the_real_validator(
) -> Result<(), Box<dyn StdError>> {
    let directory = tempfile::tempdir()?;
    let auth = Fixture::new().await?;
    let principal = auth.ready().await?;
    let database = auth.db.clone();
    let settings = EngineeringSettings {
        asset_dir: directory.path().join("assets"),
        ..EngineeringSettings::default()
    };
    let service = EngineeringService::new(
        settings.clone(),
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    assert!(
        service.status().scl_import_available,
        "{:?}",
        service.status()
    );
    let info = service
        .import_scl(SOURCE.as_bytes().to_vec(), principal.clone())
        .await?;
    let preview = service.preview(info.digest, 0, 1).await?.page;
    assert_eq!(preview.total_servers, 1);
    assert_eq!(preview.servers[0].ied_name.as_deref(), Some("IED1"));
    assert_eq!(preview.servers[0].access_point_count, 2);
    assert_eq!(preview.servers[0].report_count, 2);
    assert_eq!(
        service.original(info.digest).await?.bytes.as_ref(),
        SOURCE.as_bytes()
    );
    assert_eq!(auth.asset_reader().usage().await?, (1, SOURCE.len() as u64));
    let duplicate = service
        .import_scl(SOURCE.as_bytes().to_vec(), principal.clone())
        .await?;
    assert_eq!(duplicate.digest, info.digest);
    assert_eq!(duplicate.imported_by, format!("user:{}", principal.user_id));
    service.shutdown().await?;
    drop(service);
    let reopened = EngineeringService::new(
        settings,
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    assert_eq!(
        reopened.preview(info.digest, 0, 1).await?.page.servers[0].logical_node_count,
        2
    );
    reopened.shutdown().await?;
    auth.service.stop().await?;
    database.close().await?;
    Ok(())
}

#[tokio::test]
async fn schema_or_semantic_failure_leaves_no_source_catalog_or_partial_model(
) -> Result<(), Box<dyn StdError>> {
    let directory = tempfile::tempdir()?;
    let auth = Fixture::new().await?;
    let principal = auth.ready().await?;
    let database = auth.db.clone();
    let settings = EngineeringSettings {
        asset_dir: directory.path().join("assets"),
        ..EngineeringSettings::default()
    };
    let service = EngineeringService::new(
        settings.clone(),
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let schema_invalid = SOURCE.replace(
        "<Header id=\"ng-engineering-laboratory\" nameStructure=\"IEDName\"/>",
        "<Header/>",
    );
    assert!(matches!(
        service
            .import_scl(schema_invalid.into_bytes(), principal.clone())
            .await,
        Err(NGError::Engineering(EngineeringError::SchemaRejected(_)))
    ));
    let semantic_invalid = SOURCE.replace("<Val>true</Val>", "<Val>not-a-boolean</Val>");
    assert!(matches!(
        service
            .import_scl(semantic_invalid.into_bytes(), principal.clone())
            .await,
        Err(NGError::Engineering(EngineeringError::InvalidInput(_)))
    ));
    assert_eq!(auth.asset_reader().usage().await?, (0, 0));
    assert!(!fs::read_dir(&settings.asset_dir)?
        .filter_map(Result::ok)
        .any(|entry| entry
            .path()
            .extension()
            .is_some_and(|extension| extension == "xml")));
    service.shutdown().await?;
    auth.service.stop().await?;
    database.close().await?;
    Ok(())
}

#[tokio::test]
async fn utf16_upload_preserves_download_bytes_and_enforces_durable_quota(
) -> Result<(), Box<dyn StdError>> {
    let directory = tempfile::tempdir()?;
    let auth = Fixture::new().await?;
    let principal = auth.ready().await?;
    let database = auth.db.clone();
    let settings = EngineeringSettings {
        asset_dir: directory.path().join("assets"),
        max_assets: 1,
        ..EngineeringSettings::default()
    };
    let service = EngineeringService::new(
        settings,
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let bytes = encoded(XmlEncoding::Utf16Le);
    let info = service.import_scl(bytes.clone(), principal.clone()).await?;
    assert!(matches!(
        info.source,
        AssetSource::Scl {
            encoding: XmlEncoding::Utf16Le,
            ..
        }
    ));
    assert_eq!(service.original(info.digest).await?.bytes.as_ref(), bytes);
    assert!(matches!(
        service
            .import_scl(SOURCE.as_bytes().to_vec(), principal.clone())
            .await,
        Err(NGError::Engineering(EngineeringError::Capacity(_)))
    ));
    assert_eq!(auth.asset_reader().usage().await?, (1, bytes.len() as u64));
    service.shutdown().await?;
    auth.service.stop().await?;
    database.close().await?;
    Ok(())
}

#[tokio::test]
async fn missing_validator_and_changed_source_cannot_be_reported_as_valid(
) -> Result<(), Box<dyn StdError>> {
    let directory = tempfile::tempdir()?;
    let auth = Fixture::new().await?;
    let principal = auth.ready().await?;
    let database = auth.db.clone();
    let settings = EngineeringSettings {
        asset_dir: directory.path().join("assets"),
        ..EngineeringSettings::default()
    };
    let service = EngineeringService::new(
        settings.clone(),
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let info = service
        .import_scl(SOURCE.as_bytes().to_vec(), principal.clone())
        .await?;
    fs::write(
        settings.asset_dir.join(format!("{}.source", info.digest)),
        vec![b'x'; SOURCE.len()],
    )?;
    assert!(matches!(
        service.original(info.digest).await,
        Err(NGError::Engineering(EngineeringError::Integrity(_)))
    ));
    service.shutdown().await?;
    drop(service);
    let unavailable = FAULT_WORKER
        .scope(
            directory.path().join("missing-worker"),
            EngineeringService::new(
                settings,
                auth.asset_reader(),
                auth.capture_store(),
                Handle::current(),
                Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
                auth.original_runtime.clone(),
            ),
        )
        .await?;
    assert!(!unavailable.status().scl_import_available);
    assert!(unavailable.status().unavailable_reason.is_some());
    unavailable.shutdown().await?;
    auth.service.stop().await?;
    database.close().await?;
    Ok(())
}

/// Unknown trees in the private asset root are never followed, removed or migrated.
#[test]
fn unowned_asset_directories_are_preserved_and_rejected() -> Result<(), Box<dyn StdError>> {
    let root = tempfile::tempdir()?;
    let foreign = root.path().join("unexpected");
    fs::create_dir(&foreign)?;
    let marker = foreign.join("unrelated");
    fs::write(&marker, b"preserve")?;
    let settings = EngineeringSettings {
        asset_dir: root.path().to_path_buf(),
        ..EngineeringSettings::default()
    };
    assert!(matches!(
        Assets::open(settings, &[]),
        Err(EngineeringError::Integrity(
            "unexpected entry in private engineering directory"
        ))
    ));
    assert_eq!(fs::read(marker)?, b"preserve");
    Ok(())
}

/// A truncated or contradictory result cannot prove either side of a schema probe.
#[test]
fn verdicts_require_completed_input_and_matching_exit_and_output() -> Result<(), Box<dyn StdError>>
{
    let quota = Arc::new(EngineeringQuotaMeter::new());
    let validator = SchemaValidator::new(EngineeringSettings::default(), Arc::clone(&quota))?;
    for (exit, marker, sent, diagnostic) in [
        (Some(0), b"".as_slice(), true, b"".as_slice()),
        (Some(0), b"VV", true, b""),
        (Some(0), b"V", false, b""),
        (Some(0), b"V", true, b"stray"),
        (Some(3), b"R", false, b""),
        (Some(3), b"R", true, b""),
        (Some(3), b"R", true, b"   "),
        (Some(3), b"R", true, b"\xff"),
        (Some(3), b"V", true, b""),
        (Some(3), b"R", true, b"stray\nline"),
        (Some(80), b"", true, b"stray"),
        (Some(81), b"", true, b"stray"),
        (Some(82), b"", true, b"stray"),
        (Some(80), b"V", true, b""),
        (Some(81), b"R", true, b""),
        (Some(82), b"R", true, b""),
        (Some(83), b"", true, b""),
        (None, b"V", true, b""),
    ] {
        assert!(matches!(
            validator.outcome(exit, sent, marker, diagnostic),
            Err(EngineeringError::ValidatorUnavailable(_))
        ));
    }
    assert!(matches!(
        validator.outcome(Some(80), false, b"", b""),
        Err(EngineeringError::Capacity("XSD worker heap"))
    ));
    assert!(matches!(
        validator.outcome(Some(81), true, b"", b""),
        Err(EngineeringError::Capacity("XSD worker allocations"))
    ));
    assert!(matches!(
        validator.outcome(Some(82), true, b"", b""),
        Err(EngineeringError::DiagnosticLimit)
    ));
    let counts = quota.snapshot();
    assert_eq!(counts.refused_validator_heap, 1);
    assert_eq!(counts.refused_validator_native_memory, 1);
    assert_eq!(counts.refused_validator_diagnostics, 1);
    assert_eq!(counts.refused_validator_deadlines, 0);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn contradictory_worker_verdicts_fail_in_the_real_subprocess() -> Result<(), Box<dyn StdError>>
{
    let directory = tempfile::tempdir()?;
    for fault in [ValidatorFault::MissingVerdict, ValidatorFault::WrongVerdict] {
        let validator = FAULT_WORKER.sync_scope(fault.install(directory.path())?, || {
            SchemaValidator::new(
                EngineeringSettings::default(),
                Arc::new(EngineeringQuotaMeter::new()),
            )
        })?;
        assert!(matches!(
            validator
                .validate(
                    Dialect::Scl(Profile::Edition2_1),
                    Bytes::from_static(b"<SCL/>"),
                    6,
                    CancellationToken::new(),
                    Instant::now() + Duration::from_secs(2)
                )
                .await,
            Err(EngineeringError::ValidatorUnavailable(_))
        ));
    }
    Ok(())
}

#[tokio::test]
async fn validator_failure_cancellation_and_expired_input_have_owned_terminal_results(
) -> Result<(), Box<dyn StdError>> {
    let quota = Arc::new(EngineeringQuotaMeter::new());
    let validator = SchemaValidator::new(EngineeringSettings::default(), Arc::clone(&quota))?;
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(matches!(
        validator
            .validate(
                Dialect::Scl(Profile::Edition2_1),
                Bytes::from_static(b"<SCL/>"),
                6,
                &cancelled,
                Instant::now() + Duration::from_secs(1)
            )
            .await,
        Err(EngineeringError::Stopping)
    ));
    assert!(matches!(
        validator
            .validate(
                Dialect::Scl(Profile::Edition2_1),
                Bytes::from_static(b"<SCL/>"),
                6,
                CancellationToken::new(),
                Instant::now()
            )
            .await,
        Err(EngineeringError::Deadline)
    ));
    assert_eq!(quota.snapshot().refused_validator_deadlines, 1);
    let expired = Instant::now();
    let revoked = CancellationToken::new();
    revoked.cancel();
    assert!(matches!(
        validator.check_authority(&revoked.into(), expired).await,
        Err(EngineeringError::Stopping)
    ));
    assert_eq!(quota.snapshot().refused_validator_deadlines, 1);
    assert!(matches!(
        validator
            .check_authority(&CancellationToken::new().into(), expired)
            .await,
        Err(EngineeringError::Deadline)
    ));
    assert_eq!(quota.snapshot().refused_validator_deadlines, 2);
    Ok(())
}

#[tokio::test]
async fn revoked_process_startup_never_publishes_a_degraded_service(
) -> Result<(), Box<dyn StdError>> {
    let directory = tempfile::tempdir()?;
    let auth = Fixture::new().await?;
    for cancelled in [true, false] {
        let token = CancellationToken::new();
        if cancelled {
            token.cancel();
        }
        let startup = StartupContext {
            deadline: TimeInstant::now(),
            cancellation: token.into(),
        };
        let result = EngineeringService::prepare(
            &startup,
            EngineeringSettings {
                asset_dir: directory.path().join("assets"),
                ..EngineeringSettings::default()
            },
            auth.asset_reader(),
            auth.capture_store(),
            Handle::current(),
            Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
            auth.original_runtime.clone(),
        )
        .await;
        match result {
            Err(NGError::StartupInterrupted(StartupInterrupted::Cancelled)) => assert!(cancelled),
            Err(NGError::StartupInterrupted(StartupInterrupted::Deadline { deadline })) => {
                assert!(!cancelled);
                assert_eq!(deadline, startup.deadline);
            }
            _ => return Err("interrupted process startup was not propagated".into()),
        }
    }
    assert!(!directory.path().join("assets").exists());
    auth.service.stop().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn boot_probes_obey_the_original_deadline_and_revoke_an_active_child(
) -> Result<(), Box<dyn StdError>> {
    let directory = tempfile::tempdir()?;
    let quota = Arc::new(EngineeringQuotaMeter::new());
    let validator = FAULT_WORKER
        .sync_scope(ValidatorFault::Deadline.install(directory.path())?, || {
            SchemaValidator::new(EngineeringSettings::default(), Arc::clone(&quota))
        })?;
    let token = CancellationToken::new();
    let mut startup = StartupContext {
        deadline: TimeInstant::now() + Duration::from_millis(100),
        cancellation: (&token).into(),
    };
    let began = TimeInstant::now();
    assert!(matches!(
        validator.probe(&startup).await,
        Err(EngineeringError::Deadline)
    ));
    assert!(began.elapsed() < Duration::from_secs(2));
    assert_eq!(quota.snapshot().refused_validator_deadlines, 1);
    startup.deadline = TimeInstant::now() + Duration::from_secs(5);
    let (outcome, ()) = tokio::join!(biased;
        validator.probe(&startup),
        async {
            task::yield_now().await;
            token.cancel();
        }
    );
    assert!(matches!(outcome, Err(EngineeringError::Stopping)));
    assert_eq!(quota.snapshot().refused_validator_deadlines, 1);
    assert!(validator.unavailable_reason().is_none());
    Ok(())
}

#[tokio::test]
async fn validator_quota_observes_real_probe_refusals_and_preserves_recovery(
) -> Result<(), Box<dyn StdError>> {
    let directory = tempfile::tempdir()?;
    let auth = Fixture::new().await?;
    let _principal = auth.ready().await?;
    let defaults = EngineeringSettings {
        asset_dir: directory.path().join("assets"),
        ..EngineeringSettings::default()
    };
    for (heap, diagnostics, expected_heap, expected_diagnostics) in [
        (8192, defaults.max_diagnostic_bytes, 1, 0),
        (defaults.validator_heap_bytes, 1, 0, 1),
    ] {
        let service = EngineeringService::new(
            EngineeringSettings {
                validator_heap_bytes: heap,
                max_diagnostic_bytes: diagnostics,
                ..defaults.clone()
            },
            auth.asset_reader(),
            auth.capture_store(),
            Handle::current(),
            Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
            auth.original_runtime.clone(),
        )
        .await?;
        let snapshot = service.validator_quota_snapshot();
        assert!(snapshot.accepting);
        assert!(!snapshot.validator_ready);
        #[cfg(not(target_os = "linux"))]
        assert!(snapshot.validator_address_space_bytes.is_none());
        #[cfg(target_os = "linux")]
        assert_eq!(
            snapshot.validator_address_space_bytes.0,
            defaults.validator_address_space_bytes
        );
        assert_eq!(snapshot.validator_heap_bytes.0, heap);
        assert_eq!(snapshot.refused_validator_heap.0, expected_heap);
        assert_eq!(
            snapshot.refused_validator_diagnostics.0,
            expected_diagnostics
        );
        assert_eq!(snapshot.refused_validator_deadlines.0, 0);
        assert_eq!(snapshot.refused_validator_native_memory.0, 0);
        assert!(service.status().document_import_available);
        assert_eq!(auth.asset_reader().usage().await?, (0, 0));
        service.shutdown().await?;
    }
    let restored = EngineeringService::new(
        defaults,
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let recovered = restored.validator_quota_snapshot();
    assert!(
        recovered.validator_ready,
        "{:?}",
        restored.status().unavailable_reason
    );
    assert_eq!(recovered.refused_validator_heap.0, 0);
    assert_eq!(recovered.refused_validator_diagnostics.0, 0);
    restored.shutdown().await?;
    auth.service.stop().await?;
    auth.db.close().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn header_id_probe_rejects_a_worker_blaming_the_supplied_uuid(
) -> Result<(), Box<dyn StdError>> {
    let directory = tempfile::tempdir()?;
    let validator = FAULT_WORKER.sync_scope(
        ValidatorFault::WrongRejection.install(directory.path())?,
        || {
            SchemaValidator::new(
                EngineeringSettings::default(),
                Arc::new(EngineeringQuotaMeter::new()),
            )
        },
    )?;
    let startup = StartupContext {
        deadline: TimeInstant::now() + Duration::from_secs(10),
        cancellation: CancellationToken::new().into(),
    };
    let error = validator.probe(&startup).await;
    assert!(
        matches!(&error, Err(EngineeringError::ValidatorUnavailable(reason))
            if reason.contains("2007C5") && reason.contains("Header/1/1 @id")),
        "wrong rejection passed the Header probe: {error:?}"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn backend_rejecting_valid_unsigned_whitespace_cannot_admit_engineering_models(
) -> Result<(), Box<dyn StdError>> {
    let directory = tempfile::tempdir()?;
    let backend = ValidatorFault::RejectWhitespace.install(directory.path())?;
    let auth = Fixture::new().await?;
    let principal = auth.ready().await?;
    let settings = EngineeringSettings {
        asset_dir: directory.path().join("assets"),
        ..EngineeringSettings::default()
    };
    let service = FAULT_WORKER
        .scope(
            backend,
            EngineeringService::new(
                settings,
                auth.asset_reader(),
                auth.capture_store(),
                Handle::current(),
                Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
                auth.original_runtime.clone(),
            ),
        )
        .await?;
    assert!(service.status().document_import_available);
    assert!(!service.status().scl_import_available);
    assert!(!service.status().nsd_import_available);
    assert!(service
        .status()
        .unavailable_reason
        .as_deref()
        .is_some_and(|reason| reason.contains("valid NSD whitespace/role acceptance probe")));

    assert!(matches!(
        service
            .import_scl(SOURCE.as_bytes().to_vec(), principal)
            .await,
        Err(NGError::Engineering(
            EngineeringError::ValidatorUnavailable(_)
        ))
    ));
    assert_eq!(auth.asset_reader().usage().await?.0, 0);
    service.shutdown().await?;
    auth.service.stop().await?;
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn exiting_worker_charges_the_marker_and_diagnostic_together() -> Result<(), Box<dyn StdError>>
{
    let directory = tempfile::tempdir()?;
    let worker = ValidatorFault::RejectWhitespace.install(directory.path())?;
    let reason = "cvc-complex-type.4 Header/1/1 @id";
    let input =
        Bytes::from_static(b"<SCL xmlns='http://www.iec.ch/61850/2003/SCL'><Header/></SCL>");
    for maximum in [reason.len() + 1, reason.len()] {
        let quota = Arc::new(EngineeringQuotaMeter::new());
        let settings = EngineeringSettings {
            max_diagnostic_bytes: maximum,
            ..EngineeringSettings::default()
        };
        let validator = FAULT_WORKER.sync_scope(worker.clone(), || {
            SchemaValidator::new(settings, Arc::clone(&quota))
        })?;
        let result = validator
            .validate(
                Dialect::Scl(Profile::Edition1),
                input.clone(),
                input.len(),
                CancellationToken::new(),
                Instant::now() + Duration::from_secs(3),
            )
            .await;
        let limited = maximum == reason.len();
        if limited {
            assert!(
                matches!(result, Err(EngineeringError::DiagnosticLimit)),
                "{result:?}"
            );
        } else {
            assert!(
                matches!(result, Err(EngineeringError::SchemaRejected(ref actual)) if actual == reason),
                "{result:?}"
            );
        }
        let counts = quota.snapshot();
        assert_eq!(counts.refused_validator_diagnostics, u64::from(limited));
        assert_eq!(counts.refused_validator_deadlines, 0);
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn output_flood_and_live_timeout_do_not_detach_validator_owners(
) -> Result<(), Box<dyn StdError>> {
    let directory = tempfile::tempdir()?;
    let settings = EngineeringSettings {
        max_diagnostic_bytes: 128,
        validator_timeout_ms: 2000,
        ..EngineeringSettings::default()
    };
    let quota = Arc::new(EngineeringQuotaMeter::new());
    let validator = FAULT_WORKER.sync_scope(
        ValidatorFault::DiagnosticFlood.install(directory.path())?,
        || SchemaValidator::new(settings, Arc::clone(&quota)),
    )?;
    let flood = validator
        .validate(
            Dialect::Scl(Profile::Edition2_1),
            Bytes::from_static(b"<SCL/>"),
            6,
            CancellationToken::new(),
            Instant::now() + Duration::from_secs(3),
        )
        .await;
    assert!(
        matches!(flood, Err(EngineeringError::DiagnosticLimit)),
        "unexpected flood outcome: {flood:?}"
    );
    assert_eq!(quota.snapshot().refused_validator_diagnostics, 1);
    let settings = EngineeringSettings {
        validator_timeout_ms: 100,
        ..EngineeringSettings::default()
    };
    let quota = Arc::new(EngineeringQuotaMeter::new());
    let validator = FAULT_WORKER
        .sync_scope(ValidatorFault::Deadline.install(directory.path())?, || {
            SchemaValidator::new(settings, Arc::clone(&quota))
        })?;
    let started = Instant::now();
    assert!(matches!(
        validator
            .validate(
                Dialect::Scl(Profile::Edition2_1),
                Bytes::from_static(b"<SCL/>"),
                6,
                CancellationToken::new(),
                Instant::now() + Duration::from_secs(1)
            )
            .await,
        Err(EngineeringError::Deadline)
    ));
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(quota.snapshot().refused_validator_deadlines, 1);
    let cancelled = CancellationToken::new();
    let (result, ()) = tokio::join!(
        validator.validate(
            Dialect::Scl(Profile::Edition2_1),
            Bytes::from_static(b"<SCL/>"),
            6,
            &cancelled,
            Instant::now() + Duration::from_secs(1)
        ),
        async {
            task::yield_now().await;
            cancelled.cancel();
        }
    );
    assert!(matches!(result, Err(EngineeringError::Stopping)));
    assert_eq!(quota.snapshot().refused_validator_deadlines, 1);
    Ok(())
}

#[tokio::test]
async fn output_bytes_keep_their_reservation_and_release_only_after_the_last_clone(
) -> Result<(), Box<dyn StdError>> {
    let directory = tempfile::tempdir()?;
    let auth = Fixture::new().await?;
    let principal = auth.ready().await?;
    let database = auth.db.clone();
    let settings = EngineeringSettings {
        asset_dir: directory.path().join("assets"),
        max_jobs: 1,
        max_input_bytes: SOURCE.len(),
        ..EngineeringSettings::default()
    };
    let service = EngineeringService::new(
        settings,
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let info = service
        .import_scl(SOURCE.as_bytes().to_vec(), principal.clone())
        .await?;
    let original = service.original(info.digest).await?;
    let clone = original.bytes.clone();
    drop(original);
    assert!(matches!(
        service.original(info.digest).await,
        Err(NGError::Engineering(EngineeringError::Capacity(_)))
    ));
    drop(clone);
    assert_eq!(
        service.original(info.digest).await?.bytes.as_ref(),
        SOURCE.as_bytes()
    );
    service.shutdown().await?;
    auth.service.stop().await?;
    database.close().await?;
    Ok(())
}

/// Exact native addressing; a missing index is deliberately different from element zero.
fn data_location(components: &[(&str, Option<u32>)]) -> BrowseLocation {
    BrowseLocation::Data {
        server: 0,
        domain: "PlantDomain".into(),
        logical_node: "GGIO1".into(),
        path: components
            .iter()
            .map(|(name, index)| NodeComponent {
                name: (*name).into(),
                indices: index.iter().copied().collect(),
            })
            .collect(),
    }
}

#[test]
fn browse_preserves_native_addresses_logical_devices_fc_and_enum_ordinals(
) -> Result<(), Box<dyn StdError>> {
    let model = Document::parse(SOURCE.as_bytes(), Limits::default())?.compile()?;
    let digest = AssetDigest::from(<[u8; 32]>::from(Sha256::digest(SOURCE.as_bytes())));
    let browser = Browser::new(&model, digest, 64, 256 * 1024);
    let page = browser.page(BrowseRequest {
        location: BrowseLocation::AccessPoints { server: 0 },
        offset: 0,
        limit: 1,
    })?;
    assert_eq!(page.digest, digest);
    assert_eq!(page.total, 2);
    assert_eq!(page.nodes[0].name, "Main");
    let networks = browser.page(BrowseRequest {
        location: page.nodes[0].target.clone().ok_or("AP location absent")?,
        offset: 0,
        limit: 1,
    })?;
    assert_eq!(networks.nodes[0].name, "Station");
    let parameters = browser.page(BrowseRequest {
        location: networks.nodes[0]
            .target
            .clone()
            .ok_or("address location absent")?,
        offset: 0,
        limit: 1,
    })?;
    assert!(
        matches!(&parameters.nodes[0].declaration, BrowseDeclaration::AddressParameter { value } if value == "192.0.2.10")
    );
    let devices = browser.page(BrowseRequest {
        location: BrowseLocation::LogicalDevices { server: 0 },
        offset: 0,
        limit: 1,
    })?;
    assert_eq!(devices.nodes[0].name, "PlantDomain");
    assert!(
        matches!(&devices.nodes[0].declaration, BrowseDeclaration::LogicalDevice { domain, declared_instance } if domain == "PlantDomain" && declared_instance.as_deref() == Some("LD0"))
    );
    let nodes = browser.page(BrowseRequest {
        location: devices.nodes[0]
            .target
            .clone()
            .ok_or("LD location absent")?,
        offset: 0,
        limit: 2,
    })?;
    assert_eq!(
        nodes
            .nodes
            .iter()
            .map(|node| node.name.as_str())
            .collect::<Vec<_>>(),
        ["LLN0", "GGIO1"]
    );
    let objects = browser.page(BrowseRequest {
        location: nodes.nodes[1].target.clone().ok_or("LN location absent")?,
        offset: 0,
        limit: 2,
    })?;
    assert_eq!(
        objects
            .nodes
            .iter()
            .map(|node| node.name.as_str())
            .collect::<Vec<_>>(),
        ["Ind", "Vector"]
    );
    let attributes = browser.page(BrowseRequest {
        location: objects.nodes[0]
            .target
            .clone()
            .ok_or("DO location absent")?,
        offset: 0,
        limit: 3,
    })?;
    assert_eq!(
        attributes
            .nodes
            .iter()
            .map(|node| node.name.as_str())
            .collect::<Vec<_>>(),
        ["stVal", "q", "t"]
    );
    assert!(
        matches!(&attributes.nodes[0].declaration, BrowseDeclaration::Data { functional_constraint: Some(fc), definition: DataDeclaration::Value { data_type }, .. } if fc == "ST" && data_type.name == "boolean")
    );
    assert!(attributes.nodes[0].target.is_none());
    let mode = browser.page(BrowseRequest {
        location: BrowseLocation::Data {
            server: 0,
            domain: "PlantDomain".into(),
            logical_node: "LLN0".into(),
            path: vec![NodeComponent {
                name: "Mod".into(),
                indices: Vec::new(),
            }],
        },
        offset: 0,
        limit: 1,
    })?;
    let enums = browser.page(BrowseRequest {
        location: mode.nodes[0].target.clone().ok_or("enum location absent")?,
        offset: 1,
        limit: 1,
    })?;
    assert_eq!(enums.total, 2);
    assert_eq!(enums.nodes[0].name, "blocked");
    assert!(matches!(
        enums.nodes[0].declaration,
        BrowseDeclaration::EnumerationValue { ordinal: 2 }
    ));
    Ok(())
}

#[test]
fn browse_virtual_arrays_keep_zero_and_page_large_cardinality_without_expansion(
) -> Result<(), Box<dyn StdError>> {
    let source = SOURCE.replace("count=\"3\"", "count=\"65536\"");
    let model = Document::parse(source.as_bytes(), Limits::default())?.compile()?;
    let browser = Browser::new(&model, AssetDigest::from([0; 32]), 64, 256 * 1024);
    let array = data_location(&[("Vector", None), ("mag", None)]);
    let first = browser.page(BrowseRequest {
        location: array.clone(),
        offset: 0,
        limit: 1,
    })?;
    assert_eq!(first.total, 65536);
    assert!(
        matches!(&first.nodes[0].declaration, BrowseDeclaration::Data { path, indices, array_dimensions, .. } if indices == &[0] && array_dimensions[0].count == Some(65536) && path[1].indices == [0])
    );
    let child = browser.page(BrowseRequest {
        location: first.nodes[0]
            .target
            .clone()
            .ok_or("element location absent")?,
        offset: 0,
        limit: 1,
    })?;
    assert_eq!(child.nodes[0].name, "f");
    assert!(
        matches!(&child.nodes[0].declaration, BrowseDeclaration::Data { path, functional_constraint: Some(fc), definition: DataDeclaration::Value { data_type }, .. } if fc == "MX" && data_type.width_bits == Some(32) && path[1].indices == [0])
    );
    let last = browser.page(BrowseRequest {
        location: array.clone(),
        offset: 65535,
        limit: 64,
    })?;
    assert_eq!(last.nodes.len(), 1);
    assert!(matches!(
        &last.nodes[0].declaration,
        BrowseDeclaration::Data {
            indices,
            ..
        } if indices == &[65535]
    ));
    let empty = browser.page(BrowseRequest {
        location: array,
        offset: usize::MAX,
        limit: 1,
    })?;
    assert!(empty.nodes.is_empty());
    Ok(())
}

#[test]
fn browse_refuses_invalid_pages() -> Result<(), Box<dyn StdError>> {
    let model = Document::parse(SOURCE.as_bytes(), Limits::default())?.compile()?;
    let digest = AssetDigest::from([0; 32]);
    let browser = Browser::new(&model, digest, 64, 256 * 1024);
    for location in [
        data_location(&[("Vector", None), ("mag", None), ("f", None)]),
        data_location(&[("Vector", None), ("mag", Some(3))]),
        data_location(&[("Ind", None), ("stVal", Some(0))]),
        data_location(&[("Ind.stVal", None)]),
        data_location(&[("missing", None)]),
        data_location(&vec![("Ind", None); 65]),
        BrowseLocation::AccessPoints { server: 1 },
        BrowseLocation::AddressParameters {
            server: 0,
            access_point: "Main".into(),
            network: 1,
        },
    ] {
        assert!(matches!(
            browser.page(BrowseRequest {
                location,
                offset: 0,
                limit: 1
            }),
            Err(EngineeringError::InvalidInput(_))
        ));
    }
    assert!(browser
        .page(BrowseRequest {
            location: data_location(&[]),
            offset: 0,
            limit: 0
        })
        .is_err());
    assert!(browser
        .page(BrowseRequest {
            location: data_location(&[]),
            offset: 0,
            limit: 65
        })
        .is_err());
    let long_label = SOURCE.replace("blocked", &"&quot;".repeat(5000));
    let large_model = Document::parse(long_label.as_bytes(), Limits::default())?.compile()?;
    let large_browser = Browser::new(&large_model, digest, 64, 256 * 1024);
    let enum_location = BrowseLocation::EnumerationValues {
        server: 0,
        domain: "PlantDomain".into(),
        logical_node: "LLN0".into(),
        path: vec![
            NodeComponent {
                name: "Mod".into(),
                indices: Vec::new(),
            },
            NodeComponent {
                name: "stVal".into(),
                indices: Vec::new(),
            },
        ],
    };
    let escaped = large_browser.page(BrowseRequest {
        location: enum_location.clone(),
        offset: 1,
        limit: 1,
    })?;
    assert_eq!(escaped.nodes[0].name.len(), 5000);
    let small_browser = Browser::new(&large_model, digest, 64, 4096);
    assert!(matches!(
        small_browser.page(BrowseRequest {
            location: enum_location,
            offset: 1,
            limit: 1
        }),
        Err(EngineeringError::Capacity(_))
    ));
    let constrained = Browser::new(&model, digest, 64, 512);
    assert!(matches!(
        constrained.page(BrowseRequest {
            location: data_location(&[]),
            offset: 0,
            limit: 1
        }),
        Err(EngineeringError::Capacity(_))
    ));
    Ok(())
}

#[tokio::test]
async fn paged_output_admission_survives_uncollected_reply_and_last_http_body_clone(
) -> Result<(), Box<dyn StdError>> {
    let directory = tempfile::tempdir()?;
    let auth = Fixture::new().await?;
    let principal = auth.ready().await?;
    let database = auth.db.clone();
    let settings = EngineeringSettings {
        asset_dir: directory.path().join("assets"),
        max_jobs: 1,
        max_browse_bytes: 4096,
        ..EngineeringSettings::default()
    };
    let service = EngineeringService::new(
        settings,
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let info = service
        .import_scl(SOURCE.as_bytes().to_vec(), principal.clone())
        .await?;
    let preview = service.preview(info.digest, 0, 1).await?;
    assert!(matches!(
        service
            .browse_fixture(
                info.digest,
                BrowseRequest {
                    location: data_location(&[]),
                    offset: 0,
                    limit: 1
                }
            )
            .await,
        Err(NGError::Engineering(EngineeringError::Capacity(_)))
    ));
    let expected = serde_json::to_vec(&preview.page)?;
    let output_owner = request_input_fixture::output(&auth.original_runtime)?;
    let encoded = output_owner
        .clone()
        .sync_scope(|| preview.encode_json(&preview.page))?;
    let body = preview.into_body(encoded)?;
    assert_eq!(body.as_ref(), expected);
    let retained = body.clone();
    drop(body);
    assert!(matches!(
        service.preview(info.digest, 0, 1).await,
        Err(NGError::Engineering(EngineeringError::Capacity(_)))
    ));
    drop(retained);
    let page = service
        .browse_fixture(
            info.digest,
            BrowseRequest {
                location: data_location(&[]),
                offset: 0,
                limit: 1,
            },
        )
        .await?;
    assert_eq!(page.page.digest, info.digest);
    assert_eq!(page.page.nodes[0].name, "Ind");
    let mut excess = Buffer::new(output_owner)?;
    Write::write_all(&mut excess, &[0; 4097])?;
    assert!(matches!(
        page.into_body(excess),
        Err(NGError::Engineering(EngineeringError::Capacity(_)))
    ));
    let recovered = service.preview(info.digest, 0, 1).await?;
    drop(recovered);
    service.shutdown().await?;
    auth.service.stop().await?;
    database.close().await?;
    Ok(())
}

fn field_target(parts: &[(&str, Option<u32>)]) -> FieldTarget {
    FieldTarget {
        functional_constraint: None,
        domain: "PlantDomain".into(),
        logical_node: "GGIO1".into(),
        path: parts
            .iter()
            .map(|(name, index)| NodeComponent {
                name: (*name).into(),
                indices: index.iter().copied().collect(),
            })
            .collect(),
    }
}

fn mapping_request() -> MappingRequest {
    MappingRequest {
        server: 0,
        access_point: Some("Main".into()),
        points: vec![
            PointMapping {
                r#type: DataPointType::Telemetry,
                unit: None,
                name: "status".into(),
                key: "status".into(),
                purpose: MappingPurpose::Read {
                    value: field_target(&[("Ind", None), ("stVal", None)]),
                    quality: Some(field_target(&[("Ind", None), ("q", None)])),
                    source_time: Some(field_target(&[("Ind", None), ("t", None)])),
                },
            },
            PointMapping {
                r#type: DataPointType::Telemetry,
                unit: None,
                name: "array".into(),
                key: "array-1".into(),
                purpose: MappingPurpose::Read {
                    value: field_target(&[("Vector", None), ("mag", Some(1)), ("f", None)]),
                    quality: None,
                    source_time: None,
                },
            },
        ],
        reports: vec![ReportMapping {
            domain: "PlantDomain".into(),
            logical_node: "LLN0".into(),
            report_name: "urEvents01".into(),
            report_id: "DeclaredEvents".into(),
            reservation: ReportReservation::UrUnreserved,
            points: vec![
                ReportPointMapping {
                    point_index: 0,
                    value_member: 2,
                    quality_member: Some(0),
                    time_member: Some(4),
                },
                ReportPointMapping {
                    point_index: 1,
                    value_member: 3,
                    quality_member: None,
                    time_member: None,
                },
            ],
        }],
    }
}

#[test]
fn mapping_counts_live_selector_storage_without_accumulating_completed_lookups(
) -> Result<(), Box<dyn StdError>> {
    let model = Document::parse(SOURCE.as_bytes(), Limits::default())?.compile()?;
    let mut request = mapping_request();
    let first = request.points.remove(0);
    let member = request.reports[0].points.remove(0);
    // Many distinct business keys may share the same three concrete member paths.
    // The tree lookups finish one at a time. Every output and ordinal stays live.
    request.points = (0..5000)
        .map(|i| PointMapping {
            key: format!("status-{i}"),
            ..first.clone()
        })
        .collect();
    request.reports[0].points = (0..request.points.len())
        .map(|point_index| ReportPointMapping {
            point_index,
            ..member.clone()
        })
        .collect();
    let defaults = EngineeringSettings::default();
    let mapper = Mapper::new(
        &model,
        defaults.max_mapping_points,
        defaults.max_mapping_bytes,
    );
    let preview = mapper.compile(AssetDigest::from([0; 32]), &request)?;
    assert_eq!(preview.points.len(), 5000);
    assert_eq!(preview.reports[0].points.len(), 5000);
    assert_eq!(preview.reports[0].points[4999].point_index, 4999);
    assert_eq!(preview.points[4999].key, "status-4999");
    assert_eq!(
        preview.points[4999].driver_config["configuration"]["timePath"],
        serde_json::json!(["t"])
    );
    request.reports[0].points[4999].quality_member = Some(3);
    assert!(matches!(
        mapper.compile(AssetDigest::from([0; 32]), &request),
        Err(EngineeringError::InvalidInput(_))
    ));
    Ok(())
}

#[test]
fn mapping_compiles_effective_domain_all_semantic_fields_and_ordered_report_selectors(
) -> Result<(), Box<dyn StdError>> {
    let model = Document::parse(SOURCE.as_bytes(), Limits::default())?.compile()?;
    let preview = Mapper::new(&model, 8192, 16 * 1024 * 1024)
        .compile(AssetDigest::from([0; 32]), &mapping_request())?;
    assert_eq!(preview.devices.len(), 1);
    assert_eq!(preview.devices[0].domain, "PlantDomain");
    assert_eq!(
        preview.points[0].driver_config["configuration"]["objectReference"],
        "PlantDomain/GGIO1.Ind"
    );
    assert_eq!(
        preview.points[0].driver_config["configuration"]["qualityPath"],
        serde_json::json!(["q"])
    );
    assert_eq!(
        preview.points[0].driver_config["configuration"]["timePath"],
        serde_json::json!(["t"])
    );
    assert_eq!(
        preview.points[1].driver_config["configuration"]["valuePath"],
        serde_json::json!(["mag", 1, "f"])
    );
    assert_eq!(preview.reports[0].members.len(), 5);
    assert_eq!(preview.reports[0].members[1], preview.reports[0].members[2]);
    assert_eq!(
        preview.reports[0].members[3],
        serde_json::json!({"variable":{"domain":"PlantDomain","item":"GGIO1$MX$Vector$mag"},"selection":[1,"f"]})
    );
    assert_eq!(preview.reports[0].points[0].value_member, 2);
    Ok(())
}

/// Semantic rejection cannot persist an asset or reinterpret ix as another axis.
#[tokio::test]
async fn fcda_import_rejects_implicit_indices_and_maps_explicit_zero_without_persistence_gaps(
) -> Result<(), Box<dyn StdError>> {
    let directory = tempfile::tempdir()?;
    let auth = Fixture::new().await?;
    let principal = auth.ready().await?;
    let database = auth.db.clone();
    let settings = EngineeringSettings {
        asset_dir: directory.path().join("assets"),
        ..EngineeringSettings::default()
    };
    let service = EngineeringService::new(
        settings.clone(),
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let native = "daName=\"mag(1).f\" fc=\"MX\" ix=\"1\"";
    for replacement in [
        "daName=\"mag(0).f\" fc=\"MX\" ix=\"1\"",
        "daName=\"mag.f\" fc=\"MX\" ix=\"1\"",
        "daName=\"mag.f\" fc=\"MX\"",
        "daName=\"mag(3).f\" fc=\"MX\" ix=\"3\"",
    ] {
        let invalid = SOURCE.replace(native, replacement);
        assert_ne!(invalid, SOURCE);
        assert!(matches!(
            service
                .import_scl(invalid.into_bytes(), principal.clone())
                .await,
            Err(NGError::Engineering(EngineeringError::InvalidInput(_)))
        ));
        assert_eq!(auth.asset_reader().usage().await?, (0, 0));
    }
    let mut assets = Vec::new();
    for index in [0, 2] {
        let source = SOURCE.replace(
            native,
            &format!("daName=\"mag({index}).f\" fc=\"MX\" ix=\"{index}\""),
        );
        let original = source.into_bytes();
        let info = service
            .import_scl(original.clone(), principal.clone())
            .await?;
        let mut mapping = mapping_request();
        let MappingPurpose::Read { value, .. } = &mut mapping.points[1].purpose else {
            return Err("array read mapping missing".into());
        };
        value.path[1].indices = vec![index];
        let output = service
            .compile_mapping_fixture(info.digest, mapping)
            .await?;
        assert_eq!(
            output.page.points[1].driver_config["configuration"]["valuePath"],
            serde_json::json!(["mag", index, "f"])
        );
        assert_eq!(
            output.page.reports[0].members[3],
            serde_json::json!({"variable":{"domain":"PlantDomain","item":"GGIO1$MX$Vector$mag"},"selection":[index,"f"]})
        );
        assets.push((info.digest, original, index));
    }
    assert_eq!(auth.asset_reader().usage().await?.0, 2);
    service.shutdown().await?;
    drop(service);
    let restarted = EngineeringService::new(
        settings,
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    for (digest, original, index) in assets {
        assert_eq!(restarted.original(digest).await?.bytes.as_ref(), original);
        let mut mapping = mapping_request();
        let MappingPurpose::Read { value, .. } = &mut mapping.points[1].purpose else {
            return Err("array read mapping missing".into());
        };
        value.path[1].indices = vec![index];
        assert_eq!(
            restarted
                .compile_mapping_fixture(digest, mapping)
                .await?
                .page
                .reports[0]
                .members[3],
            serde_json::json!({"variable":{"domain":"PlantDomain","item":"GGIO1$MX$Vector$mag"},"selection":[index,"f"]})
        );
    }
    restarted.shutdown().await?;
    auth.service.stop().await?;
    database.close().await?;
    Ok(())
}

#[test]
fn mapping_byte_limit_is_exact_and_independent_of_later_attempts() -> Result<(), Box<dyn StdError>>
{
    let model = Document::parse(SOURCE.as_bytes(), Limits::default())?.compile()?;
    let selection = mapping_request();
    let compile =
        |bytes| Mapper::new(&model, 8192, bytes).compile(AssetDigest::from([0; 32]), &selection);
    let mut allowance = 0;
    for _ in 0..256 {
        match compile(allowance) {
            Err(EngineeringError::Limit {
                resource: "mapping_result_bytes",
                requested,
                maximum,
            }) => {
                assert!(requested > maximum && requested <= 16 * 1024 * 1024);
                assert_eq!(maximum, allowance);
                allowance = requested;
            }
            Err(e) => return Err(e.into()),
            Ok(mapping) => {
                assert_eq!(mapping.points.len(), 2);
                assert!(
                    matches!(compile(allowance-1),Err(EngineeringError::Limit{resource:"mapping_result_bytes",requested,maximum}) if requested==allowance && maximum+1==allowance)
                );
                assert_eq!(compile(allowance)?.reports[0].points.len(), 2);
                return Ok(());
            }
        }
    }
    Err("mapping capacity did not converge".into())
}

#[test]
fn mapping_rejects_wrong_array_role_final_field_and_output_admission(
) -> Result<(), Box<dyn StdError>> {
    let model = Document::parse(SOURCE.as_bytes(), Limits::default())?.compile()?;
    let mapper = Mapper::new(&model, 8192, 16 * 1024 * 1024);
    let mut wrong = mapping_request();
    let MappingPurpose::Read { value, .. } = &mut wrong.points[1].purpose else {
        return Err("read input expected".into());
    };
    value.path[1].indices = vec![0];
    assert!(matches!(
        mapper.compile(AssetDigest::from([0; 32]), &wrong),
        Err(EngineeringError::InvalidInput(_))
    ));
    let mut final_bad = mapping_request();
    final_bad.reports[0].points[1].value_member = 50;
    assert!(matches!(
        mapper.compile(AssetDigest::from([0; 32]), &final_bad),
        Err(EngineeringError::InvalidInput(_))
    ));
    let mut missing = mapping_request();
    missing.reports[0].points.pop();
    assert!(mapper
        .compile(AssetDigest::from([0; 32]), &missing)
        .is_err());
    let mut purpose = mapping_request();
    purpose.points[0].purpose = MappingPurpose::ParameterWrite {
        target: field_target(&[("Ind", None), ("stVal", None)]),
    };
    assert!(mapper
        .compile(AssetDigest::from([0; 32]), &purpose)
        .is_err());
    assert!(matches!(
        Mapper::new(&model, 8192, 1024).compile(AssetDigest::from([0; 32]), &mapping_request()),
        Err(EngineeringError::Limit{resource:"mapping_result_bytes",maximum:1024,requested}) if requested>1024
    ));
    Ok(())
}

#[tokio::test]
async fn lowered_asset_limits_keep_existing_sources_readable_through_restart(
) -> Result<(), Box<dyn StdError>> {
    let directory = tempfile::tempdir()?;
    let auth = Fixture::new().await?;
    let principal = auth.ready().await?;
    let settings = EngineeringSettings {
        asset_dir: directory.path().join("assets"),
        max_input_bytes: 64 * 1024,
        max_assets: 2,
        ..EngineeringSettings::default()
    };
    let original = EngineeringService::new(
        settings.clone(),
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let source = original
        .import_scl(SOURCE.as_bytes().to_vec(), principal.clone())
        .await?;
    let original_document = b"private original engineering note";
    let note = original
        .import_document(original_document.to_vec(), principal.clone())
        .await?;
    let durable_bytes = source.size_bytes + note.size_bytes;
    original.shutdown().await?;
    drop(original);

    for (max_assets, count_refused, bytes_refused) in [(1, 1, 0), (3, 0, 1)] {
        let limited = EngineeringService::new(
            EngineeringSettings {
                max_input_bytes: 8,
                max_assets,
                max_asset_bytes: 8,
                ..settings.clone()
            },
            auth.asset_reader(),
            auth.capture_store(),
            Handle::current(),
            Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
            auth.original_runtime.clone(),
        )
        .await?;
        let usage = limited.quota_snapshot()?;
        assert!(usage.asset_store_available);
        let retained = usage.stored_assets.ok_or("durable count unavailable")?;
        let bytes = usage
            .stored_asset_bytes
            .ok_or("durable bytes unavailable")?;
        assert_eq!(retained.used.0, 2);
        assert_eq!(retained.limit.0, max_assets as u64);
        assert_eq!(bytes.used.0, durable_bytes);
        assert_eq!(bytes.available.0, 0);
        assert_eq!(bytes.peak.0, durable_bytes);
        let downloaded = limited.original(note.digest).await?;
        assert_eq!(downloaded.bytes.as_ref(), original_document);
        drop(downloaded);
        let downloaded = limited.original(source.digest).await?;
        assert_eq!(downloaded.bytes.as_ref(), SOURCE.as_bytes());
        drop(downloaded);
        let preview = limited.preview(source.digest, 0, 1).await?;
        assert_eq!(preview.page.total_servers, 1);
        drop(preview);
        assert!(matches!(
            limited
                .import_document(b"tiny".to_vec(), principal.clone())
                .await,
            Err(NGError::Engineering(EngineeringError::Capacity(
                "durable engineering source count/bytes"
            )))
        ));
        let checked = limited.quota_snapshot()?;
        assert_eq!(checked.refused_asset_count.0, count_refused);
        assert_eq!(checked.refused_asset_bytes.0, bytes_refused);
        assert_eq!(auth.asset_reader().usage().await?, (2, durable_bytes));
        limited.shutdown().await?;
    }
    auth.service.stop().await?;
    Ok(())
}

#[tokio::test]
async fn complete_mapping_uses_durable_source_and_leases_output_without_creating_topology(
) -> Result<(), Box<dyn StdError>> {
    let directory = tempfile::tempdir()?;
    let auth = Fixture::new().await?;
    let principal = auth.ready().await?;
    let database = auth.db.clone();
    let settings = EngineeringSettings {
        asset_dir: directory.path().join("assets"),
        max_jobs: 1,
        max_mapping_points: 2,
        ..EngineeringSettings::default()
    };
    let service = EngineeringService::new(
        settings,
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let asset = service
        .import_scl(SOURCE.as_bytes().to_vec(), principal.clone())
        .await?;
    let mut excessive = mapping_request();
    let mut additional = excessive.points[1].clone();
    additional.name = "additional status".into();
    additional.key = "additional_status".into();
    excessive.points.push(additional);
    assert!(matches!(
        service
            .compile_mapping_fixture(asset.digest, excessive)
            .await,
        Err(NGError::Engineering(EngineeringError::InvalidInput(_)))
    ));
    assert_eq!(service.quota_snapshot()?.refused_mapping_items.0, 1);
    let output = service
        .compile_mapping_fixture(asset.digest, mapping_request())
        .await?;
    assert_eq!(output.page.digest, asset.digest);
    let full = service.quota_snapshot()?;
    assert_eq!(full.max_mapping_points.0, 2);
    assert_eq!(full.mapping_output_bytes.used, full.max_mapping_bytes);
    assert_eq!(full.mapping_output_bytes.peak, full.max_mapping_bytes);
    assert_eq!(full.publication_snapshot_bytes.used.0, 0);
    assert!(matches!(
        service
            .compile_mapping_fixture(asset.digest, mapping_request())
            .await,
        Err(NGError::Engineering(EngineeringError::Capacity(_)))
    ));
    let owner = request_input_fixture::output(&auth.original_runtime)?;
    let bytes = owner.sync_scope(|| output.encode_json(&output.page))?;
    let body = output.into_body(bytes)?;
    let retained = body.clone();
    drop(body);
    assert_eq!(
        service.quota_snapshot()?.mapping_output_bytes.used.0,
        retained.len() as u64
    );
    assert!(service
        .compile_mapping_fixture(asset.digest, mapping_request())
        .await
        .is_err());
    drop(retained);
    let available = service.quota_snapshot()?;
    assert_eq!(available.mapping_output_bytes.used.0, 0);
    assert_eq!(
        available.mapping_output_bytes.available,
        available.mapping_output_bytes.limit
    );
    assert_eq!(available.refused_mapping_output.0, 2);
    assert_eq!(available.refused_mapping_items.0, 1);
    assert_eq!(available.refused_publication_snapshot.0, 0);
    let recovered = service
        .compile_mapping_fixture(asset.digest, mapping_request())
        .await?;
    drop(recovered);
    assert_eq!(auth.asset_reader().usage().await?, (1, SOURCE.len() as u64));
    service.shutdown().await?;
    auth.service.stop().await?;
    database.close().await?;
    Ok(())
}

#[test]
fn mapping_parameter_and_control_are_dedicated_intents_with_explicit_policy(
) -> Result<(), Box<dyn StdError>> {
    let source=SOURCE.replace("<DO name=\"Vector\" type=\"VectorType\"/>","<DO name=\"Vector\" type=\"VectorType\"/><DO name=\"Setpoint\" type=\"ParameterType\"/><DO name=\"Switch\" type=\"ControlType\"/>").replace("</DataTypeTemplates>","<DOType id=\"ParameterType\" cdc=\"ASG\"><DA name=\"setVal\" fc=\"SP\" bType=\"INT32\"/></DOType><DOType id=\"ControlType\" cdc=\"SPC\"><DA name=\"ctlModel\" fc=\"CF\" bType=\"INT32\"/><DA name=\"Oper\" fc=\"CO\" bType=\"Struct\" type=\"OperateType\"/></DOType><DAType id=\"OperateType\"><BDA name=\"ctlVal\" bType=\"BOOLEAN\"/></DAType></DataTypeTemplates>");
    let model = Document::parse(source.as_bytes(), Limits::default())?.compile()?;
    let policy = ControlPolicy {
        expected_control_model: 4,
        origin_category: 3,
        origin_identifier_hex: "6e67".into(),
        synchronism_check: false,
        interlocking_check: false,
        test: false,
        sbo_class: Some(SelectionClass::OperateOnce),
        selection_timeout_ms: Some(1000),
        termination_timeout_ms: Some(2000),
    };
    let request = MappingRequest {
        server: 0,
        access_point: Some("Main".into()),
        points: vec![
            PointMapping {
                r#type: DataPointType::Telemetry,
                unit: None,
                name: "parameter".into(),
                key: "parameter".into(),
                purpose: MappingPurpose::ParameterWrite {
                    target: field_target(&[("Setpoint", None), ("setVal", None)]),
                },
            },
            PointMapping {
                r#type: DataPointType::Telemetry,
                unit: None,
                name: "control".into(),
                key: "control".into(),
                purpose: MappingPurpose::Control {
                    target: field_target(&[("Switch", None)]),
                    policy: policy.clone(),
                },
            },
        ],
        reports: Vec::new(),
    };
    let mapper = Mapper::new(&model, 8192, 16 * 1024 * 1024);
    let preview = mapper.compile(AssetDigest::from([0; 32]), &request)?;
    assert_eq!(
        preview.points[0].driver_config,
        serde_json::json!({"kind":"parameterWrite","configuration":{"objectReference":"PlantDomain/GGIO1.Setpoint.setVal","functionalConstraint":"SP"}})
    );
    let mut both = request.clone();
    let setpoint = field_target(&[("Setpoint", None), ("setVal", None)]);
    both.points[0].purpose = MappingPurpose::ReadWrite {
        value: setpoint.clone(),
        quality: None,
        source_time: None,
        write: setpoint,
    };
    let combined = mapper.compile(AssetDigest::from([0; 32]), &both)?;
    let point = &combined.points[0];
    assert_eq!(point.access_mode, AccessMode::ReadWrite);
    assert_eq!(
        point.driver_config["configuration"]["read"]["functionalConstraint"],
        "SP"
    );
    assert_eq!(
        point.driver_config["configuration"]["write"]["objectReference"],
        "PlantDomain/GGIO1.Setpoint.setVal"
    );
    if let MappingPurpose::ReadWrite { write, .. } = &mut both.points[0].purpose {
        write.domain = "OtherDomain".into();
    }
    assert!(mapper.compile(AssetDigest::from([0; 32]), &both).is_err());
    if let MappingPurpose::ReadWrite { write, .. } = &mut both.points[0].purpose {
        *write = field_target(&[("Switch", None), ("ctlModel", None)]);
    }
    assert!(mapper.compile(AssetDigest::from([0; 32]), &both).is_err());
    assert_eq!(preview.points[1].driver_config["kind"], "control");
    assert_eq!(
        preview.points[1].driver_config["configuration"]["objectReference"],
        "PlantDomain/GGIO1.Switch"
    );
    assert_eq!(
        preview.points[1].driver_config["configuration"]["expectedControlModel"],
        4
    );
    for (before, after) in [
        (
            "<BDA name=\"ctlVal\" bType=\"BOOLEAN\"/>",
            "<BDA name=\"ctlVal\" bType=\"BOOLEAN\" count=\"2\"/>",
        ),
        (
            "<DA name=\"Oper\" fc=\"CO\" bType=\"Struct\" type=\"OperateType\"/>",
            "<DA name=\"Oper\" fc=\"CO\" bType=\"Struct\" type=\"OperateType\" count=\"2\"/>",
        ),
    ] {
        let array_source = source.replace(before, after);
        assert_ne!(array_source, source);
        let array_model = Document::parse(array_source.as_bytes(), Limits::default())?.compile()?;
        assert!(matches!(
            Mapper::new(&array_model, 8192, 16 * 1024 * 1024)
                .compile(AssetDigest::from([0; 32]), &request),
            Err(EngineeringError::InvalidInput(_))
        ));
    }
    let mut wrong = request;
    let MappingPurpose::Control { policy, .. } = &mut wrong.points[1].purpose else {
        return Err("control intent missing".into());
    };
    policy.expected_control_model = 1;
    assert!(mapper.compile(AssetDigest::from([0; 32]), &wrong).is_err());
    Ok(())
}

#[test]
fn observed_graph_uses_canonical_browse_and_mapping_without_fabricated_declarations(
) -> Result<(), Box<dyn StdError>> {
    let specification = TypeSpecification::Structure {
        packed: true,
        components: vec![
            TypeComponent {
                name: Some("stVal".into()),
                specification: TypeSpecification::Boolean,
            },
            TypeComponent {
                name: Some("q".into()),
                specification: TypeSpecification::BitString(-13),
            },
            TypeComponent {
                name: Some("t".into()),
                specification: TypeSpecification::UtcTime,
            },
        ],
    };
    let roots = [ObservationFcd {
        read: None,
        domain: "PlantDomain",
        logical_node: "GGIO1",
        object: "Ind",
        functional_constraint: FunctionalConstraint::St,
        specification: &specification,
    }];
    let model = Model::from_observations(
        Input {
            variable_directories: &[],
            named_types: &[],
            reports: &[],
            data_sets: &[],
            domains: &["PlantDomain"],
            fcds: &roots,
        },
        ObservationLimits::default(),
    )?;
    let browser = Browser::new(&model, AssetDigest::from([0; 32]), 100, 1024 * 1024);
    let page = browser.page(BrowseRequest {
        location: BrowseLocation::Data {
            server: 0,
            domain: "PlantDomain".into(),
            logical_node: "GGIO1".into(),
            path: vec![NodeComponent {
                name: "Ind".into(),
                indices: Vec::new(),
            }],
        },
        offset: 0,
        limit: 100,
    })?;
    let BrowseDeclaration::Data {
        functional_constraints,
        definition: DataDeclaration::Value { data_type },
        ..
    } = &page.nodes[1].declaration
    else {
        return Err("observed quality descriptor absent".into());
    };
    assert_eq!(functional_constraints, &["ST"]);
    assert!(matches!(data_type.origin, PrimitiveOrigin::Observed));
    assert_eq!(data_type.name, "bitString");
    assert_eq!(data_type.wire_length, Some(-13));
    assert_eq!(data_type.max_length, None);
    let mut request = mapping_request();
    request.access_point = None;
    request.points.truncate(1);
    request.reports.clear();
    let mapper = Mapper::new(&model, 8192, 16 * 1024 * 1024);
    let preview = mapper.compile(AssetDigest::from([0; 32]), &request)?;
    assert_eq!(preview.access_point, None);
    assert_eq!(preview.devices[0].declared_instance, None);
    assert_eq!(preview.devices[0].domain, "PlantDomain");
    assert_eq!(
        preview.points[0].driver_config["configuration"]["objectReference"],
        "PlantDomain/GGIO1.Ind"
    );
    assert_eq!(
        preview.points[0].driver_config["configuration"]["qualityPath"],
        serde_json::json!(["q"])
    );
    assert_eq!(
        preview.points[0].driver_config["configuration"]["timePath"],
        serde_json::json!(["t"])
    );
    request.access_point = Some("Guessed".into());
    assert!(mapper
        .compile(AssetDigest::from([0; 32]), &request)
        .is_err());
    request.access_point = None;
    let MappingPurpose::Read { value, .. } = &mut request.points[0].purpose else {
        return Err("missing read intent".into());
    };
    value.functional_constraint = Some("MX".into());
    assert!(mapper
        .compile(AssetDigest::from([0; 32]), &request)
        .is_err());
    let MappingPurpose::Read { value, .. } = &mut request.points[0].purpose else {
        return Err("missing read intent".into());
    };
    value.functional_constraint = Some("ST".into());
    assert!(mapper.compile(AssetDigest::from([0; 32]), &request).is_ok());
    Ok(())
}

#[test]
fn observed_structure_summary_and_last_member_stay_within_a_small_page_budget(
) -> Result<(), Box<dyn StdError>> {
    let specification = TypeSpecification::Structure {
        packed: false,
        components: (0..600)
            .map(|index| TypeComponent {
                name: Some(format!("member{index:03}").into()),
                specification: TypeSpecification::Boolean,
            })
            .collect(),
    };
    let roots = [ObservationFcd {
        read: None,
        domain: "PlantDomain",
        logical_node: "GGIO1",
        object: "Wide",
        functional_constraint: FunctionalConstraint::St,
        specification: &specification,
    }];
    let model = Model::from_observations(
        Input {
            variable_directories: &[],
            named_types: &[],
            reports: &[],
            data_sets: &[],
            domains: &["PlantDomain"],
            fcds: &roots,
        },
        ObservationLimits::default(),
    )?;
    let browser = Browser::new(&model, AssetDigest::from([0; 32]), 100, 4096);
    let summary = browser.page(BrowseRequest {
        location: BrowseLocation::Data {
            server: 0,
            domain: "PlantDomain".into(),
            logical_node: "GGIO1".into(),
            path: Vec::new(),
        },
        offset: 0,
        limit: 1,
    })?;
    assert_eq!(summary.nodes[0].child_count, Some(600));
    let BrowseDeclaration::Data { projections, .. } = &summary.nodes[0].declaration else {
        return Err("expected an observed declaration".into());
    };
    assert_eq!(
        projections
            .first()
            .ok_or("observed projection")?
            .component_count,
        600
    );
    let member = browser.page(BrowseRequest {
        location: summary.nodes[0]
            .target
            .clone()
            .ok_or("missing member page")?,
        offset: 599,
        limit: 1,
    })?;
    assert_eq!(member.total, 600);
    assert_eq!(member.nodes[0].name, "member599");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_source_reads_retain_bytes_and_graphs_and_verify_cached_originals(
) -> Result<(), Box<dyn StdError>> {
    let directory = tempfile::tempdir()?;
    let auth = Fixture::new().await?;
    let principal = auth.ready().await?;
    let settings = EngineeringSettings {
        asset_dir: directory.path().join("assets"),
        ..EngineeringSettings::default()
    };
    let service = EngineeringService::new(
        settings.clone(),
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let info = service
        .import_scl(SOURCE.as_bytes().to_vec(), principal)
        .await?;
    let context = ReadContext {
        deadline: TimeInstant::now() + Duration::from_secs(5),
        cancel: CancellationToken::new(),
        max_bytes: settings.max_input_bytes,
        max_model_bytes: settings.max_model_bytes,
    };
    let read = Originals::read(service.as_ref(), info.digest, context.clone()).await?;
    assert!(matches!(read.provenance(), Provenance::Scl { .. }));
    let bytes = read.bytes.clone();
    drop(read);
    assert_eq!(bytes.as_ref(), SOURCE.as_bytes());
    let first = service.inspect_model(info.digest, context.clone()).await?;
    assert_eq!(first.digest, info.digest);
    let second = service.inspect_model(info.digest, context.clone()).await?;
    assert!(Arc::ptr_eq(&first.graph, &second.graph));
    assert!(Arc::clone(&first.graph)
        .downcast_arc::<Compiled<Model>>()
        .is_ok());
    let foreign = Arc::clone(&service);
    let foreign_context = context.clone();
    let worker = thread::spawn(move || {
        executor::block_on(foreign.inspect_model(info.digest, foreign_context))
    });
    let foreign_source = worker
        .join()
        .map_err(|_| "foreign source callback panicked")??;
    assert!(Arc::ptr_eq(&first.graph, &foreign_source.graph));
    let mut small = context.clone();
    small.max_bytes = SOURCE.len() - 1;
    assert!(matches!(
        Originals::read(service.as_ref(), info.digest, small).await,
        Err(DriverError::ResourceExhausted { .. })
    ));
    fs::write(
        settings.asset_dir.join(format!("{}.source", info.digest)),
        vec![b'x'; SOURCE.len()],
    )?;
    assert!(matches!(
        service.inspect_model(info.digest, context).await,
        Err(DriverError::ValidationError(_))
    ));
    service.shutdown().await?;
    // Returned owners remain valid independently of shutdown or cache ownership.
    assert_eq!(bytes.as_ref(), SOURCE.as_bytes());
    drop((bytes, first, second, foreign_source));
    auth.service.stop().await?;
    Ok(())
}
