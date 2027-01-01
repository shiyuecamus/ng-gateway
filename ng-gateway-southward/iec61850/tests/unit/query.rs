use super::*;
use crate::{
    association,
    commissioning::Association,
    observation::Signal,
    query::{self, Query},
};
use ::anyhow::{Error as AnyhowError, Result as AnyhowResult};
use data::{AccessError, AccessResult, FloatingPoint};
use mms::{
    ObjectName, Pdu, Request, Response, TypeSpecification as MmsTypeSpecification, VariableAccess,
};
use ng_gateway_models::commissioning::Protocol;
use ng_gateway_sdk::{
    cancellation::Authority,
    southward::commissioning::{
        observation::Tap, Command as Step, Context as QueryContext, IsolatedTarget,
        Limits as TaskLimits, MmsService, ObservationScope, Session as IsolatedSession,
    },
};
use nix::net::if_;
use serde_json::{json, Value};
use std::{env, path::Path, process::Stdio};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    task as tokio_task, time,
};

fn parse(service: MmsService, value: Value, limits: &Limits) -> DriverResult<Query> {
    let encoded = serde_json::to_vec(&value).map_err(association::error)?;
    Query::parse(service, &encoded, limits)
}

fn admitted(limit: usize, duration: Duration) -> QueryContext {
    let budget = ByteBudget::try_new(24 * 1024 * 1024).expect("fixture budget");
    QueryContext {
        cancel: Authority::new(budget.clone()).expect("fixture signal"),
        generation: 9,
        revocations: None,
        deadline: Instant::now() + duration,
        installation: InstallationRoot::new(Path::new("/"), &budget).expect("fixture installation"),
        budget,
        response_bytes: limit,
    }
}

fn isolated(port: u16, context: &QueryContext) -> AnyhowResult<Arc<dyn IsolatedSession>> {
    let (configured, _) = engineering_report_handle(port, false)?;
    let interface = if cfg!(target_os = "macos") {
        "lo0"
    } else {
        "lo"
    };
    let setup = IsolatedTarget {
        endpoint: SocketAddr::from(([127, 0, 0, 1], port)),
        source_ip: [127, 0, 0, 1].into(),
        interface: interface.into(),
        interface_index: if_::if_nametoindex(interface)?,
        protocol: Protocol::Iec61850,
        draft_id: Uuid::new_v4(),
        draft_revision: 7,
        config: serde_json::to_value(ChannelConfig::Mms(Box::new(
            configured.channel.config.clone(),
        )))?,
        limits: TaskLimits {
            page: 2,
            items: 1024,
            bytes: 24 * 1024 * 1024,
            work: 256,
        },
    };
    Ok(Association::prepare(setup, context)?)
}
async fn observe(
    session: &Arc<dyn IsolatedSession>,
    service: MmsService,
    value: Value,
    context: QueryContext,
) -> DriverResult<Bytes> {
    let request = serde_json::to_string(&value).map_err(association::error)?;
    let result = session
        .execute(Step::Mms { service, request }, context)
        .await?;
    let body = result.mms.ok_or(DriverError::ServiceUnavailable)?;
    Ok(Bytes::copy_from_slice(body.get().as_bytes()))
}
#[test]
fn named_type_observation_preserves_scope_and_uses_its_readonly_service_contract(
) -> AnyhowResult<()> {
    for body in [
        json!({"kind":"vmd","item":"Native"}),
        json!({"kind":"domain","domain":"PlantDomain","item":"Native"}),
        json!({"kind":"association","item":"Native"}),
    ] {
        let query = parse(MmsService::NamedType, body.clone(), &Limits::default())?;
        let request = query.request();
        let Request::GetNamedTypeAttributes(name) = request else {
            return Err(anyhow!("named type became a variable query"));
        };
        match (name, body["kind"].as_str()) {
            (ObjectName::Vmd(_), Some("vmd"))
            | (ObjectName::Association(_), Some("association"))
            | (ObjectName::Domain { .. }, Some("domain")) => {}
            _ => return Err(anyhow!("named type scope changed")),
        }
        let pdu = Pdu::Response {
            invoke_id: 1,
            service: Response::GetNamedTypeAttributes {
                deletable: false,
                specification: MmsTypeSpecification::Unsigned(32),
            },
        };
        let reply = query.respond(&admitted(4096, Duration::from_secs(1)), GENERATION, &pdu)?;
        let observed: Value = serde_json::from_slice(reply.as_ref())?;
        assert_eq!(observed["result"]["kind"], "namedType");
        assert_eq!(observed["result"]["specification"]["width"], 32);
        assert!(query
            .respond(&admitted(1, Duration::from_secs(1)), GENERATION, &pdu)
            .is_err());
    }
    for invalid in [
        json!({"kind":"vmd","item":""}),
        json!({"kind":"domain","domain":"","item":"Native"}),
        json!({"kind":"association","item":"Native","domain":"PlantDomain"}),
        json!({"kind":"vmd","item":"Native\n"}),
    ] {
        assert!(parse(MmsService::NamedType, invalid, &Limits::default()).is_err());
    }
    Ok(())
}
#[test]
fn observational_contract_rejects_control_and_unregistered_requests_before_wire_allocation(
) -> AnyhowResult<()> {
    for item in [
        "CSWI1$CO$Pos$SBO",
        "CSWI1$CO$Pos$Oper",
        "LLN0$RP$urEvents01$GI",
        "LLN0$BR$buffered$RptEna",
        "GGIO1$ST",
        "GGIO1$ST$Ind$",
        "GGIO1$ST$Ind",
        "GGIO1$CF$SBO",
        "GGIO1$EX$SBOw",
        "GGIO1$SP$GrRef",
        "GGIO1$EX$Ind$SBO",
    ] {
        assert!(matches!(
            parse(
                MmsService::Metadata,
                json!({"variables":[{"domain":"PlantDomain","item":item}]}),
                &Limits::default()
            ),
            Err(DriverError::ConfigurationError(_))
        ));
    }
    assert!(serde_json::from_str::<MmsService>(r#""unregistered""#).is_err());
    assert_eq!(
        query::DEFINITIONS.iter().map(|d| d.id).collect::<Vec<_>>(),
        [query::TLS_IDENTITY]
    );
    assert!(parse(
        MmsService::VariableType,
        json!({"domain":"PlantDomain","item":"GGIO1$ST$Ind","write":true}),
        &Limits::default()
    )
    .is_err());
    assert!(parse(
        MmsService::Directory,
        json!({"class":"domains","domain":"other"}),
        &Limits::default()
    )
    .is_err());
    let read = parse(
        MmsService::Metadata,
        json!({"variables":[{"domain":"PlantDomain","item":"LLN0$SP$GrRef"}]}),
        &Limits::default(),
    )?;
    assert!(matches!(read.request(), Request::Read { .. }));
    for definition in query::DEFINITIONS {
        definition.validate()?;
    }
    Ok(())
}

#[test]
fn report_control_observation_reads_one_complete_block_and_rejects_other_access() -> AnyhowResult<()>
{
    const REPORT: MmsService = MmsService::Report;
    for item in ["LLN0$RP$urEvents01", "LLN0$BR$buffered"] {
        let query = parse(
            REPORT,
            json!({"domain":"PlantDomain","item":item}),
            &Limits::default(),
        )?;
        let Request::Read {
            specification_with_result: false,
            access: VariableAccess::Explicit(variables),
        } = query.request()
        else {
            anyhow::bail!("RCB observation must be a single explicit MMS Read");
        };
        assert_eq!(variables.len(), 1);
        assert_eq!(
            variables[0].name,
            ObjectName::Domain {
                domain: Cow::Borrowed("PlantDomain"),
                item: Cow::Borrowed(item),
            }
        );
        assert!(variables[0].alternate_access.is_none());
        assert!(parse(
            MmsService::Metadata,
            json!({"variables":[{"domain":"PlantDomain","item":item}]}),
            &Limits::default(),
        )
        .is_err());
    }
    for item in [
        "CSWI1$CO$Pos",
        "CSWI1$CO$Pos$SBO",
        "CSWI1$CO$Pos$Oper",
        "GGIO1$ST$Ind",
        "LLN0$RP",
        "LLN0$RP$urEvents01$GI",
        "LLN0$BR$buffered$RptEna",
        "LLN0$BR$buffered$PurgeBuf",
        "LLN0$RP$urEvents01$",
    ] {
        assert!(matches!(
            parse(
                REPORT,
                json!({"domain":"PlantDomain","item":item}),
                &Limits::default(),
            ),
            Err(DriverError::ConfigurationError(_))
        ));
    }
    for request in [
        json!({"domain":"PlantDomain","item":"LLN0$RP$urEvents01","write":true}),
        json!({"variables":[{"domain":"PlantDomain","item":"LLN0$RP$urEvents01"}]}),
    ] {
        assert!(parse(REPORT, request, &Limits::default()).is_err());
    }
    Ok(())
}

#[test]
fn report_control_observation_retains_raw_values_and_rejects_result_count_mismatch(
) -> AnyhowResult<()> {
    let query = parse(
        MmsService::Report,
        json!({"domain":"PlantDomain","item":"LLN0$RP$urEvents01"}),
        &Limits::default(),
    )?;
    let pdu = Pdu::Response {
        invoke_id: 1,
        service: Response::Read {
            access: None,
            results: vec![AccessResult::Success(Data::Structure(vec![
                Data::VisibleString(Cow::Borrowed("ArrayEvents")),
                Data::Unsigned(u128::MAX),
            ]))],
        },
    };
    let reply = query.respond(&admitted(4096, Duration::from_secs(1)), GENERATION, &pdu)?;
    let envelope: Value = serde_json::from_slice(reply.as_ref())?;
    assert_eq!(envelope["session_epoch"], "9");
    assert_eq!(
        envelope["result"]["results"][0]["value"]["values"][1]["value"],
        u128::MAX.to_string()
    );
    let invalid = Pdu::Response {
        invoke_id: 1,
        service: Response::Read {
            access: None,
            results: vec![],
        },
    };
    assert!(matches!(
        query.respond(
            &admitted(4096, Duration::from_secs(1)),
            GENERATION,
            &invalid
        ),
        Err(DriverError::SessionError(_))
    ));
    assert!(matches!(
        query.respond(&admitted(1, Duration::from_secs(1)), GENERATION, &pdu),
        Err(DriverError::ResourceExhausted { .. })
    ));
    Ok(())
}
#[test]
fn type_contract_retains_named_components_signed_lengths_and_absent_scl_metadata(
) -> AnyhowResult<()> {
    let query = parse(
        MmsService::VariableType,
        json!({"domain":"PlantDomain","item":"GGIO1$MX$Vector"}),
        &Limits::default(),
    )?;
    let pdu = Pdu::Response {
        invoke_id: 1,
        service: Response::GetVariableAccessAttributes {
            deletable: false,
            specification: TypeSpecification::Structure {
                packed: true,
                components: vec![TypeComponent {
                    name: None,
                    specification: TypeSpecification::Array {
                        packed: false,
                        elements: 3,
                        element: Box::new(TypeSpecification::BitString(-13)),
                    },
                }],
            },
        },
    };
    let reply = query.respond(&admitted(4096, Duration::from_secs(1)), GENERATION, &pdu)?;
    let envelope: Value = serde_json::from_slice(reply.as_ref())?;
    assert_eq!(envelope["session_epoch"], "9");
    let value = &envelope["result"];
    assert_eq!(value["specification"]["components"][0]["name"], Value::Null);
    assert_eq!(
        value["specification"]["components"][0]["specification"]["elements"],
        3
    );
    assert_eq!(
        value["specification"]["components"][0]["specification"]["element"]["length"],
        -13
    );
    for name in ["cdc", "logical_node_class", "ld_inst", "ied_name"] {
        assert!(value.get(name).is_none());
    }
    Ok(())
}
#[test]
fn passive_read_keeps_wide_integer_nan_bits_access_failure_and_source_time_octets(
) -> AnyhowResult<()> {
    let variables = (0..4)
        .map(|_| json!({"domain":"PlantDomain","item":"GGIO1$CF$Ind"}))
        .collect::<Vec<_>>();
    let query = parse(
        MmsService::Metadata,
        json!({"variables":variables}),
        &Limits::default(),
    )?;
    let pdu = Pdu::Response {
        invoke_id: 1,
        service: Response::Read {
            access: None,
            results: vec![
                AccessResult::Success(Data::Unsigned(u128::MAX)),
                AccessResult::Success(Data::Float(FloatingPoint::Binary32(0x7fc12345))),
                AccessResult::Failure(AccessError::Other(127)),
                AccessResult::Success(Data::UtcTime([1, 2, 3, 4, 5, 6, 7, 0xef])),
            ],
        },
    };
    let reply = query.respond(&admitted(4096, Duration::from_secs(1)), GENERATION, &pdu)?;
    let envelope: Value = serde_json::from_slice(reply.as_ref())?;
    assert_eq!(envelope["session_epoch"], "9");
    let value = &envelope["result"];
    assert_eq!(value["results"][0]["value"]["value"], u128::MAX.to_string());
    assert_eq!(value["results"][1]["value"]["hex"], "7fc12345");
    assert_eq!(value["results"][2], json!({"kind":"failure","code":"127"}));
    assert_eq!(value["results"][3]["value"]["hex"], "01020304050607ef");
    Ok(())
}
#[test]
fn directory_requires_progress_and_output_never_exceeds_actual_admission() -> AnyhowResult<()> {
    let query = parse(
        MmsService::Directory,
        json!({"class":"domains","continue_after":"PlantDomain"}),
        &Limits::default(),
    )?;
    for names in [vec![], vec![Cow::Borrowed("PlantDomain")]] {
        let pdu = Pdu::Response {
            invoke_id: 1,
            service: Response::GetNameList {
                names,
                more_follows: true,
            },
        };
        assert!(matches!(
            query.respond(&admitted(4096, Duration::from_secs(1)), GENERATION, &pdu),
            Err(DriverError::SessionError(_))
        ));
    }
    let pdu = Pdu::Response {
        invoke_id: 1,
        service: Response::GetNameList {
            names: vec![Cow::Borrowed("OtherDomain")],
            more_follows: false,
        },
    };
    assert!(matches!(
        query.respond(&admitted(1, Duration::from_secs(1)), GENERATION, &pdu),
        Err(DriverError::ResourceExhausted { .. })
    ));
    Ok(())
}

#[tokio::test]
async fn expired_query_cannot_open_or_transmit_and_close_releases_admission() -> AnyhowResult<()> {
    let current = admitted(4096, Duration::from_secs(2));
    let before = current.budget.used_bytes();
    let session = isolated(15000, &current)?;
    assert!(current.budget.used_bytes() > before);
    let mut expired = current.clone();
    expired.deadline = Instant::now();
    assert!(matches!(
        session.execute(Step::Open, expired).await,
        Err(DriverError::Timeout(_))
    ));
    assert!(matches!(
        session.execute(Step::Services, current.clone()).await,
        Err(DriverError::ServiceUnavailable)
    ));
    session.execute(Step::Close, current.clone()).await?;
    drop(session);
    assert_eq!(current.budget.used_bytes(), before);
    Ok(())
}

async fn independent_associations(report_mode: bool) -> AnyhowResult<()> {
    let binary = env::var("NG_IEC61850_ENGINEERING_PEER_BIN")?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    drop(listener);
    let mut child = Command::new(binary)
        .args(["ed21", &port.to_string(), "no-data-reference"])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;
    let mut lines = BufReader::new(child.stdout.take().context("peer stdout")?).lines();
    let ready_line = timeout(Duration::from_secs(5), lines.next_line())
        .await??
        .context("peer READY")?;
    assert!(ready_line.starts_with("READY"), "{ready_line}");

    let context = admitted(2 * 1024 * 1024, Duration::from_secs(8));
    let session = isolated(port, &context)?;
    let initial = session.execute(Step::Open, context.clone()).await?;
    assert_eq!(initial.stage, "mms_associated");
    let mut page = session.execute(Step::Services, context.clone()).await?;
    let mut names = Vec::new();
    loop {
        assert!(page.entries.len() <= 2);
        names.extend(page.entries.into_iter().map(|entry| entry.label));
        if !page.more {
            break;
        }
        page = session.execute(Step::Next, context.clone()).await?;
    }
    assert!(names.iter().any(|name| name == "PlantDomain"));
    let directory = observe(
        &session,
        MmsService::Directory,
        json!({"class":"domains"}),
        context.clone(),
    )
    .await?;
    let directory: Value = serde_json::from_slice(directory.as_ref())?;
    let directory = &directory["result"];
    assert_eq!(directory["names"], json!(["PlantDomain"]));
    assert_eq!(directory["more_follows"], false);
    let specification = observe(
        &session,
        MmsService::VariableType,
        json!({"domain":"PlantDomain","item":"GGIO1$MX$Vector"}),
        context.clone(),
    )
    .await?;
    let specification: Value = serde_json::from_slice(specification.as_ref())?;
    let specification = &specification["result"];
    assert_eq!(
        specification["specification"]["components"][0]["specification"]["elements"],
        3
    );
    let members = observe(
        &session,
        MmsService::Members,
        json!({"domain":"PlantDomain","item":"LLN0$Events"}),
        context.clone(),
    )
    .await?;
    let members: Value = serde_json::from_slice(members.as_ref())?;
    let members = &members["result"];
    let slots = members["members"].as_array().context("members")?;
    assert_eq!(slots.len(), 6);
    assert_eq!(slots[1], slots[2]);
    assert_eq!(
        slots[3]["alternate_access"]["entries"][0]["selection"],
        json!({"kind":"index","index":0})
    );
    assert_eq!(
        slots[4]["alternate_access"]["entries"][0]["selection"],
        json!({"kind":"index","index":1})
    );
    let response = observe(
        &session,
        MmsService::Metadata,
        json!({"variables":[{"domain":"PlantDomain","item":"GGIO1$EX$NamPlt"}]}),
        context.clone(),
    )
    .await?;
    let response: Value = serde_json::from_slice(response.as_ref())?;
    let response = &response["result"];
    assert_eq!(response["results"][0]["value"]["kind"], "structure");
    let block_type = observe(
        &session,
        MmsService::VariableType,
        json!({"domain":"PlantDomain","item":"LLN0$RP$urEvents01"}),
        context.clone(),
    )
    .await?;
    let block_type: Value = serde_json::from_slice(block_type.as_ref())?;
    let block = observe(
        &session,
        MmsService::Report,
        json!({"domain":"PlantDomain","item":"LLN0$RP$urEvents01"}),
        context.clone(),
    )
    .await?;
    let block: Value = serde_json::from_slice(block.as_ref())?;
    assert_eq!(block["config_epoch"], block_type["config_epoch"]);
    assert_eq!(block["session_epoch"], block_type["session_epoch"]);
    let components = block_type["result"]["specification"]["components"]
        .as_array()
        .context("RCB type components")?;
    let values = block["result"]["results"][0]["value"]["values"]
        .as_array()
        .context("RCB actual values")?;
    assert_eq!(components.len(), values.len());
    for (field, expected) in [("RptID", json!("ArrayEvents")), ("ConfRev", json!("7"))] {
        let index = components
            .iter()
            .position(|component| component["name"] == field)
            .with_context(|| format!("missing RCB field {field}"))?;
        assert_eq!(values[index]["value"], expected);
    }

    session.execute(Step::Close, context.clone()).await?;
    drop(session);
    // Only after the last isolated handle is closed may the operational owner connect.
    assert_eq!(
        MmsConnector::driver_capabilities()
            .iter()
            .map(|d| d.id)
            .collect::<Vec<_>>(),
        [query::TLS_IDENTITY]
    );
    let (configured, ingress) = engineering_report_handle(port, false)?;
    let (mut context, _, _) = fixture(port, vec![])?;
    let original = &configured.channel;
    let mut channel = MmsChannel {
        id: original.id,
        name: original.name.clone(),
        driver_id: original.driver_id,
        collection_type: original.collection_type,
        report_type: original.report_type,
        period: original.period,
        status: original.status,
        connection_policy: original.connection_policy.clone(),
        config: original.config.clone(),
    };
    if !report_mode {
        channel.config.report_sources.clear();
        channel.collection_type = CollectionType::Collection;
        channel.period = Some(1000);
    }
    context.runtime_channel = Arc::new(channel);
    context.devices = configured
        .catalog
        .devices
        .values()
        .map(|device| Arc::clone(device) as Arc<dyn RuntimeDevice>)
        .collect();
    context.points_by_device = HashMap::from([(
        2,
        configured
            .catalog
            .points
            .iter()
            .map(|point| Arc::clone(point) as Arc<dyn RuntimePoint>)
            .collect(),
    )]);
    context.ingress = Arc::clone(&ingress) as Arc<dyn SampleIngress>;
    let (supervisor, task, handle) = ready(context).await?;
    let live = handle.live.load_full().context("live association")?;
    let checks = async {
        let scope = ObservationScope {
            channel_id: handle.channel.id,
            revision: 7,
            device: Some("PlantDomain".into()),
            duration_ms: 5000,
            limits: TaskLimits {
                page: 128,
                items: 512,
                bytes: 2 * 1024 * 1024,
                work: 100,
            },
        };
        let observer = handle.prepare_observation(scope)?;
        let observer_context = admitted(2 * 1024 * 1024, Duration::from_secs(5));
        observer
            .execute(Step::Open, observer_context.clone())
            .await?;
        assert!(observer
            .execute(Step::Services, observer_context.clone())
            .await
            .is_err());
        assert!(observer
            .execute(Step::Next, observer_context.clone())
            .await?
            .entries
            .is_empty());
        if report_mode {
            let baseline = ingress
                .accepted
                .lock()
                .map_err(|_| anyhow!("baseline poisoned"))?
                .len();
            assert!(baseline > 0);
            let peer_id = child.id().context("running peer")?.to_string();
            assert!(Command::new("kill")
                .args(["-USR1", &peer_id])
                .status()
                .await?
                .success());
            let reports = async {
                timeout(Duration::from_secs(3), async {
                    loop {
                        if !ingress
                            .patches
                            .lock()
                            .map_err(|_| anyhow!("patches poisoned"))?
                            .is_empty()
                        {
                            return Ok::<(), AnyhowError>(());
                        }
                        time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await??;
                Ok::<(), AnyhowError>(())
            };
            reports.await?;
        } else {
            let device = Arc::clone(handle.catalog.devices.get(&2).context("device")?)
                as Arc<dyn RuntimeDevice>;
            let points: Arc<[Arc<dyn RuntimePoint>]> = handle
                .catalog
                .points
                .iter()
                .map(|point| Arc::clone(point) as Arc<dyn RuntimePoint>)
                .collect();
            let items = vec![(device, points)];

            let poll = collect_compiled(&handle, &items, collection_context(&items)?).await?;
            assert_eq!(poll.data().len(), 1);
        }
        let seen = observer
            .execute(Step::Stop, observer_context.clone())
            .await?;
        assert!(
            seen.coverage.complete && !seen.entries.is_empty(),
            "{seen:?}"
        );
        assert!(seen
            .entries
            .iter()
            .all(|entry| entry.parent == "PlantDomain"
                && entry.readable
                && !entry.writable
                && entry
                    .sample
                    .as_ref()
                    .is_some_and(|sample| sample.origin.is_some())));
        observer.execute(Step::Close, observer_context).await?;
        assert!(
            handle
                .live
                .load()
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &live)),
            "local observation must preserve the original association"
        );
        Ok::<(), AnyhowError>(())
    }
    .await;
    tokio_task::yield_now().await;
    let observed_state = supervisor.subscribe_state().borrow().clone();
    task.stop().await?;
    child.kill().await?;
    child.wait().await?;
    checks.map_err(|cause| {
        anyhow!(
            "isolated capture before installed report={report_mode}: {cause}; state: {:?}",
            observed_state
        )
    })
}
#[tokio::test]
#[ignore = "requires pinned independent engineering-test-peer binary"]
async fn independent_peer_isolated_capture_closes_before_polling() -> AnyhowResult<()> {
    independent_associations(false).await
}
#[tokio::test]
#[ignore = "requires pinned independent engineering-test-peer binary"]
async fn independent_peer_isolated_capture_never_activates_installed_reports() -> AnyhowResult<()> {
    independent_associations(true).await
}

#[tokio::test]
#[ignore = "requires pinned independent engineering-test-peer binary"]
async fn independent_peer_late_response_cannot_reuse_the_failed_isolated_association(
) -> AnyhowResult<()> {
    let binary = env::var("NG_IEC61850_ENGINEERING_PEER_BIN")?;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let port = listener.local_addr()?.port();
    drop(listener);
    let mut child = Command::new(binary)
        .args(["ed21", &port.to_string(), "no-data-reference"])
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;
    let mut lines = BufReader::new(child.stdout.take().context("peer stdout")?).lines();
    assert!(timeout(Duration::from_secs(5), lines.next_line())
        .await??
        .context("peer READY")?
        .starts_with("READY"));
    let proxy = DelayedResponseProxy::start(
        SocketAddr::from(([127, 0, 0, 1], port)),
        ProxyFault::DelayQuery(Duration::from_millis(250)),
    )
    .await?;

    let context = admitted(2 * 1024 * 1024, Duration::from_secs(5));
    let baseline = context.budget.used_bytes();
    let session = isolated(proxy.port, &context)?;
    session.execute(Step::Open, context.clone()).await?;
    proxy.armed.store(true, Ordering::Release);
    let checks = async {
        let mut early = context.clone();
        early.deadline = Instant::now() + Duration::from_millis(65);
        let result = observe(
            &session,
            MmsService::VariableType,
            json!({"domain":"PlantDomain","item":"GGIO1$ST$Ind"}),
            early,
        )
        .await;
        assert!(matches!(result, Err(DriverError::Timeout(_))));
        assert_eq!(proxy.seen_count.load(Ordering::Acquire), 1);
        assert!(context.budget.used_bytes() > baseline);
        assert!(matches!(
            session.execute(Step::Services, context.clone()).await,
            Err(DriverError::ServiceUnavailable)
        ));
        time::sleep(Duration::from_millis(280)).await;
        assert_eq!(proxy.seen_count.load(Ordering::Acquire), 1);
        Ok::<(), AnyhowError>(())
    }
    .await;
    session.execute(Step::Close, context.clone()).await?;
    drop(session);
    assert_eq!(context.budget.used_bytes(), baseline);
    proxy.stop().await;
    child.kill().await?;
    child.wait().await?;
    checks
}

/// Another logical device and gateway-only freshness transitions are not
/// missing observations, even when the window cannot retain a single sample.
#[tokio::test]
async fn passive_scope_precedes_sample_storage_and_gap_accounting() -> AnyhowResult<()> {
    let point = parameter_read_point()?;
    let observation = PointSample::observed(
        point.id,
        Arc::clone(&point.key),
        NGValue::Int32(37),
        Utc::now(),
    );
    let stale = observation.with_freshness(Freshness::Stale, Utc::now());
    let tap = Arc::new(Tap::default());
    let ctx = admitted(65536, Duration::from_secs(5));
    let baseline = ctx.budget.used_bytes();
    let local: &str = &point.root.domain;
    for (domain, sample, bytes, entries, gaps) in [
        ("AnotherDevice", &observation, 4096, 0, 0),
        (local, &stale, 4096, 0, 0),
        (local, &observation, 4096, 0, 1),
        (local, &observation, 65536, 1, 0),
    ] {
        let session = tap.prepare(ObservationScope {
            channel_id: 1,
            revision: 7,
            device: Some(domain.into()),
            duration_ms: 5000,
            limits: TaskLimits {
                page: 1,
                items: 1,
                bytes,
                work: 1,
            },
        })?;
        session.execute(Step::Open, ctx.clone()).await?;
        Signal::poll(&tap, &point, sample);
        let page = session.execute(Step::Stop, ctx.clone()).await?;
        assert_eq!(page.entries.len(), entries);
        assert_eq!(page.coverage.gaps, gaps, "{domain}: {bytes} bytes");
        assert_eq!(page.coverage.complete, gaps == 0);
        assert_eq!(page.coverage.last.is_some(), entries == 1);
        if let [entry] = page.entries.as_slice() {
            assert_eq!(entry.parent, local);
            assert_eq!(entry.sample.as_ref().map(|v| &v.value), Some(&json!(37)));
        }
        session.execute(Step::Close, ctx.clone()).await?;
        assert_eq!(ctx.budget.used_bytes(), baseline);
    }
    Ok(())
}
