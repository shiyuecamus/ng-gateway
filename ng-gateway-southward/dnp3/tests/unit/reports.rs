use crate::{
    handle::Dnp3Handle,
    handler::Dnp3SoeHandler,
    points::Points,
    types::{Dnp3Channel, Dnp3Device, Dnp3Point, Dnp3PointGroup},
};
use dnp3::{
    app::{
        measurement::{AnalogInput, BinaryInput, Flags, Time},
        ControlField, Iin, QualifierCode, ResponseFunction, ResponseHeader, Sequence, Variation,
    },
    master::{HeaderInfo, ReadContext, ReadHandler, ReadType, TaskError},
};
use ng_gateway_models::{
    generation::{ConfigEpoch, SessionEpoch},
    sample::{PointSample, QualityValidity},
    value::{binary::BinaryValue, data_type::DataType, NGValue},
};
use ng_gateway_sdk::{
    admission::ByteBudget,
    ingress::{
        IngressError, IngressGeneration, IngressReceipt, IngressWork, PointPatch, SampleIngress,
        TimedIngressReceipt,
    },
    installation::InstallationRoot,
    northward::NorthwardData,
    revocation,
    southward::{
        model::{ConnectionPolicy, SouthwardInitContext},
        transport::{ethernet::EthernetCaptureRegistry, noop::NoopSouthwardTransportMeter},
        types::{AccessMode, CollectionType, DataPointType, ReportType, Status},
        RuntimeChannel, RuntimeDevice, RuntimePoint,
    },
    supervision::observer::NoopObserverFactory,
    transform::Transform,
};
use tokio::time;
use tokio_util::sync::CancellationToken;

use std::{
    collections::HashMap,
    env,
    error::Error,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

#[derive(Debug, Default)]
struct Ingress {
    data: Mutex<Vec<NorthwardData>>,
    reject: AtomicBool,
}
impl SampleIngress for Ingress {
    fn generation(&self) -> Result<IngressGeneration, IngressError> {
        Ok(IngressGeneration {
            config_epoch: ConfigEpoch::initial(),
            session_epoch: SessionEpoch::initial(),
        })
    }
    fn retire_generation(&self, _: IngressGeneration) -> Result<(), IngressError> {
        Err(IngressError::RetirementUnconfirmed)
    }
    fn accept(
        &self,
        _: IngressGeneration,
        data: &[NorthwardData],
    ) -> Result<IngressReceipt, IngressError> {
        if self.reject.load(Ordering::Acquire) {
            return Err(IngressError::ObsoleteGeneration);
        }
        let mut recorded = self.data.lock().expect("report test ingress");
        for envelope in data {
            recorded.push(match envelope {
                NorthwardData::Telemetry(value) => NorthwardData::Telemetry(value.clone()),
                NorthwardData::Attributes(value) => NorthwardData::Attributes(value.clone()),
                _ => return Err(IngressError::UnsupportedEnvelope),
            });
        }
        Ok(IngressReceipt {
            accepted_samples: data
                .iter()
                .map(|item| match item {
                    NorthwardData::Telemetry(data) => data.values.len(),
                    _ => 0,
                })
                .sum(),
            changed_samples: 0,
        })
    }
    fn accept_before(
        &self,
        _: IngressGeneration,
        data: &[NorthwardData],
        deadline: Instant,
    ) -> Result<TimedIngressReceipt, IngressError> {
        if self.reject.load(Ordering::Acquire) {
            return Err(IngressError::ObsoleteGeneration);
        }
        let mut recorded = self.data.lock().map_err(|_| IngressError::Unavailable)?;
        let admitted_at = Instant::now();
        if admitted_at >= deadline {
            return Err(IngressError::AdmissionExpired);
        }
        for envelope in data {
            recorded.push(match envelope {
                NorthwardData::Telemetry(value) => NorthwardData::Telemetry(value.clone()),
                NorthwardData::Attributes(value) => NorthwardData::Attributes(value.clone()),
                _ => return Err(IngressError::UnsupportedEnvelope),
            });
        }
        Ok(TimedIngressReceipt {
            receipt: IngressReceipt {
                accepted_samples: data
                    .iter()
                    .map(|item| match item {
                        NorthwardData::Telemetry(data) => data.values.len(),
                        _ => 0,
                    })
                    .sum(),
                changed_samples: 0,
            },
            admitted_no_later_than: admitted_at,
        })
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

pub(crate) struct Fixture {
    pub(crate) handler: Dnp3SoeHandler,
    ingress: Arc<Ingress>,
    pub(crate) staging: ByteBudget,
}
impl Fixture {
    pub(crate) fn new(
        group: Dnp3PointGroup,
        data_type: DataType,
        aliases: i32,
        object_limit: usize,
        byte_limit: usize,
        host_bytes: usize,
    ) -> Result<Self, Box<dyn Error>> {
        let channel = Arc::new(Dnp3Channel {
            id: 1,
            name: "report aliases".into(),
            driver_id: 1,
            collection_type: CollectionType::Report,
            report_type: ReportType::Change,
            period: None,
            status: Status::Enabled,
            connection_policy: ConnectionPolicy::default(),
            config: serde_json::from_value(
                serde_json::json!({"connection":{"type":"tcp","host":"127.0.0.1","port":1},"localAddr":2,"remoteAddr":1}),
            )?,
        });
        let device: Arc<dyn RuntimeDevice> = Arc::new(Dnp3Device {
            id: 1,
            channel_id: 1,
            device_name: "native outstation".into(),
            device_type: "test".into(),
            status: Status::Enabled,
        });
        let points = (1..=aliases)
            .map(|id| {
                Arc::new(Dnp3Point {
                    id,
                    device_id: 1,
                    name: format!("p{id}"),
                    key: format!("p{id}"),
                    r#type: DataPointType::Telemetry,
                    data_type,
                    access_mode: AccessMode::Read,
                    unit: None,
                    min_value: None,
                    max_value: None,
                    transform: Transform::default(),
                    group,
                    index: 0,
                    command: None,
                }) as Arc<dyn RuntimePoint>
            })
            .collect::<Vec<_>>();
        let ingress = Arc::new(Ingress::default());
        let ctx = {
            let allocation_budget = {
                let root = ByteBudget::control_bytes().expect("test root layout");
                ByteBudget::try_new(
                    root.checked_add(256 * 1024 * 1024)
                        .expect("test quota total"),
                )
                .expect("test budget admission")
            };
            SouthwardInitContext {
                installation_root: InstallationRoot::new(
                    &env::current_dir().expect("test launch directory"),
                    &allocation_budget,
                )
                .expect("admitted test installation root"),
                model_budget: allocation_budget.clone(),
                allocation_budget,
                pending_ingress: {
                    let root = ByteBudget::control_bytes().expect("test root layout");
                    ByteBudget::try_new(root.checked_add(host_bytes).expect("test quota total"))
                        .expect("test budget admission")
                },
                prepared: None,
                revocations: Arc::new(revocation::Unavailable),
                ethernet_captures: EthernetCaptureRegistry::new(1, 1024 * 1024)?,
                devices: vec![device],
                points_by_device: HashMap::from([(1, points)]),
                runtime_channel: Arc::clone(&channel) as Arc<dyn RuntimeChannel>,
                ingress: Arc::clone(&ingress) as Arc<dyn SampleIngress>,
                channel_id: 1,
                transport_meter: Arc::new(NoopSouthwardTransportMeter),
                observer_factory: Arc::new(NoopObserverFactory),
            }
        };
        let points = Arc::new(Points::from_context(&ctx, 4096)?);
        let handle = Dnp3Handle::new(
            channel,
            Arc::clone(&ingress) as Arc<dyn SampleIngress>,
            points,
        );
        let handler = Dnp3SoeHandler::new(
            Arc::clone(&handle.points),
            Arc::clone(&ingress) as Arc<dyn SampleIngress>,
            ingress.generation()?,
            ctx.pending_ingress.clone(),
            object_limit,
            byte_limit,
        );
        Ok(Self {
            handler,
            ingress,
            staging: ctx.pending_ingress,
        })
    }
    pub(crate) fn samples(&self) -> Result<Vec<PointSample>, Box<dyn Error>> {
        let data = self
            .ingress
            .data
            .lock()
            .map_err(|_| "test ingress poisoned")?;
        Ok(data
            .iter()
            .flat_map(|item| match item {
                NorthwardData::Telemetry(data) => data.values.clone(),
                _ => Vec::new(),
            })
            .collect())
    }
}
pub(crate) fn response_header() -> ResponseHeader {
    ResponseHeader {
        control: ControlField {
            fir: true,
            fin: true,
            con: false,
            uns: false,
            seq: Sequence::default(),
        },
        function: ResponseFunction::Response,
        iin: Iin::default(),
    }
}
fn binary_info(has_flags: bool) -> HeaderInfo {
    HeaderInfo {
        variation: Variation::Group2Var1,
        qualifier: QualifierCode::CountAndPrefix16,
        is_event: true,
        has_flags,
    }
}

#[tokio::test]
async fn same_native_group_index_fans_out_to_all_aliases_with_one_original_reception_time(
) -> Result<(), Box<dyn Error>> {
    let Fixture {
        mut handler,
        ingress,
        staging: _,
    } = Fixture::new(
        Dnp3PointGroup::BinaryInput,
        DataType::Boolean,
        2,
        16384,
        4 * 1024 * 1024,
        8 * 1024 * 1024,
    )?;
    let header = ResponseHeader {
        control: ControlField {
            fir: true,
            fin: true,
            con: false,
            uns: false,
            seq: Sequence::default(),
        },
        function: ResponseFunction::Response,
        iin: Iin::default(),
    };
    let _ = handler.begin_fragment(ReadType::SinglePoll, header);
    let info = HeaderInfo {
        variation: Variation::Group2Var1,
        qualifier: QualifierCode::CountAndPrefix16,
        is_event: true,
        has_flags: true,
    };
    handler.handle_binary_input(
        info,
        &mut [(
            BinaryInput::new(true, Flags::ONLINE, Time::synchronized(1234)),
            0,
        )]
        .into_iter(),
    );
    let completed = handler.end_fragment(ReadType::SinglePoll, header, None);
    completed.get().await?;
    let data = ingress.data.lock().map_err(|_| "test ingress poisoned")?;
    let values = match data.as_slice() {
        [NorthwardData::Telemetry(data)] => &data.values,
        _ => return Err("missing complete native fragment".into()),
    };
    assert_eq!(
        values.len(),
        2,
        "one original wire address must retain every configured alias"
    );
    assert_eq!(values[0].received_time, values[1].received_time);
    assert_eq!(values[0].source_time, values[1].source_time);
    Ok(())
}

#[tokio::test]
async fn repeated_events_in_one_fragment_keep_the_latest_complete_alias_state(
) -> Result<(), Box<dyn Error>> {
    let mut fixture = Fixture::new(
        Dnp3PointGroup::BinaryInput,
        DataType::Boolean,
        2,
        8,
        4096,
        8192,
    )?;
    let header = response_header();
    fixture
        .handler
        .begin_fragment(ReadType::SinglePoll, header)
        .get()
        .await;
    assert_eq!(
        fixture.staging.used_bytes(),
        4096 + ByteBudget::control_bytes().expect("root layout")
    );
    fixture.handler.handle_binary_input(
        binary_info(true),
        &mut [
            (
                BinaryInput::new(true, Flags::ONLINE, Time::synchronized(1234)),
                0,
            ),
            (
                BinaryInput::new(false, Flags::COMM_LOST, Time::unsynchronized(2345)),
                0,
            ),
        ]
        .into_iter(),
    );
    fixture
        .handler
        .end_fragment(ReadType::SinglePoll, header, None)
        .get()
        .await?;
    assert_eq!(
        fixture.staging.used_bytes(),
        ByteBudget::control_bytes().expect("root layout")
    );
    let samples = fixture.samples()?;
    assert_eq!(samples.len(), 2);
    for sample in &samples {
        assert_eq!(sample.value, Some(NGValue::Boolean(false)));
        assert_eq!(
            sample.source_time.map(|time| time.timestamp_millis()),
            Some(2345)
        );
        assert_eq!(sample.source_quality.validity, QualityValidity::Invalid);
        let quality = sample
            .time_quality
            .as_ref()
            .ok_or("missing native time quality")?;
        assert_eq!(quality.validity, QualityValidity::Questionable);
        assert_eq!(
            quality.raw.as_ref().map(|raw| raw.bytes.as_ref()),
            Some(&[0x29, 0x09, 0, 0, 0, 0][..])
        );
    }
    assert_eq!(samples[0].received_time, samples[1].received_time);
    Ok(())
}

#[tokio::test]
async fn a_fragment_cannot_commit_after_its_original_read_expires_or_is_cancelled(
) -> Result<(), Box<dyn Error>> {
    for cancel in [false, true] {
        let mut fixture = Fixture::new(
            Dnp3PointGroup::BinaryInput,
            DataType::Boolean,
            2,
            8,
            4096,
            8192,
        )?;
        let token = CancellationToken::new();
        let context = ReadContext::new(
            Instant::now() + Duration::from_millis(if cancel { 1000 } else { 10 }),
            token.clone(),
        );
        let header = response_header();
        fixture
            .handler
            .begin_fragment(ReadType::SinglePoll, header)
            .get()
            .await;
        fixture.handler.handle_binary_input(
            binary_info(true),
            &mut [(
                BinaryInput::new(true, Flags::ONLINE, Time::synchronized(1234)),
                0,
            )]
            .into_iter(),
        );
        if cancel {
            token.cancel();
        } else {
            time::sleep(Duration::from_millis(20)).await;
        }
        assert!(matches!(
            fixture
                .handler
                .end_fragment(ReadType::SinglePoll, header, Some(&context))
                .get()
                .await,
            Err(TaskError::ReadInterrupted)
        ));
        assert!(fixture.samples()?.is_empty());
        assert_eq!(
            fixture.staging.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    Ok(())
}

#[tokio::test]
async fn capacity_or_host_rejection_publishes_none_and_releases_the_exact_staging_lease(
) -> Result<(), Box<dyn Error>> {
    for (objects, bytes, host, reject) in [
        (1, 4096, 8192, false),
        (8, 1, 8192, false),
        (8, 4096, 1, false),
        (8, 4096, 8192, true),
    ] {
        let mut fixture = Fixture::new(
            Dnp3PointGroup::BinaryInput,
            DataType::Boolean,
            2,
            objects,
            bytes,
            host,
        )?;
        fixture.ingress.reject.store(reject, Ordering::Release);
        let header = response_header();
        fixture
            .handler
            .begin_fragment(ReadType::SinglePoll, header)
            .get()
            .await;
        fixture.handler.handle_binary_input(
            binary_info(true),
            &mut [
                (
                    BinaryInput::new(true, Flags::ONLINE, Time::synchronized(1234)),
                    0,
                ),
                (
                    BinaryInput::new(false, Flags::ONLINE, Time::synchronized(2345)),
                    0,
                ),
            ]
            .into_iter(),
        );
        assert!(matches!(
            fixture
                .handler
                .end_fragment(ReadType::SinglePoll, header, None)
                .get()
                .await,
            Err(TaskError::ReadAdmissionRejected)
        ));
        assert!(fixture.samples()?.is_empty());
        assert_eq!(
            fixture.staging.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    Ok(())
}

#[tokio::test]
async fn nonfinite_or_inexact_native_analog_rejects_the_whole_fragment_and_next_fragment_recovers(
) -> Result<(), Box<dyn Error>> {
    for (data_type, invalid) in [
        (DataType::Float64, f64::NAN),
        (DataType::Float64, f64::INFINITY),
        (DataType::Int16, 1.5),
        (DataType::Int16, 32768.0),
        (DataType::Float32, 1.0e100),
    ] {
        let mut fixture = Fixture::new(Dnp3PointGroup::AnalogInput, data_type, 2, 8, 4096, 8192)?;
        let header = response_header();
        let info = HeaderInfo {
            variation: Variation::Group32Var8,
            ..binary_info(true)
        };
        fixture
            .handler
            .begin_fragment(ReadType::SinglePoll, header)
            .get()
            .await;
        fixture.handler.handle_analog_input(
            info,
            &mut [
                (
                    AnalogInput::new(1.0, Flags::ONLINE, Time::synchronized(1234)),
                    0,
                ),
                (
                    AnalogInput::new(invalid, Flags::ONLINE, Time::synchronized(2345)),
                    0,
                ),
            ]
            .into_iter(),
        );
        assert!(matches!(
            fixture
                .handler
                .end_fragment(ReadType::SinglePoll, header, None)
                .get()
                .await,
            Err(TaskError::ReadAdmissionRejected)
        ));
        assert!(fixture.samples()?.is_empty());
        assert_eq!(
            fixture.staging.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        fixture
            .handler
            .begin_fragment(ReadType::SinglePoll, header)
            .get()
            .await;
        fixture.handler.handle_analog_input(
            info,
            &mut [(
                AnalogInput::new(2.0, Flags::ONLINE, Time::synchronized(3456)),
                0,
            )]
            .into_iter(),
        );
        fixture
            .handler
            .end_fragment(ReadType::SinglePoll, header, None)
            .get()
            .await?;
        assert_eq!(fixture.samples()?.len(), 2);
        assert_eq!(
            fixture.staging.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    Ok(())
}

#[tokio::test]
async fn octets_are_exact_binary_or_explicit_valid_utf8_and_have_no_synthetic_source_fields(
) -> Result<(), Box<dyn Error>> {
    for data_type in [DataType::Binary, DataType::String] {
        let mut fixture = Fixture::new(Dnp3PointGroup::OctetString, data_type, 2, 8, 4096, 8192)?;
        let header = response_header();
        fixture
            .handler
            .begin_fragment(ReadType::SinglePoll, header)
            .get()
            .await;
        let values = [(&[0xff, 0x00][..], 0)];
        let mut octets = values.iter().copied();
        fixture
            .handler
            .handle_octet_string(binary_info(false), &mut octets);
        let result = fixture
            .handler
            .end_fragment(ReadType::SinglePoll, header, None)
            .get()
            .await;
        if data_type == DataType::String {
            assert!(matches!(result, Err(TaskError::ReadAdmissionRejected)));
            assert!(fixture.samples()?.is_empty());
        } else {
            result?;
            let samples = fixture.samples()?;
            assert_eq!(samples.len(), 2);
            for sample in &samples {
                assert_eq!(
                    sample.value,
                    Some(NGValue::Binary(BinaryValue::from(&[0xff, 0x00])))
                );
                assert_eq!(sample.source_quality.validity, QualityValidity::Unknown);
                assert!(sample.source_quality.raw.is_none());
                assert!(sample.source_time.is_none());
                assert!(sample.time_quality.is_none());
            }
        }
        assert_eq!(
            fixture.staging.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
    }
    Ok(())
}
