use super::*;
use crate::{
    association,
    handle::Live,
    query::{self, Query},
    query_owner::Owner,
};
use ::anyhow::{Error as AnyhowError, Result as AnyhowResult};
use ::bytes::Bytes;
use data::{AccessError, AccessResult, FloatingPoint};
use mms::{
    ObjectName, Pdu, Request, Response, TypeSpecification as MmsTypeSpecification, VariableAccess,
};
use ng_gateway_error::capability::CapabilityError;
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease},
    cancellation::Authority,
    capability::{Context as QueryContext, Reply, ResponseReservation},
    southward::types::CollectionType,
};
use std::{env, process::Stdio, result::Result as GenericResult};

use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    sync::{OwnedSemaphorePermit, Semaphore},
    task as tokio_task, time,
};

fn parse(id: &str, value: Value, limits: &Limits) -> DriverResult<Query> {
    let encoded = serde_json::to_vec(&value).map_err(association::error)?;
    Query::parse(id, &encoded, limits)
}
async fn observe(
    handle: &MmsHandle,
    id: &str,
    value: Value,
    context: QueryContext,
) -> DriverResult<Reply> {
    let encoded = serde_json::to_vec(&value).map_err(association::error)?;
    handle.query(id, Bytes::from(encoded), context).await
}

struct Reservation {
    permit: OwnedSemaphorePermit,
    limit: usize,
    budget: ByteBudget,
}
impl ResponseReservation for Reservation {
    fn response_limit(&self) -> usize {
        self.limit
    }
    fn allocation_budget(&self) -> &ByteBudget {
        &self.budget
    }
    fn reserve_response(&self, bytes: usize) -> GenericResult<ByteLease, CapabilityError> {
        self.budget
            .reserve(bytes)
            .ok_or(CapabilityError::ResourceExhausted {
                resource: "fixture response backing",
            })
    }
}
impl Drop for Reservation {
    fn drop(&mut self) {
        assert_eq!(self.permit.num_permits(), self.limit);
    }
}
fn admitted(limit: usize, duration: Duration) -> QueryContext {
    let semaphore = Arc::new(Semaphore::new(limit));
    // Aggregate admission includes the separately owned root and operation signal.
    // The registered wire ceiling and its original semaphore remain unchanged.
    let budget = {
        let root = ByteBudget::control_bytes().expect("test root layout");
        ByteBudget::try_new(
            root.checked_add(
                limit
                    .checked_mul(2)
                    .expect("fixture aggregate byte capacity")
                    .max(65536),
            )
            .expect("test quota total"),
        )
        .expect("test budget admission")
    };
    let authority = Authority::new(budget.clone()).expect("fixture query cancellation authority");
    QueryContext::new(
        Instant::now() + duration,
        authority,
        Arc::new(Reservation {
            permit: semaphore
                .try_acquire_many_owned(limit as u32)
                .expect("test response reservation"),
            limit,
            budget,
        }),
    )
    .expect("fixture query operation admission")
}

#[test]
fn named_type_observation_preserves_scope_and_uses_its_readonly_service_contract(
) -> AnyhowResult<()> {
    for body in [
        json!({"kind":"vmd","item":"Native"}),
        json!({"kind":"domain","domain":"PlantDomain","item":"Native"}),
        json!({"kind":"association","item":"Native"}),
    ] {
        let query = parse(query::NAMED_TYPE, body.clone(), &Limits::default())?;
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
        assert!(parse(query::NAMED_TYPE, invalid, &Limits::default()).is_err());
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
    ] {
        assert!(matches!(
            parse(
                query::READ,
                json!({"variables":[{"domain":"PlantDomain","item":item}]}),
                &Limits::default()
            ),
            Err(DriverError::ConfigurationError(_))
        ));
    }
    assert!(matches!(
        parse("unregistered", json!(null), &Limits::default()),
        Err(DriverError::CapabilityNotSupported { .. })
    ));
    assert!(parse(
        query::TYPE,
        json!({"domain":"PlantDomain","item":"GGIO1$ST$Ind","write":true}),
        &Limits::default()
    )
    .is_err());
    assert!(parse(
        query::DIRECTORY,
        json!({"class":"domains","domain":"other"}),
        &Limits::default()
    )
    .is_err());
    let read = parse(
        query::READ,
        json!({"variables":[{"domain":"PlantDomain","item":"GGIO1$ST$Ind"}]}),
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
    const REPORT: &str = "ng:southward:iec61850:mms:report-control-read";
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
            query::READ,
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
        "ng:southward:iec61850:mms:report-control-read",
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
        query::TYPE,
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
        .map(|_| json!({"domain":"PlantDomain","item":"GGIO1$ST$Ind"}))
        .collect::<Vec<_>>();
    let query = parse(
        query::READ,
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
        query::DIRECTORY,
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
async fn queued_query_deadline_cannot_be_renewed_or_transmitted() -> AnyhowResult<()> {
    let (mut fixture, _, ingress) = fixture(15000, vec![])?;
    fixture.devices.clear();
    fixture.points_by_device.clear();
    let channel = Arc::clone(&fixture.runtime_channel)
        .downcast_arc::<MmsChannel>()
        .map_err(|_| anyhow!("channel"))?;
    let handle = MmsHandle::new(
        Arc::clone(&channel),
        Arc::new(MmsCatalog::new(&fixture, &channel)?),
        ingress,
        fixture.pending_ingress.clone(),
    );
    let (tx, mut rx) = mpsc::channel(1);
    let count = Arc::new(Semaphore::new(1));
    let bytes = Arc::new(Semaphore::new(65536));
    handle.live.store(Some(Arc::new(Live {
        generation: GENERATION,
        calling_window: 1,
        send_bound: 65536,
        receive_bound: 65536,
        tx: mpsc::channel(1).0,
        control_tx: mpsc::channel(1).0,
        query_tx: tx,
        query_count: Arc::clone(&count),
        query_bytes: Arc::clone(&bytes),
        controls: Arc::new(BTreeMap::new()),
        control_bytes: Arc::new(Semaphore::new(1024)),
        control_count: Arc::new(Semaphore::new(1)),
        cancel: CancellationToken::new(),
        quota: Arc::new(Semaphore::new(1)),
        result_bytes: Arc::new(Semaphore::new(1024)),
    })));
    let result = observe(
        &handle,
        query::DIRECTORY,
        json!({"class":"domains"}),
        admitted(4096, Duration::from_millis(20)),
    )
    .await;
    assert!(matches!(result, Err(DriverError::Timeout(_))));
    assert_eq!(
        count.available_permits(),
        0,
        "native admission survives an uncollected queued job"
    );
    let job = rx.try_recv()?;
    let mut owner = Owner::new();
    assert!(owner.admit(job, GENERATION).is_none());
    assert!(owner.is_empty());
    assert_eq!(count.available_permits(), 1);
    assert_eq!(bytes.available_permits(), 65536);
    Ok(())
}

async fn online_queries_with_peer(report_mode: bool) -> AnyhowResult<()> {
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
        let directory = observe(
            &handle,
            query::DIRECTORY,
            json!({"class":"domains"}),
            admitted(2 * 1024 * 1024, Duration::from_secs(3)),
        )
        .await?;
        let directory: Value = serde_json::from_slice(directory.as_ref())?;
        let directory = &directory["result"];
        assert_eq!(directory["names"], json!(["PlantDomain"]));
        assert_eq!(directory["more_follows"], false);
        let specification = observe(
            &handle,
            query::TYPE,
            json!({"domain":"PlantDomain","item":"GGIO1$MX$Vector"}),
            admitted(2 * 1024 * 1024, Duration::from_secs(3)),
        )
        .await?;
        let specification: Value = serde_json::from_slice(specification.as_ref())?;
        let specification = &specification["result"];
        assert_eq!(
            specification["specification"]["components"][0]["specification"]["elements"],
            3
        );
        let members = observe(
            &handle,
            query::MEMBERS,
            json!({"domain":"PlantDomain","item":"LLN0$Events"}),
            admitted(2 * 1024 * 1024, Duration::from_secs(3)),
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
            &handle,
            query::READ,
            json!({"variables":[{"domain":"PlantDomain","item":"GGIO1$ST$Ind"}]}),
            admitted(2 * 1024 * 1024, Duration::from_secs(3)),
        )
        .await?;
        let response: Value = serde_json::from_slice(response.as_ref())?;
        let response = &response["result"];
        assert_eq!(response["results"][0]["value"]["kind"], "structure");
        let block_type = observe(
            &handle,
            query::TYPE,
            json!({"domain":"PlantDomain","item":"LLN0$RP$urEvents01"}),
            admitted(2 * 1024 * 1024, Duration::from_secs(3)),
        )
        .await?;
        let block_type: Value = serde_json::from_slice(block_type.as_ref())?;
        let block = observe(
            &handle,
            query::REPORT,
            json!({"domain":"PlantDomain","item":"LLN0$RP$urEvents01"}),
            admitted(2 * 1024 * 1024, Duration::from_secs(3)),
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
            let queries = async {
                for _ in 0..12 {
                    observe(
                        &handle,
                        query::REPORT,
                        json!({"domain":"PlantDomain","item":"LLN0$RP$urEvents01"}),
                        admitted(4096, Duration::from_secs(3)),
                    )
                    .await?;
                }
                Ok::<(), AnyhowError>(())
            };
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
            tokio::try_join!(queries, reports)?;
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
            let (poll, observation) = tokio::join!(
                collect_compiled(&handle, &items, collection_context(&items)?),
                observe(
                    &handle,
                    query::TYPE,
                    json!({"domain":"PlantDomain","item":"GGIO1$ST$Ind"}),
                    admitted(4096, Duration::from_secs(3))
                )
            );
            assert_eq!(poll?.data().len(), 1);
            observation?;
        }
        assert!(
            handle
                .live
                .load()
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &live)),
            "queries must preserve the original association"
        );
        assert_eq!(
            live.query_count.available_permits(),
            handle.channel.config.limits.max_pending_queries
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
            "online queries report={report_mode}: {cause}; state: {:?}",
            observed_state
        )
    })
}
#[tokio::test]
#[ignore = "requires pinned independent engineering-test-peer binary"]
async fn independent_peer_registered_queries_share_the_polling_association() -> AnyhowResult<()> {
    online_queries_with_peer(false).await
}
#[tokio::test]
#[ignore = "requires pinned independent engineering-test-peer binary"]
async fn independent_peer_registered_queries_keep_reports_and_gi_live() -> AnyhowResult<()> {
    online_queries_with_peer(true).await
}

#[tokio::test]
#[ignore = "requires pinned independent engineering-test-peer binary"]
async fn independent_peer_abandoned_query_retains_native_admission_until_its_late_response(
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
    let (mut context, _, _) = fixture(proxy.port, vec![])?;
    Arc::get_mut(&mut context.runtime_channel)
        .and_then(|channel| channel.downcast_mut::<MmsChannel>())
        .context("unique query fixture channel")?
        .connection_policy
        .read_timeout_ms = 60;
    context.devices = vec![Arc::new(Device {
        id: 2,
        channel_id: 1,
        name: "online".into(),
        kind: "ied".into(),
        logical_device: Arc::from("PlantDomain"),
        status: Status::Enabled,
    })];
    let (_, task, handle) = ready(context).await?;
    let live = handle.live.load_full().context("live association")?;
    proxy.armed.store(true, Ordering::Release);
    let checks = async {
        let result = observe(
            &handle,
            query::TYPE,
            json!({"domain":"PlantDomain","item":"GGIO1$ST$Ind"}),
            admitted(4096, Duration::from_secs(1)),
        )
        .await;
        assert!(matches!(result, Err(DriverError::Timeout(_))));
        assert_eq!(proxy.seen_count.load(Ordering::Acquire), 1);
        assert_eq!(live.query_count.available_permits(), 1);
        assert_eq!(
            live.query_bytes.available_permits(),
            handle.channel.config.limits.max_query_queue_bytes - 32 * 1024
        );
        timeout(Duration::from_secs(2), async {
            loop {
                if live.query_count.available_permits() == 2 {
                    break;
                }
                time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await?;
        assert_eq!(
            live.query_bytes.available_permits(),
            handle.channel.config.limits.max_query_queue_bytes
        );
        assert!(handle
            .live
            .load()
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &live)));
        proxy.armed.store(false, Ordering::Release);
        observe(
            &handle,
            query::DIRECTORY,
            json!({"class":"domains"}),
            admitted(4096, Duration::from_secs(1)),
        )
        .await?;
        Ok::<(), AnyhowError>(())
    }
    .await;
    task.stop().await?;
    proxy.stop().await;
    child.kill().await?;
    child.wait().await?;
    checks
}
