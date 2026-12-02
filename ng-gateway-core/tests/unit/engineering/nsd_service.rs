//! Real host NSD admission, namespace provenance, cache/reader ownership and restart evidence.

use super::{EngineeringService, Job};
use ng_engineering_iec61850::{
    standard::{StandardOriginal, StandardOwnerInput, StandardOwners},
    Documentary,
};
use ng_gateway_domain::{
    authentication::AuthenticationAuthority,
    domain::engineering::AssetSource,
    error::{engineering::EngineeringError, NGError},
    ports::engineering::Engineering,
    settings::EngineeringSettings,
};
use ng_gateway_native::{
    budget::HostBudgetProvider, engineering_model::EngineeringModelInputProvider,
};
use ng_gateway_sdk::{
    engineering::{
        declarations::{
            DocumentReference, DocumentRole, Edition, IedContract, PartDeclaration, StandardPart,
        },
        model_input::ModelBounds,
        Compiled, NsdIdentity, NsdRole, Originals, Provenance, ReadContext,
    },
    error::DriverError,
    ffi::{budget::HostBudget, engineering_model::NativeEngineeringModelInputs},
};

use ng_proto_iec61850::{
    engineering::Model,
    nsd::{self, Document, Kind, Role},
};
use sea_orm::{ConnectionTrait, DatabaseBackend, Statement};
use std::{env, error::Error, fs, num::NonZeroU64, path::PathBuf, sync::Arc, time::Duration};
use tokio::{runtime::Handle, time::Instant};
use tokio_util::sync::CancellationToken;

const ORIGINAL: &[u8] = br#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" id="ExampleNamespace" version="2007" revision="B" release="3">
<Copyright><Notice>Synthetic host regression source</Notice><License uri="https://example.invalid/nsd-license" kind="Private"/></Copyright>
<Enumerations><Enumeration name="ExampleState" titleID="ExampleStateTitle"><Literal name="off" literalVal="0"/><Literal name="on" literalVal="1"/></Enumeration></Enumerations></NS>"#;

const SERVICE: &[u8] = br#"<ServiceNS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" id="Mapping" version="2003" revision="A" release="4"><ServiceTypeRealizations><ServiceTypeRealization titleID="MappedAddressTitle" name="MappedAddress" realize="AbstractAddress"><SubDataAttribute name="Addr" type="Octet6"/></ServiceTypeRealization></ServiceTypeRealizations></ServiceNS>"#;
const APPLICATION: &[u8] = br#"<ApplicableServiceNS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion="2017" nsdRevision="B" nsdRelease="6" version="2" date="2025-04-28T12:00:00Z"><ServiceNsUsage id="Mapping" version="2003"><AppliesTo id="Core" version="2007" revision="B" release="6"/></ServiceNsUsage></ApplicableServiceNS>"#;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_model_inputs_keep_namespace_roles_and_original_bytes() -> Result<(), Box<dyn Error>>
{
    let directory = tempfile::tempdir()?;
    let auth = crate::auth::tests::Fixture::new().await?;
    let principal = auth.ready().await?;
    let settings = EngineeringSettings {
        validator_path: crate::engineering::tests::Validator::from_environment()?.path,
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
    let original = &auth.original_runtime;
    let provider = EngineeringModelInputProvider::new(
        original,
        Handle::current(),
        NonZeroU64::MIN,
        Arc::clone(&service) as Arc<dyn Originals>,
    )?;
    let general = HostBudgetProvider::new(original)?;
    // SAFETY: The actual original host budget remains published for this retain.
    let native_budget = ng_gateway_sdk::admission::ByteBudget::from_host(unsafe {
        HostBudget::from_abi(general.callbacks())
    }?)?;
    // SAFETY: The actual verified source owner remains published until retained.
    let native =
        unsafe { NativeEngineeringModelInputs::from_abi(provider.callbacks(), &native_budget) }
            .map_err(|code| format!("native NSD verifier refused status {code}"))?;
    let context = || ReadContext {
        deadline: (Instant::now() + Duration::from_secs(5)).into_std(),
        cancel: CancellationToken::new(),
        max_bytes: settings.max_input_bytes,
        max_model_bytes: settings.max_model_bytes,
    };
    let available = service.outputs.available_permits();
    let mut aliases = Vec::new();
    for (role, schema, bytes) in [
        (NsdRole::Data, "2016", ORIGINAL),
        (NsdRole::Service, "2017B6", SERVICE),
        (NsdRole::Applicability, "2017B6", APPLICATION),
    ] {
        let info = service
            .import_nsd(role, bytes.to_vec(), principal.clone())
            .await?;
        let source = native.read(info.digest, context()).await?;
        assert_eq!(source.source.digest, info.digest);
        assert_eq!(source.source.bytes.as_ref(), bytes);
        assert!(matches!(
            source.source.provenance(), Provenance::Nsd { schema: actual, identity }
                if actual == schema && identity.role() == role
        ));
        let ModelBounds::Nsd(limits) = source.bounds else {
            return Err("missing original NSD parser limits".into());
        };
        assert_eq!(limits.max_input_bytes, bytes.len() as u64);
        assert_eq!(limits.max_work, settings.max_source_work as u64);
        assert_eq!(limits.max_bytes, settings.max_model_bytes as u64);
        let mut checkpoints = 0;
        let graph = ng_engineering_iec61850::nsd_input::compile(&source, &mut || {
            checkpoints += 1;
            Ok(())
        })?;
        assert!(checkpoints > 0);
        assert_eq!(
            graph.identity().role(),
            ng_engineering_iec61850::nsd_input::role(role)
        );
        assert_eq!(graph.format().identifier(), schema);
        assert_eq!(
            graph.identity().component().is_none(),
            role == NsdRole::Applicability
        );
        assert!(ng_engineering_iec61850::scl_input::compile(&source).is_err());
        assert!(matches!(
            ng_engineering_iec61850::nsd_input::compile(&source, &mut || Err(
                nsd::Error::Cancelled
            )),
            Err(DriverError::ServiceUnavailable)
        ));
        aliases.push((source.source.bytes.clone(), bytes));
        let path = settings.asset_dir.join(format!("{}.source", info.digest));
        fs::write(path, vec![0; bytes.len()])?;
        assert!(matches!(
            native.read(info.digest, context()).await,
            Err(DriverError::ValidationError(_))
        ));
    }
    let retained = ORIGINAL.len() + SERVICE.len() + APPLICATION.len();
    drop(native);
    drop(provider);
    drop(general);
    drop(native_budget);
    service.shutdown().await?;
    assert_eq!(service.outputs.available_permits(), available - retained);
    for (alias, bytes) in &aliases {
        assert_eq!(alias.as_ref(), *bytes);
    }
    drop(aliases);
    assert_eq!(service.outputs.available_permits(), available);
    auth.service.stop().await?;
    println!("OBSERVED_NATIVE_NSD_MODEL_INPUTS\t{retained}\tdata-2016\tservice-2017B6\tapplicability-2017B6\tno-role-substitution\tcancellation-and-corruption-refused\tlast-original-alias-retired");
    Ok(())
}

/// Cached data/service/application graphs require exact bytes and metadata with live read authority.
#[tokio::test]
async fn cached_namespace_reads_reject_original_and_provenance_tampering_and_late_cancellation(
) -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let auth = crate::auth::tests::Fixture::new().await?;
    let principal = auth.ready().await?;
    let settings = EngineeringSettings {
        validator_path: crate::engineering::tests::Validator::from_environment()?.path,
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
    for (role, bytes) in [
        (NsdRole::Data, ORIGINAL),
        (NsdRole::Service, SERVICE),
        (NsdRole::Applicability, APPLICATION),
    ] {
        let info = service
            .import_nsd(role, bytes.to_vec(), principal.clone())
            .await?;
        let cancel = CancellationToken::new();
        let deadline = Instant::now() + Duration::from_secs(5);
        let first = service
            .load_namespace(
                &mut Job::admit(&service.jobs, None)?,
                &info,
                &cancel,
                deadline,
            )
            .await?;
        let before = service.models.available_permits();
        let second = service
            .load_namespace(
                &mut Job::admit(&service.jobs, None)?,
                &info,
                &cancel,
                deadline,
            )
            .await?;
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(service.models.available_permits(), before);

        let path = settings.asset_dir.join(format!("{}.source", info.digest));
        let mut modified = bytes.to_vec();
        *modified.first_mut().ok_or("empty namespace fixture")? = b'[';
        fs::write(&path, modified)?;
        let rejected = service
            .load_namespace(
                &mut Job::admit(&service.jobs, None)?,
                &info,
                &cancel,
                deadline,
            )
            .await;
        fs::write(&path, bytes)?;
        assert!(matches!(
            rejected,
            Err(NGError::Engineering(EngineeringError::Integrity(
                "source SHA-256 differs from catalog"
            )))
        ));

        let mut forged = info.clone();
        if let AssetSource::Nsd { encoding, .. } = &mut forged.source {
            *encoding = ng_gateway_domain::domain::engineering::XmlEncoding::Utf16Le;
        }
        assert!(matches!(
            service
                .load_namespace(
                    &mut Job::admit(&service.jobs, None)?,
                    &forged,
                    &cancel,
                    deadline
                )
                .await,
            Err(NGError::Engineering(EngineeringError::Integrity(_)))
        ));
        let mut forged = info.clone();
        if let AssetSource::Nsd { identity, .. } = &mut forged.source {
            match identity {
                NsdIdentity::Data { namespace, .. } | NsdIdentity::Service { namespace, .. } => {
                    namespace.push_str("-replaced");
                }
                NsdIdentity::Applicability { version, .. } => *version += 1,
            }
        }
        forged.source.validate()?;
        assert!(matches!(
            service
                .load_namespace(
                    &mut Job::admit(&service.jobs, None)?,
                    &forged,
                    &cancel,
                    deadline
                )
                .await,
            Err(NGError::Engineering(EngineeringError::Integrity(
                "cached source provenance differs from catalog"
            )))
        ));
        assert!(matches!(
            service
                .load_namespace(
                    &mut Job::admit(&service.jobs, None)?,
                    &info,
                    &cancel,
                    Instant::now() - Duration::from_millis(1)
                )
                .await,
            Err(NGError::Engineering(EngineeringError::Deadline))
        ));
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(matches!(
            service
                .load_namespace(
                    &mut Job::admit(&service.jobs, None)?,
                    &info,
                    &cancelled,
                    deadline
                )
                .await,
            Err(NGError::Engineering(EngineeringError::Stopping))
        ));

        let assets = service.assets.as_ref().ok_or("asset store")?;
        let mut completed = 0;
        assets.verify(&info, &mut || {
            completed += 1;
            Ok(())
        })?;
        assert!(completed >= 3);
        for interrupted in [2, completed] {
            let mut calls = 0;
            assert!(matches!(
                assets.verify(&info, &mut || {
                    calls += 1;
                    if calls == interrupted {
                        Err(EngineeringError::Deadline)
                    } else {
                        Ok(())
                    }
                }),
                Err(EngineeringError::Deadline)
            ));
            assert_eq!(calls, interrupted);
        }
        assert!(Arc::ptr_eq(
            &first,
            &service
                .load_namespace(
                    &mut Job::admit(&service.jobs, None)?,
                    &info,
                    &cancel,
                    deadline
                )
                .await?
        ));
        assert_eq!(service.models.available_permits(), before);
    }
    service.shutdown().await?;
    assert_eq!(
        service.models.available_permits(),
        settings.model_pool_bytes
    );
    auth.service.stop().await?;
    Ok(())
}

/// Actual host XSD, immutable byte storage and replay use the same normalized role identity.
#[tokio::test]
async fn nsd_schema_facets_preserve_original_bytes_and_cache_restart_identity(
) -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let auth = crate::auth::tests::Fixture::new().await?;
    let principal = auth.ready().await?;
    let settings = EngineeringSettings {
        validator_path: crate::engineering::tests::Validator::from_environment()?.path,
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
    let data=br#"<NS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion=" 2017 " nsdRevision=" B " nsdRelease=" 6 " id="  Facet&#x9;NS  " version=" 02007 " revision=" B " release=" 003 " namespaceType=" private "><Enumerations><Enumeration name=" State " titleID=" State&#x9;Title "><Literal name=" on&#x9;off " literalVal="1" deprecated=" true "/><Literal name=" on&#x9;off " literalVal="2" deprecated=" false "/></Enumeration></Enumerations></NS>"#;
    let app=br#"<ApplicableServiceNS xmlns="http://www.iec.ch/61850/2016/NSD" nsdVersion=" 2017 " nsdRevision=" B " nsdRelease=" 6 " version=" 0002 " date=" 2025-04-28T12:00:00Z "><ServiceNsUsage id="Mapping" version=" 02003 " revision=" A "><AppliesTo id="Core" version=" 02007 " revision=" B " release=" 006 "/></ServiceNsUsage></ApplicableServiceNS>"#;
    let mut admitted = Vec::new();
    for (role, bytes) in [
        (NsdRole::Data, data.as_slice()),
        (NsdRole::Applicability, app.as_slice()),
    ] {
        let info = service
            .import_nsd(role, bytes.to_vec(), principal.clone())
            .await?;
        assert_eq!(service.original(info.digest).await?.bytes.as_ref(), bytes);
        let model = service
            .inspect_model(
                info.digest,
                ReadContext {
                    deadline: (Instant::now() + Duration::from_secs(5)).into_std(),
                    cancel: CancellationToken::new(),
                    max_bytes: settings.max_input_bytes,
                    max_model_bytes: settings.max_model_bytes,
                },
            )
            .await?;
        let doc = model
            .graph
            .as_ref()
            .downcast_ref::<Compiled<Document>>()
            .ok_or("facet model owner")?
            .model();
        match (&info.source, doc.identity()) {
            (
                AssetSource::Nsd {
                    identity:
                        NsdIdentity::Data {
                            namespace,
                            version: 2007,
                            revision: 'B',
                            release: 3,
                            namespace_type: Some(purpose),
                            ..
                        },
                    ..
                },
                nsd::Identity::Data(_),
            ) => {
                assert_eq!(namespace, "  Facet NS  ");
                assert_eq!(purpose, "private");
                let state = doc
                    .definition(Kind::Enumeration, "State", None)
                    .ok_or("canonical State")?;
                assert_eq!(state.children().count(), 2);
                assert!(state
                    .children()
                    .all(|literal| literal.attribute("name") == Some(" on off ")));
            }
            (
                AssetSource::Nsd {
                    identity: NsdIdentity::Applicability { version: 2, date },
                    ..
                },
                nsd::Identity::Applicability(_),
            ) => assert_eq!(date, "2025-04-28T12:00:00Z"),
            _ => return Err("normalized identity disagrees with actual role original".into()),
        }
        admitted.push((info, bytes.to_vec()));
    }
    let invalid = String::from_utf8(data.to_vec())?
        .replace("literalVal=\"1\"", "literalVal=\"&#xA0;1&#xA0;\"");
    assert!(service
        .import_nsd(NsdRole::Data, invalid.into_bytes(), principal.clone())
        .await
        .is_err());
    assert_eq!(auth.asset_reader().usage().await?.0, 2);
    service.shutdown().await?;
    drop(service);
    let service = EngineeringService::new(
        settings,
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    for (info, bytes) in admitted {
        assert_eq!(service.asset_info(info.digest).await?.source, info.source);
        assert_eq!(service.original(info.digest).await?.bytes.as_ref(), bytes);
    }
    service.shutdown().await?;
    auth.service.stop().await?;
    Ok(())
}

/// Explicit roles and independent identity owners survive cache, native read and restart.
#[tokio::test]
async fn service_and_application_originals_replay_exact_role_identity_without_namespace_substitution(
) -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let auth = crate::auth::tests::Fixture::new().await?;
    let principal = auth.ready().await?;
    let settings = EngineeringSettings {
        validator_path: crate::engineering::tests::Validator::from_environment()?.path,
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
    assert!(service
        .import_nsd(NsdRole::Data, SERVICE.to_vec(), principal.clone())
        .await
        .is_err());
    assert!(service
        .import_nsd(NsdRole::Service, APPLICATION.to_vec(), principal.clone())
        .await
        .is_err());
    assert_eq!(auth.asset_reader().usage().await?.0, 0);
    let mut imported = Vec::new();
    for (role, bytes) in [
        (NsdRole::Service, SERVICE),
        (NsdRole::Applicability, APPLICATION),
    ] {
        let info = service
            .import_nsd(role, bytes.to_vec(), principal.clone())
            .await?;
        assert!(
            matches!(&info.source, AssetSource::Nsd { schema, identity, .. } if schema == "2017B6" && identity.role() == role)
        );
        let context = ReadContext {
            deadline: (Instant::now() + Duration::from_secs(5)).into_std(),
            cancel: CancellationToken::new(),
            max_bytes: settings.max_input_bytes,
            max_model_bytes: settings.max_model_bytes,
        };
        let model = service.inspect_model(info.digest, context.clone()).await?;
        assert!(
            matches!(&model.provenance, Provenance::Nsd { schema, identity } if schema == "2017B6" && identity.role() == role)
        );
        let typed = model
            .graph
            .as_ref()
            .downcast_ref::<Compiled<Document>>()
            .ok_or("NSD document graph")?;
        assert_eq!(
            typed.model().identity().role(),
            match role {
                NsdRole::Data => Role::Data,
                NsdRole::Service => Role::Service,
                NsdRole::Applicability => Role::Applicability,
            }
        );
        if role == NsdRole::Applicability {
            assert!(typed.model().identity().component().is_none());
        }
        let mut forged = info.clone();
        if let AssetSource::Nsd { identity, .. } = &mut forged.source {
            *identity = NsdIdentity::Data {
                namespace: "Mapping".into(),
                namespace_type: Some("basic".into()),
                version: 2003,
                revision: 'A',
                release: 4,
                publication_stage: "IS".into(),
            };
        }
        assert!(matches!(
            service
                .load_namespace(
                    &mut Job::admit(&service.jobs, None)?,
                    &forged,
                    &context.cancel,
                    context.deadline.into()
                )
                .await,
            Err(NGError::Engineering(EngineeringError::Integrity(_)))
        ));
        imported.push((role, bytes, info));
    }
    service.shutdown().await?;
    drop(service);
    let restored = EngineeringService::new(
        settings.clone(),
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    for (role, bytes, info) in imported {
        assert_eq!(restored.original(info.digest).await?.bytes.as_ref(), bytes);
        let replay = restored
            .inspect_model(
                info.digest,
                ReadContext {
                    deadline: (Instant::now() + Duration::from_secs(5)).into_std(),
                    cancel: CancellationToken::new(),
                    max_bytes: settings.max_input_bytes,
                    max_model_bytes: settings.max_model_bytes,
                },
            )
            .await?;
        assert!(
            matches!(&replay.provenance, Provenance::Nsd { identity, .. } if identity.role() == role)
        );
    }
    restored.shutdown().await?;
    auth.service.stop().await?;
    Ok(())
}

/// Native graph readers keep the actual shared model charge after eviction/shutdown.
#[tokio::test]
async fn nsd_assets_replay_exact_provenance_and_keep_inseparable_graph_admission(
) -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let auth = crate::auth::tests::Fixture::new().await?;
    let principal = auth.ready().await?;
    let settings = EngineeringSettings {
        validator_path: crate::engineering::tests::Validator::from_environment()?.path,
        asset_dir: directory.path().join("assets"),
        max_model_bytes: 8 * 1024 * 1024,
        model_pool_bytes: 16 * 1024 * 1024,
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
    assert!(service.status().nsd_import_available);
    let info = service
        .import_nsd(NsdRole::Data, ORIGINAL.to_vec(), principal.clone())
        .await?;
    assert!(
        matches!(&info.source, AssetSource::Nsd { schema, identity: NsdIdentity::Data { namespace_type: None, namespace, version:2007, revision:'B', release:3, publication_stage }, .. }
        if schema == "2016" && namespace == "ExampleNamespace" && publication_stage == "IS")
    );
    assert_eq!(
        service.original(info.digest).await?.bytes.as_ref(),
        ORIGINAL
    );
    assert!(matches!(
        service.preview(info.digest, 0, 1).await,
        Err(NGError::Engineering(EngineeringError::InvalidInput(_)))
    ));
    let context = ReadContext {
        deadline: (Instant::now() + Duration::from_secs(5)).into_std(),
        cancel: CancellationToken::new(),
        max_bytes: settings.max_input_bytes,
        max_model_bytes: settings.max_model_bytes,
    };
    let first = service.inspect_model(info.digest, context.clone()).await?;
    let second = service.inspect_model(info.digest, context.clone()).await?;
    assert!(Arc::ptr_eq(&first.graph, &second.graph));
    assert!(
        matches!(&first.provenance, Provenance::Nsd { schema, identity: NsdIdentity::Data { namespace_type: None, namespace, release:3, .. }, .. } if schema == "2016" && namespace == "ExampleNamespace")
    );
    assert!(Arc::clone(&first.graph)
        .downcast_arc::<Compiled<Model>>()
        .is_err());
    let typed = Arc::clone(&first.graph)
        .downcast_arc::<Compiled<Document>>()
        .map_err(|_| "NSD graph category")?;
    assert!(typed
        .model()
        .definition(Kind::Enumeration, "ExampleState", None)
        .is_some());
    let reserved = typed.reserved_bytes;
    assert!(reserved > 0 && reserved < settings.max_model_bytes);
    assert_eq!(
        service.models.available_permits(),
        settings.model_pool_bytes - reserved
    );

    // The durable trigger rejects mutation; a conflicting expected coordinate also
    // cannot be satisfied from an otherwise valid cached typed graph.
    let mut forged = info.clone();
    forged.source = AssetSource::Nsd {
        schema: "2016".into(),
        identity: NsdIdentity::Data {
            namespace_type: None,
            namespace: "ExampleNamespace".into(),
            version: 2007,
            revision: 'B',
            release: 4,
            publication_stage: "IS".into(),
        },
        encoding: ng_gateway_domain::domain::engineering::XmlEncoding::Utf8,
    };
    assert!(auth
        .db
        .execute_raw(Statement::from_sql_and_values(
            DatabaseBackend::Sqlite,
            "UPDATE engineering_asset SET source_json=? WHERE digest=?",
            [
                serde_json::to_string(&forged.source)?.into(),
                info.digest.to_string().into()
            ],
        ))
        .await
        .is_err());
    assert!(service
        .load_namespace(
            &mut Job::admit(&service.jobs, None)?,
            &forged,
            &context.cancel,
            context.deadline.into()
        )
        .await
        .is_err());

    service.shutdown().await?;
    assert_eq!(
        service.models.available_permits(),
        settings.model_pool_bytes - reserved
    );
    drop(first);
    drop(second);
    drop(typed);
    assert_eq!(
        service.models.available_permits(),
        settings.model_pool_bytes
    );
    drop(service);
    // A killed host can leave the complete private validator tree behind.
    // Recreate its actual fixed layout, including NSD, before real startup replay.
    let orphan = settings.asset_dir.join("schemas-boot-crashed-owner");
    fs::create_dir(&orphan)?;
    for dialect in crate::engineering::validator::Dialect::ALL {
        dialect.materialize(&orphan)?;
    }
    let restored = EngineeringService::new(
        settings.clone(),
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    assert!(restored.status().nsd_import_available);
    assert!(!orphan.exists());
    let graph = restored
        .inspect_model(
            info.digest,
            ReadContext {
                deadline: (Instant::now() + Duration::from_secs(5)).into_std(),
                ..context
            },
        )
        .await?;
    assert!(graph
        .graph
        .as_ref()
        .downcast_ref::<Compiled<Document>>()
        .is_some());
    assert_eq!(
        restored.original(info.digest).await?.bytes.as_ref(),
        ORIGINAL
    );
    drop(graph);
    restored.shutdown().await?;
    auth.service.stop().await?;
    Ok(())
}

/// A semantically parsable input still needs XSD; failed/unauthorized imports create no row.
#[tokio::test]
async fn nsd_schema_rejection_and_write_authority_are_checked_before_publication(
) -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let auth = crate::auth::tests::Fixture::new().await?;
    let principal = auth.ready().await?;
    let settings = EngineeringSettings {
        validator_path: crate::engineering::tests::Validator::from_environment()?.path,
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
    let invalid = std::str::from_utf8(ORIGINAL)?.replace(
        "id=\"ExampleNamespace\"",
        "bogus=\"true\" id=\"ExampleNamespace\"",
    );
    Document::parse(
        invalid.as_bytes(),
        Role::Data,
        nsd::Limits::default(),
        &mut || Ok(()),
    )?;
    assert!(matches!(
        service
            .import_nsd(NsdRole::Data, invalid.into_bytes(), principal.clone())
            .await,
        Err(NGError::Engineering(EngineeringError::SchemaRejected(_)))
    ));
    let mut stale = principal;
    stale.credential_generation += 1;
    assert!(service
        .import_nsd(NsdRole::Data, ORIGINAL.to_vec(), stale)
        .await
        .is_err());
    assert_eq!(auth.asset_reader().usage().await?.0, 0);
    assert_eq!(
        service.models.available_permits(),
        settings.model_pool_bytes
    );
    service.shutdown().await?;
    auth.service.stop().await?;
    Ok(())
}

/// B5 schema coordinates and namespace purpose survive durable/native replay independently.
#[tokio::test]
async fn nsd_b5_schema_purpose_and_original_bytes_survive_restart_without_coordinate_inference(
) -> Result<(), Box<dyn Error>> {
    let directory = tempfile::tempdir()?;
    let auth = crate::auth::tests::Fixture::new().await?;
    let principal = auth.ready().await?;
    let settings = EngineeringSettings {
        validator_path: crate::engineering::tests::Validator::from_environment()?.path,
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
    let original = std::str::from_utf8(ORIGINAL)?.replace(
        "id=\"ExampleNamespace\"",
        "nsdVersion=\"2017\" nsdRevision=\"B\" nsdRelease=\"5\" namespaceType=\"private\" id=\"ExampleNamespace\"",
    ).into_bytes();
    let invalid =
        String::from_utf8(original.clone())?.replace("nsdRelease=\"5\"", "nsdRelease=\"4\"");
    assert!(service
        .import_nsd(NsdRole::Data, invalid.into_bytes(), principal.clone())
        .await
        .is_err());
    assert_eq!(auth.asset_reader().usage().await?.0, 0);
    let info = service
        .import_nsd(NsdRole::Data, original.clone(), principal)
        .await?;
    assert!(
        matches!(&info.source, AssetSource::Nsd { schema, identity: NsdIdentity::Data { namespace_type: Some(kind), release: 3, .. }, .. } if schema == "2017B5" && kind == "private")
    );
    let context = ReadContext {
        deadline: (Instant::now() + Duration::from_secs(5)).into_std(),
        cancel: CancellationToken::new(),
        max_bytes: settings.max_input_bytes,
        max_model_bytes: settings.max_model_bytes,
    };
    let model = service.inspect_model(info.digest, context.clone()).await?;
    assert!(
        matches!(&model.provenance, Provenance::Nsd { schema, identity: NsdIdentity::Data { namespace_type: Some(kind), release: 3, .. }, .. } if schema == "2017B5" && kind == "private")
    );
    for (schema, namespace_type) in [("2016", None), ("2017B5", Some("domain"))] {
        let mut forged = info.clone();
        if let AssetSource::Nsd {
            schema: value,
            identity,
            ..
        } = &mut forged.source
        {
            *value = schema.into();
            if let NsdIdentity::Data {
                namespace_type: purpose,
                ..
            } = identity
            {
                *purpose = namespace_type.map(str::to_owned);
            }
        }
        assert!(matches!(
            service
                .load_namespace(
                    &mut Job::admit(&service.jobs, None)?,
                    &forged,
                    &context.cancel,
                    context.deadline.into()
                )
                .await,
            Err(NGError::Engineering(EngineeringError::Integrity(_)))
        ));
    }
    drop(model);
    service.shutdown().await?;
    drop(service);
    let restored = EngineeringService::new(
        settings.clone(),
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    assert_eq!(
        restored.original(info.digest).await?.bytes.as_ref(),
        original
    );
    let replay = restored
        .inspect_model(
            info.digest,
            ReadContext {
                deadline: (Instant::now() + Duration::from_secs(5)).into_std(),
                ..context
            },
        )
        .await?;
    assert!(
        matches!(&replay.provenance, Provenance::Nsd { schema, identity: NsdIdentity::Data { namespace_type: Some(kind), release: 3, .. }, .. } if schema == "2017B5" && kind == "private")
    );
    restored.shutdown().await?;
    auth.service.stop().await?;
    Ok(())
}

/// Official originals remain external; namespace imports and pinned components stay distinct.
#[tokio::test]
#[ignore = "requires independently downloaded unmodified IEC code-component originals"]
async fn official_namespace_assets_validate_with_the_real_host_and_close_declared_imports(
) -> Result<(), Box<dyn Error>> {
    let root = PathBuf::from(env::var("NG_IEC61850_NSD_COMPONENT_DIR")?);
    let directory = tempfile::tempdir()?;
    let auth = crate::auth::tests::Fixture::new().await?;
    let principal = auth.ready().await?;
    let tight_settings = EngineeringSettings {
        validator_path: crate::engineering::tests::Validator::from_environment()?.path,
        asset_dir: directory.path().join("assets"),
        ..EngineeringSettings::default()
    };
    let tight = EngineeringService::new(
        tight_settings.clone(),
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let before = tight.models.available_permits();
    let large = fs::read(root.join("IEC_61850-7-4.NSD.2007B6.Light/IEC_61850-7-4_2007B6.nsd"))?;
    let rejected = tight
        .import_nsd(NsdRole::Data, large, principal.clone())
        .await;
    assert!(
        matches!(rejected, Err(NGError::Engineering(EngineeringError::InvalidInput(ref message)))
        if message.contains("NSD semantic work exceeds limit"))
    );
    assert_eq!(auth.asset_reader().usage().await?.0, 0);
    assert_eq!(tight.models.available_permits(), before);
    let refused = tight.quota_snapshot()?;
    assert_eq!(
        refused.max_source_work.0,
        tight_settings.max_source_work as u64
    );
    assert_eq!(
        refused.max_source_bytes.0,
        tight_settings.max_source_bytes as u64
    );
    assert_eq!(refused.refused_nsd_source_work.0, 1);
    assert_eq!(refused.jobs.used.0, 0);
    // The same policy and host recover after rejection; no partial large model is published.
    let small = fs::read(root.join("IEC_61850-7-2.NSD.2007B6.Light/IEC_61850-7-2_2007B6.nsd"))?;
    tight
        .import_nsd(NsdRole::Data, small, principal.clone())
        .await?;
    assert_eq!(auth.asset_reader().usage().await?.0, 1);
    tight.shutdown().await?;
    drop(tight);
    // Official large namespaces use an explicit validated work profile. The
    // production default and every parser/model/deadline guard remain unchanged.
    let settings = EngineeringSettings {
        max_source_work: 2 * 1024 * 1024,
        ..tight_settings
    };
    settings.validate()?;
    let service = EngineeringService::new(
        settings.clone(),
        auth.asset_reader(),
        auth.capture_store(),
        Handle::current(),
        Arc::clone(&auth.service) as Arc<dyn AuthenticationAuthority>,
        auth.original_runtime.clone(),
    )
    .await?;
    let expanded = service.quota_snapshot()?;
    assert_eq!(expanded.max_source_work.0, settings.max_source_work as u64);
    assert_eq!(expanded.refused_nsd_source_work.0, 0);
    let mut originals = Vec::new();
    for part in ["7-2", "7-3"] {
        let bytes = fs::read(root.join(format!(
            "IEC_61850-{part}.NSD.2007B3.light/IEC_61850-{part}_2007B3.nsd"
        )))?;
        let info = service
            .import_nsd(NsdRole::Data, bytes.clone(), principal.clone())
            .await?;
        assert_eq!(service.original(info.digest).await?.bytes.as_ref(), bytes);
        originals.push(
            service
                .inspect_model(
                    info.digest,
                    ReadContext {
                        deadline: (Instant::now() + Duration::from_secs(5)).into_std(),
                        cancel: CancellationToken::new(),
                        max_bytes: settings.max_input_bytes,
                        max_model_bytes: settings.max_model_bytes,
                    },
                )
                .await?,
        );
    }
    let third = fs::read(root.join("IEC_61850-7-4.NSD.2007B3.light/IEC_61850-7-4_2007B3.nsd"))?;
    assert!(service
        .import_nsd(NsdRole::Data, third, principal.clone())
        .await
        .is_err());
    let first = originals[0]
        .graph
        .as_ref()
        .downcast_ref::<Compiled<Document>>()
        .ok_or("7-2 namespace")?;
    let second = originals[1]
        .graph
        .as_ref()
        .downcast_ref::<Compiled<Document>>()
        .ok_or("7-3 namespace")?;
    assert_eq!(
        first
            .model()
            .identity()
            .component()
            .ok_or("missing component")?
            .release,
        3
    );
    assert_eq!(
        second
            .model()
            .identity()
            .data()
            .ok_or("missing data namespace")?
            .dependencies[0]
            .namespace,
        first
            .model()
            .identity()
            .component()
            .ok_or("missing component")?
            .namespace
    );
    nsd::set::NamespaceSet::resolve(
        [first.model(), second.model()],
        [],
        nsd::set::Limits::default(),
        &mut || Ok(()),
    )?;
    let mut current = Vec::new();
    for part in ["7-2", "7-3", "7-4"] {
        let bytes = fs::read(root.join(format!(
            "IEC_61850-{part}.NSD.2007B4.Light/IEC_61850-{part}_2007B4.nsd"
        )))?;
        let info = service
            .import_nsd(NsdRole::Data, bytes.clone(), principal.clone())
            .await?;
        assert_eq!(service.original(info.digest).await?.bytes.as_ref(), bytes);
        current.push(
            service
                .inspect_model(
                    info.digest,
                    ReadContext {
                        deadline: (Instant::now() + Duration::from_secs(5)).into_std(),
                        cancel: CancellationToken::new(),
                        max_bytes: settings.max_input_bytes,
                        max_model_bytes: settings.max_model_bytes,
                    },
                )
                .await?,
        );
    }
    let mut views = Vec::new();
    for source in &current {
        let owner = source
            .graph
            .as_ref()
            .downcast_ref::<Compiled<Document>>()
            .ok_or("current typed namespace")?;
        assert_eq!(
            owner
                .model()
                .identity()
                .component()
                .ok_or("missing component")?
                .release,
            4
        );
        assert!(owner.reserved_bytes < settings.max_model_bytes);
        views.push(owner.model());
    }
    nsd::set::NamespaceSet::resolve(views, [], nsd::set::Limits::default(), &mut || Ok(()))?;
    for part in ["7-2", "7-3", "7-4"] {
        let b5 = fs::read(root.join(format!(
            "IEC_61850-{part}.NSD.2007B5.Light/IEC_61850-{part}_2007B5.nsd"
        )))?;
        let info = service
            .import_nsd(NsdRole::Data, b5.clone(), principal.clone())
            .await?;
        assert_eq!(service.original(info.digest).await?.bytes.as_ref(), b5);
        assert!(
            matches!(&info.source, AssetSource::Nsd { schema, identity: NsdIdentity::Data { namespace_type: Some(kind), release: 5, .. }, .. } if schema == "2017B5" && kind == "basic")
        );
    }
    let mut service_graph_owners = Vec::new();
    for part in ["7-2", "7-3", "7-4"] {
        let bytes = fs::read(root.join(format!(
            "IEC_61850-{part}.NSD.2007B6.Light/IEC_61850-{part}_2007B6.nsd"
        )))?;
        let info = service
            .import_nsd(NsdRole::Data, bytes.clone(), principal.clone())
            .await?;
        assert_eq!(service.original(info.digest).await?.bytes.as_ref(), bytes);
        assert!(
            matches!(&info.source, AssetSource::Nsd { schema, identity: NsdIdentity::Data { release: 6, .. }, .. } if schema == "2017B6")
        );
        service_graph_owners.push(
            service
                .inspect_model(
                    info.digest,
                    ReadContext {
                        deadline: (Instant::now() + Duration::from_secs(5)).into_std(),
                        cancel: CancellationToken::new(),
                        max_bytes: settings.max_input_bytes,
                        max_model_bytes: settings.max_model_bytes,
                    },
                )
                .await?,
        );
    }
    for (role, name) in [
        (NsdRole::Service, "IEC_61850-8-1_2003A4.snsd"),
        (NsdRole::Applicability, "ApplicableServiceNS.AppNS"),
    ] {
        let bytes = fs::read(root.join("IEC_61850-8-1.NSD.2003A4.Light").join(name))?;
        let info = service
            .import_nsd(role, bytes.clone(), principal.clone())
            .await?;
        assert_eq!(service.original(info.digest).await?.bytes.as_ref(), bytes);
        assert!(
            matches!(&info.source, AssetSource::Nsd { schema, identity, .. } if schema == "2017B6" && identity.role() == role)
        );
        service_graph_owners.push(
            service
                .inspect_model(
                    info.digest,
                    ReadContext {
                        deadline: (Instant::now() + Duration::from_secs(5)).into_std(),
                        cancel: CancellationToken::new(),
                        max_bytes: settings.max_input_bytes,
                        max_model_bytes: settings.max_model_bytes,
                    },
                )
                .await?,
        );
    }
    let documents = service_graph_owners
        .iter()
        .map(|original| {
            original
                .graph
                .as_ref()
                .downcast_ref::<Compiled<Document>>()
                .map(Compiled::model)
                .ok_or("joint graph owner")
        })
        .collect::<Result<Vec<_>, _>>()?;
    // The real host verifies original bytes and immutable graph admission before citation selection.
    let selected = service_graph_owners[..3]
        .iter()
        .zip(&documents[..3])
        .map(|(owner, document)| StandardOriginal {
            digest: owner.digest,
            document,
        })
        .collect::<Vec<_>>();
    let support = service
        .import_document(
            b"Laboratory captured six-part applicability; profile closure is independently assessed.".to_vec(),
            principal.clone(),
        )
        .await?;
    let mut contract = IedContract {
        manufacturer: None,
        model: None,
        firmware: None,
        domains: vec!["PlantDomain".into()],
        substitution: vec![],
        documents: service_graph_owners
            .iter()
            .map(|owner| DocumentReference {
                digest: owner.digest,
                roles: vec![DocumentRole::StandardReference],
                label: "Exact independently imported original".into(),
                locator: None,
            })
            .collect(),
        parts: [
            StandardPart::Scl6,
            StandardPart::Semantics71,
            StandardPart::Acsi72,
            StandardPart::DataClasses73,
            StandardPart::LogicalNodes74,
            StandardPart::Mapping81,
        ]
        .into_iter()
        .map(|part| {
            let source = match part {
                StandardPart::Acsi72 => selected[0].digest,
                StandardPart::DataClasses73 => selected[1].digest,
                StandardPart::LogicalNodes74 => selected[2].digest,
                StandardPart::Mapping81 => service_graph_owners[3].digest,
                _ => support.digest,
            };
            PartDeclaration {
                part,
                edition: Edition {
                    major: 2,
                    amendment: 1,
                },
                publication: "Explicit laboratory part applicability".into(),
                sources: vec![source],
            }
        })
        .collect(),
    };
    contract.documents.push(DocumentReference {
        digest: support.digest,
        roles: vec![DocumentRole::VendorDocumentation],
        label: "Laboratory source declaration".into(),
        locator: None,
    });
    let select = |contract: &IedContract| {
        let documentary = Documentary::compile(
            contract,
            "PlantDomain",
            settings.max_source_bytes,
            settings.max_source_work,
            &mut || Ok(()),
        )?;
        StandardOwners::try_from(StandardOwnerInput {
            documentary: &documentary,
            originals: &selected,
            maximum_bytes: settings.max_source_bytes - documentary.reserved_bytes(),
            maximum_work: settings.max_source_work - documentary.work_used(),
            checkpoint: &mut || Ok(()),
        })
    };
    let owners = select(&contract)?;
    assert!(owners.work_used() > 0);
    let mut wrong = contract.clone();
    wrong
        .parts
        .iter_mut()
        .find(|part| part.part == StandardPart::DataClasses73)
        .ok_or("missing part7-3")?
        .sources = vec![selected[0].digest];
    assert!(matches!(
        select(&wrong),
        Err(ng_gateway_sdk::error::DriverError::ConfigurationError(_))
    ));
    let data = documents[1]
        .identity()
        .component()
        .ok_or("pinned data component")?;
    let qualified = nsd::set::NamespaceSet::resolve(
        documents[..3].iter().copied(),
        [nsd::set::ServiceBinding {
            service: documents[3],
            applicability: documents[4],
            data,
            primitives: &[
                nsd::set::MappingPrimitive::Octet6,
                nsd::set::MappingPrimitive::Octet16,
            ],
        }],
        nsd::set::Limits::default(),
        &mut || Ok(()),
    )?;
    let mapping = documents[3]
        .identity()
        .component()
        .ok_or("pinned mapping component")?;
    assert!(qualified
        .service_definition(
            mapping,
            nsd::Kind::ServiceTypeRealization,
            "PhyComAddrL2",
            None
        )
        .is_some());
    assert!(qualified
        .service_definition(
            mapping,
            nsd::Kind::ServiceTypeRealization,
            "PhyComAddrUDP",
            None
        )
        .is_some());
    let evidence = qualified.member(
        nsd::set::MemberQuery {
            namespace: &documents[2]
                .identity()
                .component()
                .ok_or("pinned LN namespace")?
                .namespace,
            kind: nsd::Kind::LnClass,
            definition: "GGIO",
            member: nsd::set::MemberKey::DataObject("Beh"),
        },
        nsd::set::Limits::default(),
        &mut || Ok(()),
    )?;
    let nsd::set::MemberResolution::Unique(member) = evidence.resolution() else {
        return Err("actual inherited Beh is not uniquely declared".into());
    };
    assert!(member.depth > 0);
    assert_eq!(member.declaration.attribute("type"), Some("ENS"));
    assert_eq!(
        member.declaration.component(),
        documents[2].identity().component()
    );
    assert_eq!(member.declaring_class.kind(), nsd::Kind::AbstractLnClass);
    let ggio = documents[2]
        .definition(nsd::Kind::LnClass, "GGIO", None)
        .ok_or("actual GGIO original")?;
    let mir = documents[2]
        .definition(nsd::Kind::AbstractLnClass, "DomainLN", None)
        .ok_or("actual DomainLN original")?
        .children()
        .find(|member| member.attribute("name") == Some("Mir"))
        .ok_or("actual Mir original")?;
    let ordinary = qualified.presence(
        mir,
        nsd::presence::Usage::Normal,
        nsd::presence::RuleSet::Tr9010Edition1,
        nsd::set::Limits::default(),
        &mut || Ok(()),
    )?;
    let statistical = qualified.presence(
        mir,
        nsd::presence::Usage::DerivedStatistics,
        nsd::presence::RuleSet::Tr9010Edition1,
        nsd::set::Limits::default(),
        &mut || Ok(()),
    )?;
    assert_eq!(ordinary.arguments, Some("1"));
    assert_eq!(statistical.arguments, Some("1"));
    assert!(ordinary.argument_documentation.is_some());
    assert_ne!(
        ordinary.argument_documentation,
        statistical.argument_documentation
    );
    assert!(matches!(
        ordinary.evaluate(nsd::presence::Evidence::Text {
            condition: 1,
            documentation: statistical.argument_documentation,
            fact: nsd::presence::Fact::True
        }),
        Err(nsd::Error::Reference { .. })
    ));
    assert_eq!(
        ordinary.evaluate(nsd::presence::Evidence::Text {
            condition: 1,
            documentation: ordinary.argument_documentation,
            fact: nsd::presence::Fact::True
        })?,
        nsd::presence::Outcome::Single(nsd::presence::Requirement::Mandatory)
    );
    for usage in [
        nsd::presence::Usage::Normal,
        nsd::presence::Usage::DerivedStatistics,
    ] {
        let scope = qualified.presence_scope(
            ggio,
            usage,
            nsd::presence::RuleSet::Tr9010Edition1,
            nsd::set::Limits::default(),
            &mut || Ok(()),
        )?;
        assert!(scope.conditions().iter().any(|condition| {
            condition.member.attribute("name") == Some("Beh")
                && condition.definition.component() == documents[0].identity().component()
        }));
        let observations: Vec<_> = scope
            .conditions()
            .iter()
            .map(|condition| nsd::presence::Observation {
                member: condition.member,
                instances: nsd::presence::Instances::Unknown,
                evidence: nsd::presence::Evidence::Unknown,
            })
            .collect();
        assert!(matches!(
            scope.validate(&observations, nsd::set::Limits::default(), &mut || Ok(()))?,
            nsd::presence::Assessment::Indeterminate
        ));
        assert!(matches!(
            scope.validate(
                &observations[..observations.len() - 1],
                nsd::set::Limits::default(),
                &mut || Ok(())
            ),
            Err(nsd::Error::Reference { .. })
        ));
    }
    assert!(matches!(support.source, AssetSource::Document { .. }));
    assert_eq!(auth.asset_reader().usage().await?.0, 14);
    drop(qualified);
    drop(service_graph_owners);
    drop(current);
    drop(originals);
    service.shutdown().await?;
    auth.service.stop().await?;
    Ok(())
}
