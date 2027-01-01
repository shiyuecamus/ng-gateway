//! Real supervised TCP collection against an independently implemented original peer.

use tracing::Span;
#[path = "support/common.rs"]
mod common;
use common::{build_init_context, build_profile_topology, init_tracing};
use ng_driver_cjt188::{connector::Cjt188Connector, types::Cjt188Profile};
use ng_gateway_models::{
    collection::{CollectionPlanCacheKey, SessionCapabilities},
    generation::{ActivationGeneration, ConfigEpoch, SessionEpoch, SessionGeneration},
    sample::QualityValidity,
    value::{data_type::DataType, NGValue},
};
use ng_gateway_sdk::{
    admission::ByteBudget,
    collection::{plan::CollectionPlan, CollectionContext, CollectionIdentity, CollectionOutcome},
    error::{DriverError, DriverResult},
    ingress::{
        IngressError, IngressGeneration, IngressReceipt, IngressWork, PointPatch, SampleIngress,
        TimedIngressReceipt,
    },
    northward::NorthwardData,
    southward::{supervised::SupervisedDriver, types::DataPointType, CollectItem, Driver},
    supervision::{
        protocol::Connector,
        r#loop::{SupervisorLoop, SupervisorParams},
    },
};

use ng_gateway_test_support::peer::ScriptPeer;
use serde_json::Value;
use std::{
    error::Error,
    process::Stdio,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    time,
};
use tokio_util::sync::CancellationToken;

/// This read-only fixture owns generation retirement; it never acknowledges Core acceptance.
#[derive(Debug)]
struct Generation(AtomicBool);
impl SampleIngress for Generation {
    fn generation(&self) -> Result<IngressGeneration, IngressError> {
        if self.0.load(Ordering::Acquire) {
            Ok(IngressGeneration {
                config_epoch: ConfigEpoch::initial(),
                session_epoch: SessionEpoch::initial(),
            })
        } else {
            Err(IngressError::RetirementUnconfirmed)
        }
    }
    fn retire_generation(&self, generation: IngressGeneration) -> Result<(), IngressError> {
        if generation
            != (IngressGeneration {
                config_epoch: ConfigEpoch::initial(),
                session_epoch: SessionEpoch::initial(),
            })
        {
            return Err(IngressError::RetirementUnconfirmed);
        }
        self.0.store(false, Ordering::Release);
        Ok(())
    }
    fn accept(
        &self,
        _: IngressGeneration,
        _: &[NorthwardData],
    ) -> Result<IngressReceipt, IngressError> {
        Err(IngressError::UnsupportedEnvelope)
    }
    fn accept_before(
        &self,
        _: IngressGeneration,
        _: &[NorthwardData],
        _: Instant,
    ) -> Result<TimedIngressReceipt, IngressError> {
        Err(IngressError::UnsupportedEnvelope)
    }
    fn accept_with_work(
        &self,
        generation: IngressGeneration,
        data: &[NorthwardData],
        deadline: Option<Instant>,
        _work: &mut IngressWork,
    ) -> Result<TimedIngressReceipt, IngressError> {
        // This observation double has no authoritative Core preparation workspace.
        match deadline {
            Some(deadline) => self.accept_before(generation, data, deadline),
            None => self
                .accept(generation, data)
                .map(|receipt| TimedIngressReceipt {
                    receipt,
                    admitted_no_later_than: Instant::now(),
                }),
        }
    }

    fn accept_patches(
        &self,
        _: IngressGeneration,
        _: &[PointPatch],
    ) -> Result<IngressReceipt, IngressError> {
        Err(IngressError::UnsupportedEnvelope)
    }
}
fn context(items: &[CollectItem], attempt: u64) -> DriverResult<CollectionContext> {
    CollectionContext::new(
        CollectionIdentity {
            generation: IngressGeneration {
                config_epoch: ConfigEpoch::initial(),
                session_epoch: SessionEpoch::initial(),
            },
            attempt,
        },
        CollectionPlan::from_items(items, {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
                .expect("test budget admission")
        })?,
        Instant::now() + Duration::from_secs(2),
        CancellationToken::new(),
    )
}

async fn collect_compiled(
    driver: &impl Driver,
    items: &[CollectItem],
    context: CollectionContext,
) -> DriverResult<CollectionOutcome> {
    let generation = context.identity().generation;
    let caps = driver
        .session_capabilities(generation)?
        .unwrap_or_else(SessionCapabilities::static_default);
    let key = CollectionPlanCacheKey {
        activation_generation: ActivationGeneration::initial(),
        session_generation: SessionGeneration::from_raw(generation.session_epoch.get())
            .unwrap_or_else(SessionGeneration::initial),
        capabilities: caps,
        concurrency_profile: 1,
    };
    let root = ByteBudget::control_bytes().expect("test root layout");
    let budget = ByteBudget::try_new(root.checked_add(1024 * 1024).expect("test quota total"))
        .expect("test budget admission");
    let compiled =
        driver.compile_collection_plan(generation, items, context.plan(), key, &budget)?;
    driver.execute_compiled_plan(&compiled, context).await
}
#[tokio::test]
#[ignore = "requires explicitly configured independent CJ/T188 reference peer"]
async fn profiles_collect_aliases_or_fail_complete_record_without_false_quality_and_stop_joins_tcp(
) -> Result<(), Box<dyn Error>> {
    init_tracing();

    for (name, profile, fault) in [
        ("standard2004", Cjt188Profile::Standard2004, "normal"),
        ("standard2018", Cjt188Profile::Standard2018, "normal"),
        ("yiduWaterV12", Cjt188Profile::YiduWaterV12, "normal"),
        ("standard2018", Cjt188Profile::Standard2018, "markers"),
        ("standard2018", Cjt188Profile::Standard2018, "exception"),
        ("standard2018", Cjt188Profile::Standard2018, "sequence"),
        ("standard2018", Cjt188Profile::Standard2018, "cipher"),
        ("standard2018", Cjt188Profile::Standard2018, "field-bcd"),
        ("standard2018", Cjt188Profile::Standard2018, "trailing"),
    ] {
        let mut peer = Command::from(ScriptPeer::Cjt188.command(env!("CARGO_MANIFEST_DIR"))?)
            .args(["--profile", name, "--fault", fault, "--stdio-stop"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()?;
        let mut lines = BufReader::new(peer.stdout.take().ok_or("no peer stdout")?).lines();
        let ready = time::timeout(Duration::from_secs(5), lines.next_line())
            .await??
            .ok_or("peer did not start")?;
        let ready: Value = serde_json::from_str(&ready)?;
        let port = u16::try_from(ready["port"].as_u64().ok_or("no port")?)?;
        let (channel, device, mut points) = build_profile_topology(
            profile,
            "127.0.0.1",
            port,
            "00000000000001",
            &["901F", "901F", "901F"],
        );
        points[1].transform.transform_scale = Some(2.0);
        points[2].r#type = DataPointType::Attribute;
        points[2].data_type = DataType::UInt16;
        points[2].unit = None;
        points[2].field_key = "status".into();
        let (mut init, device, points) = build_init_context(channel, device, points);
        init.ingress = Arc::new(Generation(AtomicBool::new(true)));
        let ingress = Arc::clone(&init.ingress);
        let connector = Cjt188Connector::new(init).await?;
        let (owner, _) = SupervisorLoop::new_noop_with_span(
            connector,
            SupervisorParams::default(),
            Span::current(),
            Some(ingress),
        );
        let driver = SupervisedDriver::new(owner);
        driver.start().await?;
        let mut state = driver.subscribe_connection_state();
        time::timeout(Duration::from_secs(5), async {
            while !state.borrow().phase.is_connected() {
                state.changed().await?;
            }
            Ok::<_, Box<dyn Error>>(())
        })
        .await??;
        let items = [(Arc::clone(&device), Arc::clone(&points))];
        let outcome = collect_compiled(&driver, &items, context(&items, 1)?).await;
        if matches!(fault, "normal" | "markers") {
            let outcome = outcome?;
            let samples = outcome
                .data()
                .iter()
                .flat_map(|data| match data {
                    NorthwardData::Telemetry(data) => data.values.as_slice(),
                    NorthwardData::Attributes(data) => data.client_attributes.as_slice(),
                    _ => &[],
                })
                .collect::<Vec<_>>();
            assert_eq!(samples.len(), 3);
            assert_eq!(samples[0].received_time, samples[1].received_time);
            assert_eq!(samples[0].received_time, samples[2].received_time);
            for sample in &samples {
                assert_eq!(sample.source_time, None);
                assert_eq!(sample.source_quality.validity, QualityValidity::Unknown);
            }
            if fault == "markers" {
                assert!(samples[..2].iter().all(|sample| sample.value.is_none()));
            } else {
                assert_eq!(samples[0].value, Some(NGValue::Float64(12.34)));
                assert_eq!(samples[1].value, Some(NGValue::Float64(24.68)));
            }
        } else {
            assert!(matches!(
                outcome,
                Err(DriverError::CodecError(_)) | Err(DriverError::ExecutionError(_))
            ));
        }
        driver.stop().await?;
        peer.stdin
            .take()
            .ok_or("no peer input")?
            .write_all(b"stop\n")
            .await?;
        let final_line = time::timeout(Duration::from_secs(5), lines.next_line())
            .await??
            .ok_or("no peer final report")?;
        let report: Value = serde_json::from_str(&final_line)?;
        assert_eq!(report["reads"], 1, "aliases must use one original read");
        assert_eq!(report["writes"], 0);
        assert_eq!(report["active"], 0);
        assert_eq!(
            report["requests"][0]
                .as_str()
                .ok_or("no original request")?
                .len(),
            32
        );
        assert!(time::timeout(Duration::from_secs(5), peer.wait())
            .await??
            .success());
        eprintln!("CJ/T188 independent peer {name}/{fault}: {report}");
    }
    Ok(())
}
