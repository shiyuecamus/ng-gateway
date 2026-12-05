//! An independent MQTT consumer for the public SDK installation journey.
use ng_gateway_sdk::{
    admission::ByteBudget,
    delivery::{DeliveryConfirmation, DeliveryError, DeliveryRequest, DeliveryTicket},
    error::{NorthwardError, NorthwardResult},
    northward::{supervised::NorthwardHandle, NorthwardInitContext, PluginConfig},
    supervision::{
        converter::NorthwardModelConverter,
        protocol::{Connector, RunOutcome, Session, SessionContext},
        state::{FailureKind, FailurePhase},
    },
    ui_schema::{Field, Node, PluginConfigSchemas, RuleValue, Rules, UiDataType},
};
use rumqttc::{
    AsyncClient, ConnectReturnCode, Event, EventLoop, MqttOptions, Outgoing, Packet, PublishOptions,
};
use serde::Deserialize;
use serde_json::Value;
use std::{io::ErrorKind as StdErrorKind, net::SocketAddr, sync::Arc};
use tokio::{sync::Semaphore, time::timeout_at};
use tokio_util::sync::CancellationToken;

const MAX_PAYLOAD_BYTES: usize = 16 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    endpoint: SocketAddr,
    topic: String,
}

impl PluginConfig for Settings {}

#[derive(Default)]
struct Configuration;

impl NorthwardModelConverter for Configuration {
    fn convert_plugin_config(&self, value: Value) -> NorthwardResult<Arc<dyn PluginConfig>> {
        let config: Settings =
            serde_json::from_value(value).map_err(|error| NorthwardError::ConfigurationError {
                message: error.to_string(),
            })?;
        if config.endpoint.port() == 0
            || config.topic.is_empty()
            || config.topic.len() > 128
            || config.topic.contains(['+', '#', '\0'])
        {
            return Err(NorthwardError::ConfigurationError {
                message: "A nonzero MQTT port and a bounded concrete topic are required".into(),
            });
        }
        Ok(Arc::new(config))
    }

    fn validate_config_transition(
        &self,
        previous: &dyn PluginConfig,
        candidate: &dyn PluginConfig,
    ) -> NorthwardResult<()> {
        if previous.downcast_ref::<Settings>().is_some()
            && candidate.downcast_ref::<Settings>().is_some()
        {
            Ok(())
        } else {
            Err(NorthwardError::ConfigurationError {
                message: "Unexpected MQTT settings type".into(),
            })
        }
    }
}

struct Publisher {
    settings: Arc<Settings>,
    budget: ByteBudget,
}

struct PublishHandle {
    settings: Arc<Settings>,
    budget: ByteBudget,
    stop: CancellationToken,
    one_attempt: Semaphore,
}

struct BrokerSession(Arc<PublishHandle>);

fn mqtt(endpoint: SocketAddr, id: String) -> NorthwardResult<(AsyncClient, EventLoop)> {
    let mut options = MqttOptions::new(id, (endpoint.ip().to_string(), endpoint.port()));
    options.set_clean_session(true);
    options.set_keep_alive(8);
    options.set_max_packet_size(512, MAX_PAYLOAD_BYTES + 256);
    options
        .try_set_inflight(1)
        .map_err(|error| NorthwardError::ConfigurationError {
            message: error.to_string(),
        })?;
    AsyncClient::builder(options)
        .capacity(1)
        .try_build()
        .map_err(|error| NorthwardError::ConfigurationError {
            message: error.to_string(),
        })
}

#[async_trait::async_trait]
impl Connector for Publisher {
    type InitContext = NorthwardInitContext;
    type Handle = PublishHandle;
    type Session = BrokerSession;

    async fn new(context: Self::InitContext) -> NorthwardResult<Self> {
        let settings = context.config.downcast_arc::<Settings>().map_err(|_| {
            NorthwardError::ConfigurationError {
                message: "Unexpected MQTT settings type".into(),
            }
        })?;
        Ok(Self {
            settings,
            budget: context.allocation_budget,
        })
    }

    fn classify_error(&self, _: FailurePhase, failure: &NorthwardError) -> FailureKind {
        match failure {
            NorthwardError::ConfigurationError { .. } => FailureKind::Fatal,
            _ => FailureKind::Retryable,
        }
    }

    async fn connect(&self, context: SessionContext) -> NorthwardResult<BrokerSession> {
        Ok(BrokerSession(Arc::new(PublishHandle {
            settings: Arc::clone(&self.settings),
            budget: self.budget.clone(),
            stop: context.cancel,
            one_attempt: Semaphore::new(1),
        })))
    }
}

#[async_trait::async_trait]
impl Session for BrokerSession {
    type Handle = PublishHandle;
    type Error = NorthwardError;

    fn handle(&self) -> &Arc<PublishHandle> {
        &self.0
    }

    async fn init(&mut self, context: &SessionContext) -> NorthwardResult<()> {
        let (_client, mut events) = mqtt(
            self.0.settings.endpoint,
            format!("phase01-probe-{}", context.attempt),
        )?;
        loop {
            if let Event::Incoming(Packet::ConnAck(ack)) =
                events
                    .poll()
                    .await
                    .map_err(|error| NorthwardError::RuntimeError {
                        reason: error.to_string(),
                    })?
            {
                return if ack.code == ConnectReturnCode::Success {
                    Ok(())
                } else {
                    Err(NorthwardError::NotConnected)
                };
            }
        }
    }

    async fn run(&mut self, context: SessionContext) -> NorthwardResult<RunOutcome> {
        context.cancel.cancelled().await;
        Ok(RunOutcome::Disconnected)
    }

    async fn shutdown(&mut self) -> NorthwardResult<()> {
        self.0.stop.cancel();
        let _lease = self
            .0
            .one_attempt
            .acquire()
            .await
            .map_err(|_| NorthwardError::NotConnected)?;
        Ok(())
    }
}

#[async_trait::async_trait]
impl NorthwardHandle for PublishHandle {
    async fn submit_delivery(&self, request: DeliveryRequest) -> NorthwardResult<DeliveryTicket> {
        let (ticket, completion) = DeliveryTicket::pair(request.delivery_id);
        let run = timeout_at(request.deadline.into(), self.publish(request));
        let outcome = tokio::select! {
            biased;
            _ = self.stop.cancelled() => Err(DeliveryError::Disconnected),
            result = run => result.unwrap_or(Err(DeliveryError::TimedOut)),
        };
        completion.complete(outcome);
        Ok(ticket)
    }
}

impl PublishHandle {
    async fn publish(
        &self,
        request: DeliveryRequest,
    ) -> Result<DeliveryConfirmation, DeliveryError> {
        let _attempt = self
            .one_attempt
            .try_acquire()
            .map_err(|_| DeliveryError::Transient("One MQTT attempt is already active".into()))?;
        let length = request
            .validate_json_budget()
            .map_err(|error| DeliveryError::PayloadRejected(error.to_string()))?;
        if length > MAX_PAYLOAD_BYTES {
            return Err(DeliveryError::PayloadRejected(
                "MQTT fixture limit exceeded".into(),
            ));
        }
        let _admission = self
            .budget
            .reserve(length)
            .ok_or(DeliveryError::ReceivingCapacity {
                kind: StdErrorKind::OutOfMemory,
            })?;
        let mut body = Vec::new();
        body.try_reserve_exact(length)
            .map_err(|_| DeliveryError::ReceivingCapacity {
                kind: StdErrorKind::OutOfMemory,
            })?;
        serde_json::to_writer(&mut body, request.data.as_ref())
            .map_err(|error| DeliveryError::PayloadRejected(error.to_string()))?;
        let (client, mut events) = mqtt(
            self.settings.endpoint,
            format!("phase01-{}", request.delivery_id),
        )
        .map_err(|error| DeliveryError::ConfigurationRejected(error.to_string()))?;
        client
            .publish(
                self.settings.topic.as_str(),
                body,
                PublishOptions::at_least_once(),
            )
            .await
            .map_err(|error| DeliveryError::Transient(error.to_string()))?;
        let mut sent = None;
        loop {
            match events
                .poll()
                .await
                .map_err(|error| DeliveryError::Transient(error.to_string()))?
            {
                Event::Outgoing(Outgoing::Publish(id)) => sent = Some(id),
                Event::Incoming(Packet::PubAck(ack)) if sent == Some(ack.pkid) => {
                    return Ok(DeliveryConfirmation::BrokerAcknowledged);
                }
                _ => {}
            }
        }
    }
}

fn metadata() -> PluginConfigSchemas {
    [("endpoint", "Broker address"), ("topic", "Publish topic")]
        .into_iter()
        .map(|(path, label)| {
            Node::Field(Box::new(Field {
                path: path.into(),
                label: ng_gateway_sdk::ui_text!(label),
                data_type: UiDataType::String,
                default_value: None,
                order: None,
                ui: None,
                rules: Some(Rules {
                    required: Some(RuleValue::Value(true)),
                    ..Rules::default()
                }),
                when: None,
            }))
        })
        .collect()
}

ng_gateway_sdk::ng_plugin_factory!(
    name = "Independent MQTT Consumer",
    description = "Publishes received SDK batches and waits for their broker acknowledgement",
    plugin_type = "phase01-reference-mqtt",
    component = Publisher,
    metadata_fn = metadata,
    model_convert = Configuration,
    channel_capacity = 1
);
