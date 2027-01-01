//! Kafka supervised session implementation.
//!
//! This module contains the per-attempt session lifecycle driven by the SDK supervisor:
//! The producer is already created by its native owner at connect. The session
//! drives that owner and the optional downlink consumer through shutdown.

use super::{
    config::{KafkaConnectionConfig, KafkaSaslMechanism, KafkaSecurityProtocol},
    consumer::{ConsumerOwner, ConsumerPlan},
    handle::KafkaHandle,
    producer::ProducerOwner,
};
use crate::config::{KafkaSaslConfig, KafkaTlsConfig};
use async_trait::async_trait;
use ng_gateway_runtime::admission::ByteBudget;
use ng_gateway_sdk::{
    error::NorthwardError,
    northward::event_ingress::NorthwardEventSender,
    supervision::protocol::{RunOutcome, Session, SessionContext},
};

use rdkafka::ClientConfig;
use std::{sync::Arc, time::Duration};
use tokio_util::sync::CancellationToken;

/// Kafka supervised session for a single attempt.
pub struct KafkaSession {
    handle: Arc<KafkaHandle>,
    producer: Option<ProducerOwner>,
    consumer_owner: Option<ConsumerOwner>,
    original: ByteBudget,
    attempt_cancel: CancellationToken,
    shutdown_error: Option<String>,
    conn: KafkaConnectionConfig,
    downlink: Option<ConsumerPlan>,
    events_tx: NorthwardEventSender,
    app_id: i32,
}

/// Construction arguments for [`KafkaSession`].
///
/// This is intentionally a single struct to keep call sites readable while
/// satisfying `clippy::too_many_arguments` when building attempt-scoped sessions.
pub(super) struct KafkaSessionArgs {
    /// Shared handle published to the SDK supervisor.
    pub handle: Arc<KafkaHandle>,
    /// Native producer and its join permission.
    pub producer: ProducerOwner,
    /// Same original authority handed to the data-plane handle at connect.
    pub cancel: CancellationToken,
    /// Connection config snapshot for this attempt.
    pub conn: KafkaConnectionConfig,
    /// Optional pre-built downlink routing table.
    pub downlink: Option<ConsumerPlan>,
    /// Ingress for decoded downlink events and durable control receipts.
    pub events_tx: NorthwardEventSender,
    /// Original host domain used by the native consumer owner.
    pub original: ByteBudget,
    /// Owning application id (used for logging / identifiers).
    pub app_id: i32,
}

impl KafkaSession {
    /// Create a new attempt-scoped [`KafkaSession`].
    pub(super) fn new(args: KafkaSessionArgs) -> Self {
        Self {
            handle: args.handle,
            producer: Some(args.producer),
            consumer_owner: None,
            original: args.original,
            attempt_cancel: args.cancel,
            shutdown_error: None,
            conn: args.conn,
            downlink: args.downlink,
            events_tx: args.events_tx,
            app_id: args.app_id,
        }
    }
}

#[async_trait]
impl Session for KafkaSession {
    type Handle = KafkaHandle;
    type Error = NorthwardError;

    fn handle(&self) -> &Arc<Self::Handle> {
        &self.handle
    }

    async fn init(&mut self, ctx: &SessionContext) -> Result<(), Self::Error> {
        self.attempt_cancel = ctx.cancel.clone();
        if let Some(plan) = self.downlink.take() {
            let deadline = Duration::from_millis(plan.limits.assignment_ms as u64);
            let consumer = ConsumerOwner::start(
                &self.original,
                self.app_id,
                self.conn.clone(),
                plan,
                self.events_tx.clone(),
                ctx.cancel.child_token(),
            )
            .await?;
            let owner = self.consumer_owner.insert(consumer);
            let producer = self.producer.as_mut().ok_or(NorthwardError::NotConnected)?;
            tokio::select! {
                biased;
                _ = ctx.cancel.cancelled() => return Err(NorthwardError::NotConnected),
                outcome = producer.finished() => {
                    outcome?;
                    return Err(NorthwardError::NotConnected);
                }
                ready = owner.wait_ready(deadline) => ready?,
            }
        }
        Ok(())
    }

    async fn run(&mut self, ctx: SessionContext) -> Result<RunOutcome, Self::Error> {
        let producer = self.producer.as_mut().ok_or(NorthwardError::NotConnected)?;
        let result = if let Some(consumer) = self.consumer_owner.as_mut() {
            tokio::select! {
                _ = ctx.cancel.cancelled() => return Ok(RunOutcome::Disconnected),
                result = producer.finished() => result,
                result = consumer.finished() => result,
            }
        } else {
            tokio::select! {
                _ = ctx.cancel.cancelled() => return Ok(RunOutcome::Disconnected),
                result = producer.finished() => result,
            }
        };
        result?;
        Ok(RunOutcome::ReconnectRequested(Arc::from(
            "kafka native peer exited",
        )))
    }

    async fn shutdown(&mut self) -> Result<(), Self::Error> {
        self.attempt_cancel.cancel();
        if let Some(producer) = self.producer.as_mut() {
            if let Err(error) = producer.shutdown().await {
                self.shutdown_error.get_or_insert_with(|| error.to_string());
            }
            self.producer = None;
        }
        if let Some(consumer) = self.consumer_owner.as_mut() {
            if let Err(error) = consumer.shutdown().await {
                self.shutdown_error.get_or_insert_with(|| error.to_string());
            }
            self.consumer_owner = None;
        }
        match &self.shutdown_error {
            Some(reason) => Err(NorthwardError::ShutdownIncomplete {
                reason: reason.clone(),
            }),
            None => Ok(()),
        }
    }
}

/// Build shared connection and security options for Kafka native clients.
pub(super) fn build_client_config_base(app_id: i32, conn: &KafkaConnectionConfig) -> ClientConfig {
    let mut cfg = ClientConfig::new();
    cfg.set("bootstrap.servers", conn.bootstrap_servers.as_str());

    let client_id = conn
        .client_id
        .clone()
        .unwrap_or(format!("ng-gateway-app-{}", app_id));
    cfg.set("client.id", client_id.as_str());

    match conn.security.protocol {
        KafkaSecurityProtocol::Plaintext => {
            cfg.set("security.protocol", "PLAINTEXT");
        }
        KafkaSecurityProtocol::Ssl => {
            cfg.set("security.protocol", "SSL");
            if let Some(tls) = conn.security.tls.as_ref() {
                apply_tls_config(&mut cfg, tls);
            }
        }
        KafkaSecurityProtocol::SaslPlaintext => {
            cfg.set("security.protocol", "SASL_PLAINTEXT");
            if let Some(sasl) = conn.security.sasl.as_ref() {
                apply_sasl_config(&mut cfg, sasl);
            }
        }
        KafkaSecurityProtocol::SaslSsl => {
            cfg.set("security.protocol", "SASL_SSL");
            if let Some(tls) = conn.security.tls.as_ref() {
                apply_tls_config(&mut cfg, tls);
            }
            if let Some(sasl) = conn.security.sasl.as_ref() {
                apply_sasl_config(&mut cfg, sasl);
            }
        }
    }

    cfg
}

fn apply_tls_config(cfg: &mut ClientConfig, tls: &KafkaTlsConfig) {
    if let Some(v) = tls.ca_location.as_deref() {
        cfg.set("ssl.ca.location", v);
    }
    if let Some(v) = tls.certificate_location.as_deref() {
        cfg.set("ssl.certificate.location", v);
    }
    if let Some(v) = tls.key_location.as_deref() {
        cfg.set("ssl.key.location", v);
    }
    if let Some(v) = tls.key_password.as_deref() {
        cfg.set("ssl.key.password", v);
    }
    if let Some(v) = tls.endpoint_identification_algorithm.as_deref() {
        cfg.set("ssl.endpoint.identification.algorithm", v);
    }
}

fn apply_sasl_config(cfg: &mut ClientConfig, sasl: &KafkaSaslConfig) {
    let mechanism = match sasl.mechanism {
        KafkaSaslMechanism::Plain => "PLAIN",
        KafkaSaslMechanism::ScramSha256 => "SCRAM-SHA-256",
        KafkaSaslMechanism::ScramSha512 => "SCRAM-SHA-512",
    };
    cfg.set("sasl.mechanisms", mechanism);
    cfg.set("sasl.username", sasl.username.as_str());
    cfg.set("sasl.password", sasl.password.as_str());
}
