use super::*;
use crate::{
    bus::{Bus, Config, MeterBus},
    framing::Framing,
    types::{Dl645ChannelConfig, Dl645Connection, Dl645Version},
};
use bytes::Bytes;
use futures::{SinkExt, StreamExt};
use ng_gateway_sdk::{
    control_binding::{ControlBinding, ControlFootprint},
    southward::{
        model::ConnectionPolicy,
        types::{CollectionType, DataType, ReportType, Status},
        validation::{ActionInputLimits, ActionInputs},
        RuntimeParameter,
    },
};
use ng_proto_dlt645::{
    address::Address,
    control::{Control, Version},
    di::Di,
    frame::Frame,
    read::Limits,
    request::{Request, Security},
};
use std::error::Error;
use tokio_util::codec::Framed;

#[path = "../../../../ng-gateway-sdk/tests/support/control_context.rs"]
mod control_context;

#[test]
fn clear_commands_require_an_explicit_boolean_execute_value_before_preparation(
) -> ng_gateway_sdk::error::DriverResult<()> {
    let original = ng_gateway_runtime::admission::ByteBudget::try_new(1024 * 1024)
        .map_err(|_| DriverError::DataAdmission)?;
    let receiving = ng_gateway_runtime::allocation::Shared::try_new(&original, || {
        ng_gateway_runtime::admission::DataLease::from(
            ng_gateway_runtime::admission::ByteLease::new(original.clone()),
        )
    })
    .map_err(|_| DriverError::DataAdmission)?;
    let handle = Dl645Handle::new(Arc::new(Dl645Channel {
        id: 1,
        name: "owned fixture".into(),
        driver_id: 1,
        collection_type: CollectionType::Collection,
        report_type: ReportType::Change,
        period: Some(1000),
        status: Status::Enabled,
        connection_policy: ConnectionPolicy::default(),
        config: Dl645ChannelConfig {
            version: Dl645Version::V2007,
            connection: Dl645Connection::Tcp {
                host: "127.0.0.1".into(),
                port: 1,
            },
            max_response_frames: 8,
            max_response_bytes: 1600,
            max_noise_bytes: 1024,
            max_pending_requests: 32,
            wakeup_preamble: Vec::new(),
        },
    }));
    let address = "000000000001"
        .parse::<Address>()
        .map_err(|error| DriverError::ValidationError(error.to_string()))?;
    let security = Security {
        password: [4, 1, 2, 3],
        operator: [4, 5, 6, 7],
    };
    for function_code in [
        Dl645FunctionCode::ClearMaxDemand,
        Dl645FunctionCode::ClearMeter,
    ] {
        let parameter = Dl645Parameter {
            name: "Execute".into(),
            key: "execute".into(),
            data_type: DataType::Boolean,
            required: true,
            default_value: None,
            min_value: None,
            max_value: None,
            decimals: None,
            bcd_bytes: None,
            bcd_signed: false,
            transform: ng_gateway_sdk::transform::Transform::default(),
            function_code,
            di: None,
        };
        assert!(
            handle
                .prepare_control(&parameter, &NGValue::Boolean(false), address, security)
                .is_err(),
            "false must not prepare a physical clear"
        );
        assert!(
            handle
                .prepare_control(&parameter, &NGValue::UInt8(1), address, security)
                .is_err(),
            "a numeric token is not Boolean execution intent"
        );
        assert!(handle
            .prepare_control(&parameter, &NGValue::Boolean(true), address, security)
            .is_ok());
        let inputs: [Arc<dyn RuntimeParameter>; 1] = [Arc::new(parameter.clone())];
        for source in [
            serde_json::json!(0),
            serde_json::json!(1),
            serde_json::json!(2),
            serde_json::json!(-1),
        ] {
            let resolved =
                ActionInputs::new(&inputs, Some(&source), ActionInputLimits::new(1, 1024)?)?
                    .resolve(&receiving);
            assert!(
                matches!(resolved, Err(DriverError::ValidationError(_))),
                "JSON numeric tokens must be refused before a physical clear can be prepared"
            );
        }
        for execute in [false, true] {
            let source = serde_json::json!(execute);
            let resolved =
                ActionInputs::new(&inputs, Some(&source), ActionInputLimits::new(1, 1024)?)?
                    .resolve(&receiving)?;
            let value = &resolved
                .first()
                .ok_or_else(|| DriverError::ConfigurationError("missing execution input".into()))?
                .1;
            assert_eq!(
                handle
                    .prepare_control(&parameter, value, address, security)
                    .is_ok(),
                execute
            );
        }
        let mut inverted = parameter.clone();
        inverted.transform.transform_negate = true;
        assert!(
            handle
                .prepare_control(&inverted, &NGValue::Boolean(true), address, security)
                .is_err(),
            "execution intent must never inherit numeric/Boolean inversion"
        );
        let mut retyped = parameter;
        retyped.transform.transform_data_type = Some(DataType::UInt8);
        assert!(handle
            .prepare_control(&retyped, &NGValue::Boolean(true), address, security)
            .is_err());
    }
    Ok(())
}

#[tokio::test]
async fn accepted_meter_request_survives_later_exception_or_missing_response(
) -> Result<(), Box<dyn Error>> {
    for reject in [true, false] {
        let version = Dl645Version::V2007;
        let address = "000000000001".parse::<Address>()?;
        let handle = Dl645Handle::new(Arc::new(Dl645Channel {
            id: 1,
            name: "fixture".into(),
            driver_id: 1,
            collection_type: CollectionType::Collection,
            report_type: ReportType::Change,
            period: Some(1000),
            status: Status::Enabled,
            connection_policy: ConnectionPolicy::default(),
            config: Dl645ChannelConfig {
                version,
                connection: Dl645Connection::Tcp {
                    host: "127.0.0.1".into(),
                    port: 1,
                },
                max_response_frames: 8,
                max_response_bytes: 1600,
                max_noise_bytes: 1024,
                max_pending_requests: 32,
                wakeup_preamble: Vec::new(),
            },
        }));
        let device = Dl645Device {
            id: 1,
            channel_id: 1,
            device_name: "fixture".into(),
            device_type: "meter".into(),
            status: Status::Enabled,
            address,
            password: "00000000".into(),
            operator_code: Some("00000000".into()),
        };
        let (transport, peer) = tokio::io::duplex(2048);
        let session: Arc<dyn Bus> = Arc::new(MeterBus::with_stream(
            transport,
            Config {
                version: Version::V2007,
                wakeup_preamble: Vec::new(),
                response: Limits {
                    frames: 8,
                    bytes: 1600,
                },
                noise_bytes: 1024,
                pending_requests: 32,
            },
        )?);
        handle.attach_session(Arc::clone(&session));
        let mut peer = Framed::new(peer, Framing::new(version.into(), 1024));
        let requests = (0..3)
            .map(|_| {
                Request::write(
                    Version::V2007,
                    address,
                    Di(1),
                    &[1, 2],
                    Security {
                        password: [0; 4],
                        operator: [0; 4],
                    },
                )
            })
            .collect::<Result<Vec<_>, _>>()?;
        let context = control_context::Input::new()
            .expect("standalone original control input")
            .context(
                &device,
                ControlBinding {
                    authority_id: control_context::authority_id(),
                    requires_termination: false,
                    requires_release: false,
                    footprints: vec![ControlFootprint::Object {
                        space: "dlt645:di".into(),
                        key: "00000001".into(),
                    }],
                },
                Duration::from_millis(150),
                None,
            );
        let server = async {
            let first = peer.next().await.ok_or("missing first request")??;
            peer.send(Frame {
                address,
                control: Control(first.control.0 | 0x80),
                data: Bytes::new(),
            })
            .await?;
            let second = peer.next().await.ok_or("missing second request")??;
            if reject {
                peer.send(Frame {
                    address,
                    control: Control(second.control.0 | 0xc0),
                    data: Bytes::from_static(&[0x04]),
                })
                .await?;
            }
            Ok::<_, Box<dyn Error>>(peer)
        };
        let (outcome, peer) = tokio::join!(
            handle.dispatch_controls(requests, context, ControlSendPhase::Action),
            server
        );
        let mut peer = peer?;
        let evidence = match outcome? {
            ControlOutcome::PartialServiceAcceptance { evidence } if reject => evidence,
            ControlOutcome::Indeterminate {
                evidence: Some(evidence),
                ..
            } if !reject => evidence,
            _ => return Err("incorrect meter batch certainty".into()),
        };
        assert_eq!(evidence["acceptedRequests"], 1);
        assert_eq!(evidence["notAttemptedRequests"], 1);
        assert_eq!(evidence["indeterminateRequests"], usize::from(!reject));
        if reject {
            assert!(tokio::time::timeout(Duration::from_millis(20), peer.next())
                .await
                .is_err());
        }
        session.close().await?;
    }
    Ok(())
}
