//! One bounded bootstrap exchange with tracked readiness and actual work retirement.

use super::{
    store::CredentialStore, ProvisionCredentials, ProvisionMethod, ProvisionRequest,
    ProvisionResponse,
};
use crate::{
    config::ThingsBoardPluginConfig,
    incoming::MessageInput,
    io_capacity::IoCapacity,
    mqtt::poll_error,
    payload,
    protocol_store::live::checkpoint_error,
    tls_transport::{Preparation, PreparedTransport, TransportPurpose},
    topics::Topics,
};
use bytes::Bytes;
use ng_gateway_runtime::{admission::ByteBudget, allocation::BackingOwner};
use ng_gateway_sdk::{
    error::{NorthwardError, NorthwardResult},
    mqtt::router::MessageContext,
};
use rumqttc::{
    AsyncClient, Event, EventLoop, MqttOptions, Packet, PublishOptions, PublishResult, QoS,
    SubscribeFilter,
};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// Declaration order destroys both native roots before framed work capacity.
pub(crate) struct ProvisionAttempt {
    client: Option<AsyncClient>,
    events: Option<EventLoop>,
    config: Arc<ThingsBoardPluginConfig>,
    original: ByteBudget,
    preparation: Arc<Preparation>,
    io: Option<IoCapacity>,
}

impl ProvisionAttempt {
    pub(crate) fn new(
        config: Arc<ThingsBoardPluginConfig>,
        original: ByteBudget,
        preparation: Arc<Preparation>,
        transport: &Arc<PreparedTransport>,
    ) -> NorthwardResult<Self> {
        let mut options = MqttOptions::new("provision", (config.host(), config.port()));
        options.set_keep_alive(30);
        options.set_clean_session(true);
        // ThingsBoard's bootstrap principal is the username, not the client id.
        options.set_credentials("provision", "");
        options
            .try_set_inflight(1)
            .map_err(|_| NorthwardError::ConfigurationError {
                message: "invalid provision native window".into(),
            })?;
        transport.apply(&mut options, TransportPurpose::Provision);
        let io = IoCapacity::admit(&original, &config.communication, &mut options)?;
        let (client, events) = AsyncClient::builder(options)
            .capacity(2)
            .try_build()
            .map_err(mqtt_error)?;
        Ok(Self {
            client: Some(client),
            events: Some(events),
            config,
            original,
            preparation,
            io: Some(io),
        })
    }

    pub(crate) async fn run(
        mut self,
        cancel: &CancellationToken,
        request: &ProvisionRequest,
        local: Option<&Arc<PreparedTransport>>,
        store: &CredentialStore<'_>,
    ) -> NorthwardResult<BackingOwner<ProvisionCredentials, MessageContext>> {
        request.validate()?;
        if request.credentials_type == ProvisionMethod::X509Certificate
            && (request.hash.is_none() || local.is_none())
        {
            return Err(NorthwardError::ConfigurationError {
                message: "X.509 provision request requires a local certificate and key".into(),
            });
        }
        let payload = payload::encode(
            &self.original,
            self.config.communication.max_payload_bytes,
            request,
        )?;
        let result = self.exchange(cancel, payload, store).await;
        self.client = None;
        self.events = None;
        let drained = self.preparation.drain().await;
        self.io = None;
        drained.map_err(checkpoint_error)?;
        let response = result?;
        let context = response.retained().clone();
        let credentials = response
            .consume(|response| async move {
                if response.credentials_type.as_ref() != Some(&request.credentials_type) {
                    return Err(NorthwardError::ProvisionFailed {
                        platform: "thingsboard".into(),
                        reason: "provision response credential type does not match the request"
                            .into(),
                    });
                }
                let credentials = response.extract_credentials()?;
                credentials.validate_for(&request.credentials_type)?;
                if let ProvisionCredentials::X509Certificate { certificate } = &credentials {
                    local
                        .ok_or_else(|| NorthwardError::ConfigurationError {
                            message: "local X.509 identity is required".into(),
                        })?
                        .verify_certificate(certificate)
                        .map_err(checkpoint_error)?;
                }
                Ok(credentials)
            })
            .await?;
        Ok(BackingOwner::new(credentials, context))
    }

    async fn exchange(
        &mut self,
        cancel: &CancellationToken,
        payload: Bytes,
        store: &CredentialStore<'_>,
    ) -> NorthwardResult<BackingOwner<ProvisionResponse, MessageContext>> {
        let client = self.client.as_ref().ok_or(NorthwardError::NotConnected)?;
        let events = self.events.as_mut().ok_or(NorthwardError::NotConnected)?;
        loop {
            tokio::select! {
                _=cancel.cancelled()=>return Err(NorthwardError::NotConnected),
                event=events.poll()=>if matches!(event.map_err(poll_error)?,Event::Incoming(Packet::ConnAck(_))) {break;}
            }
        }
        let subscribed = client
            .try_subscribe_many_tracked([SubscribeFilter::new(
                Topics::device_provision_response(),
                QoS::AtLeastOnce,
            )])
            .map_err(mqtt_error)?;
        let subscribed = subscribed.wait_completion_async();
        tokio::pin!(subscribed);
        loop {
            tokio::select! {
                _=cancel.cancelled()=>return Err(NorthwardError::NotConnected),
                result=&mut subscribed=>{result.map_err(mqtt_error)?;break;},
                event=events.poll()=>{if matches!(event.map_err(poll_error)?,Event::Incoming(Packet::Publish(_))) {return Err(NorthwardError::InvalidMessageFormat {reason:"unsolicited provision response before request".into()});}}
            }
        }
        store.begin().await?;
        let published = client
            .try_publish_tracked(
                Topics::device_provision_request(),
                payload,
                PublishOptions::new(QoS::AtLeastOnce),
            )
            .map_err(mqtt_error)?;
        let published = published.wait_async();
        tokio::pin!(published);
        let mut acknowledged = false;
        let mut response = None;
        loop {
            if acknowledged {
                if let Some(response) = response.take() {
                    return Ok(response);
                }
            }
            tokio::select! {
                _=cancel.cancelled()=>return Err(NorthwardError::NotConnected),
                result=&mut published,if !acknowledged=>{
                    if !matches!(result.map_err(mqtt_error)?,PublishResult::Qos1(_)) {return Err(NorthwardError::RuntimeError {reason:"invalid provision publish confirmation".into()});}
                    acknowledged=true;
                },
                event=events.poll()=>{
                    if let Event::Incoming(Packet::Publish(message))=event.map_err(poll_error)? {
                        if message.topic!=Topics::device_provision_response() {return Err(NorthwardError::InvalidMessageFormat {reason:"unexpected provision response topic".into()});}
                        if response.is_some() {return Err(NorthwardError::InvalidMessageFormat {reason:"duplicate provision response".into()});}
                        let topic=std::str::from_utf8(&message.topic).map_err(|_|NorthwardError::InvalidMessageFormat {reason:"invalid provision topic encoding".into()})?;
                        let context=MessageInput::reserve(&self.original,topic,&message.payload,self.config.communication.max_incoming_packet_bytes)?;
                        let parsed=serde_json::from_slice::<ProvisionResponse>(&message.payload).map_err(|_|NorthwardError::DeserializationError {reason:"invalid provision response JSON".into()})?;
                        response=Some(BackingOwner::new(parsed,context));
                    }
                }
            }
        }
    }
}

fn mqtt_error(error: impl std::fmt::Display) -> NorthwardError {
    NorthwardError::MqttError {
        reason: error.to_string(),
    }
}
