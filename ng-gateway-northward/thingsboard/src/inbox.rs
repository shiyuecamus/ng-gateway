//! A connection owns all MQTT confirmations. Handlers may complete out of
//! order, but only the completed ingress prefix can submit PUBACK or PUBREC.
//! The broker retains any unacknowledged work across connection failures.

use super::{config::CommunicationConfig, topics::Topics};
use futures::{future::BoxFuture, stream::FuturesOrdered, FutureExt, StreamExt};
use ng_gateway_models::broker::BrokerPosition;
use ng_gateway_sdk::{
    allocation::BackingOwner,
    error::{NorthwardError, NorthwardResult},
    mqtt::router::{MessageContext, MessageRouter},
};
use rumqttc::{AsyncClient, ClientError, ManualAck, MqttOptions, Publish, QoS};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    future,
    num::NonZeroU16,
    str,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::time;

struct Outstanding {
    digest: [u8; 32],
    // The packet map and handler share the originally charged data owner.
    _owner: MessageContext,
}

pub(super) struct Inbox {
    client_id: String,
    persistent: bool,
    maximum: usize,
    registration_ms: u64,
    active: HashMap<u16, Outstanding>,
    handlers: FuturesOrdered<BoxFuture<'static, NorthwardResult<Option<ManualAck>>>>,
    ack: Option<ManualAck>,
}

impl Inbox {
    pub(super) fn new(options: &MqttOptions, config: &CommunicationConfig) -> Self {
        Self {
            client_id: options.client_id(),
            persistent: !options.clean_session() && !config.clean_session,
            maximum: config.outbound_queue_capacity,
            registration_ms: config.control_registration_timeout_ms,
            active: HashMap::new(),
            handlers: FuturesOrdered::new(),
            ack: None,
        }
    }

    pub(super) fn receive(
        &mut self,
        client: &AsyncClient,
        router: &Arc<MessageRouter>,
        message: BackingOwner<Publish, MessageContext>,
    ) -> NorthwardResult<()> {
        let control = message.topic.as_ref() == Topics::GATEWAY_RPC.as_bytes();
        if control && (!self.persistent || message.qos != QoS::AtLeastOnce || message.pkid == 0) {
            return Err(NorthwardError::InvalidMessageFormat {
                reason: "sub-device RPC requires a persistent QoS 1 delivery".into(),
            });
        }
        let mut context = message.retained().clone();
        let ack = client.prepare_ack(&message);
        if ack.is_some() {
            let pkid = NonZeroU16::new(message.pkid).ok_or_else(|| {
                NorthwardError::InvalidMessageFormat {
                    reason: "zero MQTT packet identifier".into(),
                }
            })?;
            let mut hash = Sha256::new();
            hash.update([message.qos as u8, u8::from(message.retain)]);
            hash.update((message.topic.len() as u64).to_be_bytes());
            hash.update(&message.topic);
            hash.update(&message.payload);
            let digest = hash.finalize().into();
            if let Some(previous) = self.active.get(&message.pkid) {
                if !message.dup || previous.digest != digest {
                    return Err(NorthwardError::InvalidMessageFormat {
                        reason: "unacknowledged MQTT packet identifier was reused".into(),
                    });
                }
                return Ok(());
            }
            if self.active.len() >= self.maximum {
                return Err(NorthwardError::QueueFull);
            }
            if control {
                context
                    .receiving
                    .grow(self.client_id.len() + Topics::GATEWAY_RPC.len())
                    .map_err(|err| NorthwardError::MemoryAdmission { kind: err.kind() })?;
                context.position = Some(BrokerPosition::ThingsBoard {
                    session: self.client_id.clone(),
                    topic: Topics::GATEWAY_RPC.into(),
                    packet_id: pkid,
                });
                context.retained = message.retain;
            }
            self.active.insert(
                message.pkid,
                Outstanding {
                    digest,
                    _owner: message.retained().clone(),
                },
            );
        }
        if self.handlers.len() >= self.maximum {
            return Err(NorthwardError::QueueFull);
        }
        let router = Arc::clone(router);
        let timeout_ms = self.registration_ms;
        let deadline = context.received_at + Duration::from_millis(timeout_ms);
        self.handlers.push_back(
            async move {
                let task = message.consume(move |message| async move {
                    let topic = str::from_utf8(&message.topic).map_err(|_| {
                        NorthwardError::InvalidMessageFormat {
                            reason: "non-UTF8 MQTT topic".into(),
                        }
                    })?;
                    router.route_message(context, topic, &message.payload).await
                });
                if Instant::now() >= deadline {
                    return Err(NorthwardError::Timeout {
                        timeout_ms,
                        operation: "MQTT admission".into(),
                    });
                }
                time::timeout_at(deadline.into(), task)
                    .await
                    .map_err(|_| NorthwardError::Timeout {
                        timeout_ms,
                        operation: "MQTT admission".into(),
                    })??;
                Ok(ack)
            }
            .boxed(),
        );
        Ok(())
    }

    /// Retain the original acknowledgement while the bounded client queue is
    /// full. The event loop runs on this same task and must continue polling.
    pub(super) fn flush(&mut self, client: &AsyncClient) -> NorthwardResult<()> {
        if let Some(ack) = self.ack.as_ref() {
            match client.try_manual_ack(ack.clone()) {
                Ok(()) => self.ack = None,
                Err(ClientError::RequestChannelFull(_)) => {}
                Err(error) => {
                    return Err(NorthwardError::MqttError {
                        reason: error.to_string(),
                    })
                }
            }
        }
        Ok(())
    }

    pub(super) async fn completed(&mut self) -> NorthwardResult<()> {
        if self.ack.is_some() || self.handlers.is_empty() {
            return future::pending().await;
        }
        if let Some(ack) = self.handlers.next().await {
            self.ack = ack?;
        }
        Ok(())
    }

    /// The native event confirms it consumed the packet ID. Subsequent
    /// replays are adjudicated against the durable business identity.
    pub(super) fn acknowledged(&mut self, pkid: u16) {
        self.active.remove(&pkid);
    }
}
