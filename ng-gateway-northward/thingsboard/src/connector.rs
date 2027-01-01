//! ThingsBoard supervised connector implementation.
//!
//! This module provides the final-form integration for ThingsBoard:
//! - `ThingsBoardConnector`: implements SDK `Connector` and is constructed via `ThingsBoardConnector::new(ctx)`.
//! - `connect()`: performs credential loading/provisioning and creates an MQTT client + event loop.

use super::{
    config::{ConnectionConfig, ProvisionMethod, PublishLimits, ThingsBoardPluginConfig},
    handle::ThingsBoardHandle,
    handlers::{
        handle_device_rpc_request, handle_gateway_device_attributes, handle_gateway_rpc,
        handle_sub_device_attributes,
    },
    identity::ClientIdentities,
    incoming::MessageInput,
    mqtt::connect_mqtt_client,
    protocol_store::live::checkpoint_error,
    provision::{
        attempt::ProvisionAttempt,
        store::{unknown, CredentialStore},
        ProvisionCredentials, ProvisionRequest,
    },
    session::ThingsBoardSession,
    tls_transport::{Preparation, PreparedTransport},
    topics::Topics,
};
use crate::readback;
use bytes::Bytes;
use ng_gateway_sdk::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{BackingOwner, Shared},
    capability::{Context, Definition, Reply},
    delivery::readback::{Request, Sink},
    error::{NorthwardError, NorthwardResult},
    installation::InstallationRoot,
    mqtt::router::{MessageContext, MessageRouter},
    northward::{
        event_ingress::NorthwardEventSender, extension::ExtensionStore, NorthwardInitContext,
    },
    supervision::{
        protocol::{Connector, Session, SessionContext},
        state::{FailureKind, FailurePhase},
    },
};
use uuid::Uuid;

use std::{
    future,
    io::ErrorKind as StdErrorKind,
    sync::{atomic::AtomicBool, Arc},
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, Mutex},
    time,
};
use tracing::{info, warn};

/// ThingsBoard supervised connector (constructed from init context, no I/O).
#[derive(Clone)]
pub struct ThingsBoardConnector {
    installation_root: InstallationRoot,
    config: Arc<ThingsBoardPluginConfig>,
    /// Original host domain shared through every session and encoded native owner.
    allocation_budget: ByteBudget,
    extension_store: Arc<dyn ExtensionStore>,
    app_id: i32,
    app_name: String,
    events_tx: NorthwardEventSender,
    router: Arc<MessageRouter>,
    identities: Arc<ClientIdentities>,
    credentials_gate: Arc<Mutex<()>>,
    registration_uncertain: Arc<AtomicBool>,
}

impl ThingsBoardConnector {
    /// Create the connector from init context (no I/O).
    pub fn from_init(ctx: NorthwardInitContext) -> NorthwardResult<Self> {
        let config = ctx
            .config
            .downcast_arc::<ThingsBoardPluginConfig>()
            .map_err(|_| NorthwardError::ConfigurationError {
                message: "Failed to downcast to ThingsBoardPluginConfig".to_string(),
            })?;

        config.validate()?;
        if ctx.app_name.is_empty() || ctx.app_name.len() > 256 {
            return Err(NorthwardError::ConfigurationError {
                message: "ThingsBoard device name must contain1..256 UTF-8 bytes".into(),
            });
        }
        Ok(Self {
            installation_root: ctx.installation_root,
            config,
            allocation_budget: ctx.allocation_budget,
            extension_store: ctx.extension_store,
            app_id: ctx.app_id,
            app_name: ctx.app_name,
            events_tx: ctx.events_tx,
            router: Arc::new(MessageRouter::default()),
            identities: Arc::new(ClientIdentities::default()),
            credentials_gate: Arc::new(Mutex::new(())),
            registration_uncertain: Arc::new(AtomicBool::new(false)),
        })
    }

    async fn setup_routes(&self) -> NorthwardResult<()> {
        self.router
            .register(
                &Topics::gateway_attributes(),
                Arc::new(move |context, topic, payload| {
                    let input = MessageInput::new(context, topic, payload);
                    Box::pin(async move { handle_sub_device_attributes(input?).await })
                }),
            )
            .await;
        self.router
            .register(
                &Topics::device_attributes(),
                Arc::new(move |context, topic, payload| {
                    let input = MessageInput::new(context, topic, payload);
                    Box::pin(async move { handle_gateway_device_attributes(input?).await })
                }),
            )
            .await;
        let events = self.events_tx.clone();
        self.router
            .register(
                &Topics::device_rpc_request_sub(),
                Arc::new(move |context, topic, payload| {
                    let input = MessageInput::new(context, topic, payload);
                    let events = events.clone();
                    Box::pin(async move { handle_device_rpc_request(input?, &events).await })
                }),
            )
            .await;
        let events = self.events_tx.clone();
        self.router
            .register(
                Topics::GATEWAY_RPC,
                Arc::new(move |context, topic, payload| {
                    let input = MessageInput::new(context, topic, payload);
                    let events = events.clone();
                    Box::pin(async move { handle_gateway_rpc(input?, &events).await })
                }),
            )
            .await;
        Ok(())
    }

    async fn obtain_credentials(
        &self,
        ctx: &SessionContext,
        transport: &Arc<PreparedTransport>,
        preparation: &Arc<Preparation>,
    ) -> NorthwardResult<BackingOwner<ProvisionCredentials, Shared<DataLease>>> {
        let bytes = match &self.config.connection {
            ConnectionConfig::UsernamePassword {
                username, password, ..
            } => username.len().checked_add(password.len()),
            ConnectionConfig::Token { access_token, .. } => Some(access_token.len()),
            ConnectionConfig::Provision { .. } => self
                .config
                .communication
                .max_incoming_packet_bytes
                .checked_add(1024),
            _ => Some(0),
        }
        .and_then(|bytes| bytes.checked_mul(8))
        .ok_or(NorthwardError::MemoryAdmission {
            kind: StdErrorKind::OutOfMemory,
        })?;
        let receiving = Shared::try_new(&self.allocation_budget, || {
            DataLease::from(ByteLease::new(self.allocation_budget.clone()))
        })
        .map_err(checkpoint_error)?;
        receiving.grow(bytes).map_err(checkpoint_error)?;
        let direct = match &self.config.connection {
            ConnectionConfig::None { .. } | ConnectionConfig::X509Certificate { .. } => {
                Some(ProvisionCredentials::None)
            }
            ConnectionConfig::UsernamePassword {
                username, password, ..
            } => Some(ProvisionCredentials::MqttBasic {
                client_id: String::new(),
                username: username.clone(),
                password: password.clone(),
            }),
            ConnectionConfig::Token { access_token, .. } => {
                Some(ProvisionCredentials::AccessToken {
                    token: access_token.clone(),
                })
            }
            ConnectionConfig::Provision { .. } => None,
        };
        if let Some(credentials) = direct {
            return Ok(BackingOwner::new(credentials, receiving));
        }
        let store = CredentialStore::new(
            &self.config,
            &self.app_name,
            transport.fingerprint,
            &self.extension_store,
            &self.allocation_budget,
            &self.registration_uncertain,
        )?;
        if let Some(credentials) = store.load().await? {
            return Ok(BackingOwner::new(credentials, receiving));
        }
        let credentials = self
            .perform_provision(ctx, transport, preparation, &store)
            .await?;
        let receiving = credentials.retained().receiving.clone();
        let credentials = credentials
            .consume(|credentials| async {
                store.complete(&credentials).await?;
                Ok::<_, NorthwardError>(credentials)
            })
            .await?;
        Ok(BackingOwner::new(credentials, receiving))
    }

    async fn perform_provision(
        &self,
        ctx: &SessionContext,
        transport: &Arc<PreparedTransport>,
        preparation: &Arc<Preparation>,
        store: &CredentialStore<'_>,
    ) -> NorthwardResult<BackingOwner<ProvisionCredentials, MessageContext>> {
        let ConnectionConfig::Provision {
            provision_device_key: key,
            provision_device_secret: secret,
            provision_method: method,
            max_retries,
            retry_delay_ms,
            ..
        } = &self.config.connection
        else {
            return Err(NorthwardError::ConfigurationError {
                message: "provision configuration is required".into(),
            });
        };
        let hash = if *method == ProvisionMethod::X509Certificate {
            transport.public_certificate()
        } else {
            None
        };
        let request_bytes = self
            .app_name
            .len()
            .checked_add(key.len())
            .and_then(|bytes| bytes.checked_add(secret.len()))
            .and_then(|bytes| bytes.checked_add(hash.map_or(0, str::len)))
            .and_then(|bytes| bytes.checked_add(256))
            .and_then(|bytes| bytes.checked_mul(4))
            .ok_or(NorthwardError::MemoryAdmission {
                kind: StdErrorKind::OutOfMemory,
            })?;
        let _request_credit = self.allocation_budget.reserve(request_bytes).ok_or(
            NorthwardError::MemoryAdmission {
                kind: StdErrorKind::OutOfMemory,
            },
        )?;
        let mut request = ProvisionRequest::new(
            self.app_name.clone(),
            key.clone(),
            secret.clone(),
            method.clone(),
        );
        request.hash = hash.map(str::to_owned);
        // Supply complete locally generated Basic credentials; the confirmed
        // response still owns credentials returned by a pre-provisioned profile.
        if *method == ProvisionMethod::MqttBasic {
            request.client_id = Some(format!("ng{}", Uuid::new_v4().simple()));
            request.username = Some(Uuid::new_v4().simple().to_string());
            request.password = Some(format!(
                "{}{}",
                Uuid::new_v4().simple(),
                Uuid::new_v4().simple()
            ));
        }
        request.validate()?;
        let mut attempts = 0u32;
        loop {
            if ctx.cancel.is_cancelled() {
                return Err(NorthwardError::NotConnected);
            }
            attempts = attempts
                .checked_add(1)
                .ok_or_else(|| NorthwardError::ProvisionFailed {
                    platform: "thingsboard".into(),
                    reason: "provision attempt counter exhausted".into(),
                })?;
            if *max_retries != 0 && attempts > *max_retries {
                return Err(NorthwardError::ProvisionFailed {
                    platform: "thingsboard".into(),
                    reason: "maximum provision attempts reached".into(),
                });
            }
            let attempt = ProvisionAttempt::new(
                Arc::clone(&self.config),
                self.allocation_budget.clone(),
                Arc::clone(preparation),
                transport,
            )?;
            let result = attempt
                .run(
                    &ctx.cancel,
                    &request,
                    (*method == ProvisionMethod::X509Certificate).then_some(transport),
                    store,
                )
                .await;
            preparation.drain().await.map_err(checkpoint_error)?;
            match result {
                Ok(credentials) => return Ok(credentials),
                Err(_) if store.started() => return Err(unknown()),
                Err(
                    error @ (NorthwardError::ConfigurationError { .. }
                    | NorthwardError::DeserializationError { .. }
                    | NorthwardError::InvalidMessageFormat { .. }),
                ) => return Err(error),
                Err(error) => {
                    warn!(app_id=self.app_id,%error,"provision bootstrap failed before request admission")
                }
            }
            tokio::select! {_=ctx.cancel.cancelled()=>return Err(NorthwardError::NotConnected),_=time::sleep(Duration::from_millis(*retry_delay_ms))=>{}}
        }
    }
}
#[async_trait::async_trait]
impl Connector for ThingsBoardConnector {
    type InitContext = NorthwardInitContext;
    type Handle = ThingsBoardHandle;
    type Session = ThingsBoardSession;

    fn plugin_capabilities() -> &'static [Definition] {
        const REGISTRY: &[Definition] = &[Sink::ThingsBoard.definition()];
        REGISTRY
    }

    async fn invoke_capability(
        &self,
        id: &str,
        body: Bytes,
        context: Context,
    ) -> NorthwardResult<Reply> {
        if id != Sink::ThingsBoard.id() {
            return Err(NorthwardError::CapabilityNotSupported {
                capability_id: id.to_string(),
            });
        }
        context.check()?;
        let request = Request::decode(&body, Sink::ThingsBoard, self.app_id)?;
        let observed = readback::read(request, &context).await?;
        context.respond(&observed).map_err(Into::into)
    }

    async fn new(ctx: Self::InitContext) -> Result<Self, <Self::Session as Session>::Error>
    where
        Self: Sized,
    {
        let connector = Self::from_init(ctx)?;
        connector.setup_routes().await?;
        Ok(connector)
    }

    async fn connect(
        &self,
        ctx: SessionContext,
    ) -> Result<Self::Session, <Self::Session as Session>::Error> {
        info!(
            app_id = self.app_id,
            "ThingsBoard connect: obtaining scoped credentials"
        );
        let deadline = match &self.config.connection {
            ConnectionConfig::Provision { timeout_ms, .. } => Some((
                Instant::now() + Duration::from_millis(*timeout_ms),
                *timeout_ms,
            )),
            _ => None,
        };
        let expired = async {
            match deadline {
                Some((instant, _)) => time::sleep_until(instant.into()).await,
                None => future::pending().await,
            }
        };
        tokio::pin!(expired);
        let _serial = tokio::select! {
            _ = ctx.cancel.cancelled() => return Err(NorthwardError::NotConnected),
            _ = &mut expired => return Err(NorthwardError::Timeout {operation:"provision".into(),timeout_ms:deadline.map_or(0,|(_,millis)|millis)}),
            serial = self.credentials_gate.lock() => serial,
        };
        let preparation = self
            .identities
            .transport_owner(&self.allocation_budget)
            .await?;
        let establish = async {
            let transport = preparation
                .prepare(
                    self.config
                        .transport_input(true)?
                        .for_installation(&self.installation_root),
                )
                .await
                .map_err(checkpoint_error)?;
            let credentials = self
                .obtain_credentials(&ctx, &transport, &preparation)
                .await?;
            let identity = self
                .identities
                .resolve(
                    &self.allocation_budget,
                    &self.config.connection,
                    &credentials,
                    &self.extension_store,
                )
                .await?;
            let (client, event_loop) =
                connect_mqtt_client(&self.config, &credentials, &identity, &transport)?;
            let (outbound_tx, outbound) =
                mpsc::channel(PublishLimits::try_from(&self.config.communication)?.host_queue);
            Ok::<_, NorthwardError>(ThingsBoardSession {
                handle: Arc::new(ThingsBoardHandle::new(
                    Arc::clone(&self.config),
                    self.allocation_budget.clone(),
                    outbound_tx,
                )?),
                outbound,
                config: Arc::clone(&self.config),
                router: Arc::clone(&self.router),
                client: Some(client),
                event_loop: Some(event_loop),
                app_id: self.app_id,
                pre_ready: Default::default(),
                identity: Some(identity),
                io_capacity: None,
            })
        };
        let result = tokio::select! {
            _=ctx.cancel.cancelled()=>Err(NorthwardError::NotConnected),
            _=&mut expired=>Err(NorthwardError::Timeout {operation:"provision".into(),timeout_ms:deadline.map_or(0,|(_,millis)|millis)}),
            result=establish=>result,
        };
        preparation.drain().await.map_err(checkpoint_error)?;
        result
    }

    async fn shutdown(&self) -> NorthwardResult<()> {
        self.identities.shutdown().await
    }

    fn classify_error(
        &self,
        _phase: FailurePhase,
        err: &<Self::Session as Session>::Error,
    ) -> FailureKind {
        match err {
            NorthwardError::ShutdownIncomplete { .. } => FailureKind::ShutdownIncomplete,
            NorthwardError::ConfigurationError { .. } => FailureKind::Fatal,
            _ => FailureKind::Retryable,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ThingsBoardConnector;
    use crate::{
        config::{CommunicationConfig, ConnectionConfig, ProvisionMethod, ThingsBoardPluginConfig},
        identity::tests::MemoryStore,
    };
    use ng_gateway_sdk::{
        admission::ByteBudget,
        error::{NorthwardError, NorthwardResult},
        installation::InstallationRoot,
        northward::{
            extension::ExtensionStore,
            model::PointSnapshot,
            runtime_api::{NorthwardRuntimeApi, PointChanges, PointList, ScopeChanges},
            NorthwardInitContext, PluginConfig,
        },
        retry::RetryPolicy,
        supervision::{
            observer::NoopObserverFactory,
            protocol::Connector,
            r#loop::{SupervisorLoop, SupervisorParams},
            state::Phase,
        },
    };
    use serde_json::Value;

    use std::{
        env,
        error::Error,
        io::ErrorKind as StdErrorKind,
        sync::{atomic::Ordering, Arc},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, TcpStream},
        sync::{mpsc, oneshot},
        time::{timeout, Duration},
    };

    struct UnusedRuntime;
    impl NorthwardRuntimeApi for UnusedRuntime {
        fn get_point_meta(&self, _: i32) -> NorthwardResult<Option<PointSnapshot>> {
            panic!("constructor must not read runtime metadata")
        }
        fn get_point_meta_by_path(
            &self,
            _: &str,
            _: &str,
            _: &str,
        ) -> NorthwardResult<Option<PointSnapshot>> {
            panic!("constructor must not resolve runtime paths")
        }
        fn subscribe_point_changes(&self) -> NorthwardResult<PointChanges> {
            Err(NorthwardError::NotConnected)
        }
        fn list_point_meta(&self) -> NorthwardResult<PointList> {
            panic!("constructor must not enumerate runtime metadata")
        }
        fn subscribe_scope_changes(&self) -> NorthwardResult<ScopeChanges> {
            Err(NorthwardError::NotConnected)
        }
    }

    #[tokio::test]
    async fn local_topic_routes_are_ready_once_before_any_connect_or_runtime_access(
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        let (events, _receiver) = mpsc::channel(1);
        let context = {
            let allocation_budget = ByteBudget::try_new(64 * 1024 * 1024)?;
            NorthwardInitContext {
                installation_root: InstallationRoot::new(
                    &env::current_dir().expect("test launch directory"),
                    &allocation_budget,
                )
                .expect("admitted test installation root"),
                allocation_budget,
                extension_store: MemoryStore::shared(),
                app_id: 1,
                app_name: "constructor-fixture".into(),
                config: Arc::new(ThingsBoardPluginConfig {
                    connection: ConnectionConfig::None {
                        host: "unused.invalid".into(),
                        port: 1883,
                        client_id: None,
                    },
                    communication: CommunicationConfig::default(),
                }),
                events_tx: events.into(),
                runtime: Arc::new(UnusedRuntime),
                retry_policy: RetryPolicy::default(),
                observer_factory: Arc::new(NoopObserverFactory),
            }
        };
        let connector = <ThingsBoardConnector as Connector>::new(context).await?;
        assert_eq!(connector.router.route_count().await, 4);
        let cloned = connector.clone();
        assert!(Arc::ptr_eq(&connector.router, &cloned.router));
        assert_eq!(cloned.router.route_count().await, 4);
        Ok(())
    }

    async fn packet(stream: &mut TcpStream) -> Result<(u8, Vec<u8>), Box<dyn Error + Send + Sync>> {
        let kind = stream.read_u8().await?;
        let mut remaining = 0usize;
        let mut multiplier = 1usize;
        for _ in 0..4 {
            let byte = stream.read_u8().await?;
            remaining += usize::from(byte & 127) * multiplier;
            if byte & 128 == 0 {
                if remaining > 4096 {
                    return Err("oversized owned peer packet".into());
                }
                let mut body = vec![0; remaining];
                stream.read_exact(&mut body).await?;
                return Ok((kind, body));
            }
            multiplier *= 128;
        }
        Err("invalid owned peer header".into())
    }

    /// This owns only local peers, SDK supervision and in-memory extension storage.
    #[tokio::test]
    async fn supervisor_provisions_once_then_reuses_confirmed_credentials_and_joins_stop(
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        timeout(Duration::from_secs(15),async {
            let listener=TcpListener::bind("127.0.0.1:0").await?;let port=listener.local_addr()?.port();
            let peer=tokio::spawn(async move {
                for attempt in 0..2 {
                    if attempt==0 {
                        let (mut stream,_)=listener.accept().await?;
                        let (kind,body)=packet(&mut stream).await?;assert_eq!(kind>>4,1);assert_ne!(body[7]&0x80,0);
                        assert!(body.ends_with(b"\0\x09provision\0\0"),"bootstrap username and empty password");
                        stream.write_all(&[0x20,2,0,0]).await?;
                        let (kind,body)=packet(&mut stream).await?;assert_eq!(kind>>4,8);assert!(body.windows(b"/provision/response".len()).any(|part|part==b"/provision/response"));
                        stream.write_all(&[0x90,3,body[0],body[1],1]).await?;
                        let (kind,body)=packet(&mut stream).await?;assert_eq!(kind>>4,3);
                        let topic=usize::from(u16::from_be_bytes([body[0],body[1]]));
                        let request:Value=serde_json::from_slice(&body[4+topic..])?;assert_eq!(request["deviceName"],"supervisor-bootstrap");
                        stream.write_all(&[0x40,2,body[2+topic],body[3+topic]]).await?;
                        let payload=br#"{"status":"SUCCESS","credentialsType":"ACCESS_TOKEN","credentialsValue":"supervisor-token"}"#;
                        let topic=b"/provision/response";let remaining=2+topic.len()+payload.len();assert!(remaining<128);
                        let mut frame=vec![0x30,remaining as u8,0,topic.len() as u8];frame.extend_from_slice(topic);frame.extend_from_slice(payload);stream.write_all(&frame).await?;
                        let mut byte=[0;1];assert_eq!(stream.read(&mut byte).await?,0);
                    }
                    let (mut stream,_)=listener.accept().await?;
                    let (kind,body)=packet(&mut stream).await?;assert_eq!(kind>>4,1);
                    assert!(body.windows(b"supervisor-token".len()).any(|part|part==b"supervisor-token"),"normal attempt uses confirmed issued credential");
                    stream.write_all(&[0x20,2,0,0]).await?;
                    let (kind,body)=packet(&mut stream).await?;assert_eq!(kind>>4,8);
                    assert!(!body.windows(b"v1/gateway/rpc".len()).any(|part|part==b"v1/gateway/rpc"));
                    for topic in ["v1/gateway/attributes","v1/devices/me/rpc/request/+","v1/devices/me/attributes"] {assert!(body.windows(topic.len()).any(|part|part==topic.as_bytes()));}
                    stream.write_all(&[0x90,5,body[0],body[1],1,1,1]).await?;
                    let mut byte=[0;1];assert_eq!(stream.read(&mut byte).await?,0);
                }
                Ok::<(),Box<dyn Error+Send+Sync>>(())
            });
            let original=ByteBudget::try_new(64*1024*1024)?;let baseline=original.used_bytes();let store=MemoryStore::shared();
            let config=Arc::new(ThingsBoardPluginConfig {connection:ConnectionConfig::Provision {
                host:"127.0.0.1".into(),port,tls_port:port,timeout_ms:3000,max_retries:1,retry_delay_ms:0,
                provision_device_key:"local-key".into(),provision_device_secret:"local-secret".into(),provision_method:ProvisionMethod::AccessToken,cert_path:None,private_key_path:None,
            },communication:CommunicationConfig {clean_session:true,..CommunicationConfig::default()}});
            for _ in 0..2 {
                let (events,_receiver)=mpsc::channel(1);
                let connector=<ThingsBoardConnector as Connector>::new({ let allocation_budget=original.clone(); NorthwardInitContext { installation_root:InstallationRoot::new(&env::current_dir().expect("test launch directory"), &allocation_budget).expect("admitted test installation root"),
                    allocation_budget,extension_store:Arc::clone(&store),app_id:1,app_name:"supervisor-bootstrap".into(),config:Arc::clone(&config) as Arc<dyn PluginConfig>,
                    events_tx: events.into(),runtime:Arc::new(UnusedRuntime),retry_policy:RetryPolicy::default(),observer_factory:Arc::new(NoopObserverFactory),
                } }).await?;
                let (supervisor,mut state)=SupervisorLoop::new_noop(connector,SupervisorParams::default(),None);let supervisor=Arc::new(supervisor);let handle=Arc::clone(&supervisor).start();
                loop {let phase=state.borrow().phase;if phase==Phase::Connected {break;}assert_ne!(phase,Phase::Failed,"unexpected supervisor failure: {:?}",state.borrow());state.changed().await?;}
                let saved=store.get_raw("provision_credentials").await?.ok_or("missing confirmed credentials")?;
                assert_eq!(saved["state"],"complete");assert_eq!(saved["version"],1);assert_eq!(saved["credentials"]["type"],"access_token");assert_eq!(saved["credentials"]["token"],"supervisor-token");
                handle.stop().await?;assert!(supervisor.load_handle().is_none());drop(handle);drop(supervisor);
                assert_eq!(original.used_bytes(),baseline,"actual supervisor stop retires native roots and original work");
            }
            peer.await??;
            Ok::<(),Box<dyn Error+Send+Sync>>(())
        }).await??;
        Ok(())
    }

    #[tokio::test]
    async fn uncertain_marker_or_lost_response_never_replays_registration_after_recreation(
    ) -> Result<(), Box<dyn Error + Send + Sync>> {
        timeout(Duration::from_secs(15), async {
            for failure in 0..4 {
                let marker_unknown = failure == 1;
                let listener = TcpListener::bind("127.0.0.1:0").await?;
                let port = listener.local_addr()?.port();
                let concrete = Arc::new(MemoryStore::default());
                concrete
                    .unknown_after_commit
                    .store(marker_unknown, Ordering::Release);
                let copy = Arc::clone(&concrete);
                let store: Arc<dyn ExtensionStore> = copy;
                let (seen_tx, seen_rx) = oneshot::channel();
                let mut seen_rx = Some(seen_rx);
                let peer = tokio::spawn(async move {
                    let (mut stream, _) = listener.accept().await?;
                    assert_eq!(packet(&mut stream).await?.0 >> 4, 1);
                    stream.write_all(&[0x20, 2, 0, 0]).await?;
                    let (kind, body) = packet(&mut stream).await?;
                    assert_eq!(kind >> 4, 8);
                    stream.write_all(&[0x90, 3, body[0], body[1], 1]).await?;
                    if !marker_unknown {
                        let (kind, body) = packet(&mut stream).await?;
                        assert_eq!(kind >> 4, 3);
                        let topic = usize::from(u16::from_be_bytes([body[0], body[1]]));
                        assert_eq!(&body[2..2 + topic], b"/provision/request");
                        stream
                            .write_all(&[0x40, 2, body[2 + topic], body[3 + topic]])
                            .await?;
                        // Exercise transport loss, explicit stop and the original deadline
                        // after the broker accepted exactly one registration request.
                        if failure >= 2 {
                            seen_tx
                                .send(())
                                .map_err(|_| "registration observer dropped")?;
                            let mut byte = [0; 1];
                            match stream.read(&mut byte).await {
                                Ok(0) => {}
                                Err(error)
                                    if matches!(
                                        error.kind(),
                                        StdErrorKind::ConnectionReset
                                            | StdErrorKind::ConnectionAborted
                                    ) => {}
                                other => {
                                    return Err(format!(
                                        "native stream did not terminate: {other:?}"
                                    )
                                    .into());
                                }
                            }
                        }
                    } else {
                        let mut byte = [0; 1];
                        assert_eq!(
                            stream.read(&mut byte).await?,
                            0,
                            "unconfirmed marker must prevent native PUBLISH"
                        );
                    }
                    drop(stream);
                    assert!(
                        timeout(Duration::from_millis(1500), listener.accept())
                            .await
                            .is_err(),
                        "uncertain registration must not open another bootstrap socket"
                    );
                    Ok::<(), Box<dyn Error + Send + Sync>>(())
                });
                let original = ByteBudget::try_new(64 * 1024 * 1024)?;
                let baseline = original.used_bytes();
                let config = Arc::new(ThingsBoardPluginConfig {
                    connection: ConnectionConfig::Provision {
                        host: "127.0.0.1".into(),
                        port,
                        tls_port: port,
                        timeout_ms: if failure == 3 { 100 } else { 2000 },
                        max_retries: 0,
                        retry_delay_ms: 0,
                        provision_device_key: "local-key".into(),
                        provision_device_secret: "local-secret".into(),
                        provision_method: ProvisionMethod::AccessToken,
                        cert_path: None,
                        private_key_path: None,
                    },
                    communication: CommunicationConfig {
                        clean_session: true,
                        ..CommunicationConfig::default()
                    },
                });
                for recreation in 0..2 {
                    let (events, _receiver) = mpsc::channel(1);
                    let connector = <ThingsBoardConnector as Connector>::new({
                        let allocation_budget = original.clone();
                        NorthwardInitContext {
                            installation_root: InstallationRoot::new(
                                &env::current_dir().expect("test launch directory"),
                                &allocation_budget,
                            )
                            .expect("admitted test installation root"),
                            allocation_budget,
                            extension_store: Arc::clone(&store),
                            app_id: 1,
                            app_name: "uncertain-registration".into(),
                            config: Arc::clone(&config) as Arc<dyn PluginConfig>,
                            events_tx: events.into(),
                            runtime: Arc::new(UnusedRuntime),
                            retry_policy: RetryPolicy::default(),
                            observer_factory: Arc::new(NoopObserverFactory),
                        }
                    })
                    .await?;
                    let (supervisor, mut state) =
                        SupervisorLoop::new_noop(connector, SupervisorParams::default(), None);
                    let supervisor = Arc::new(supervisor);
                    let handle = Arc::clone(&supervisor).start();
                    if failure == 2 && recreation == 0 {
                        seen_rx
                            .take()
                            .ok_or("registration observer already consumed")?
                            .await?;
                        handle.stop().await?;
                    } else {
                        loop {
                            let phase = state.borrow().phase;
                            if phase == Phase::Failed {
                                break;
                            }
                            assert_ne!(phase, Phase::Connected);
                            state.changed().await?;
                        }
                    }
                    assert!(supervisor.load_handle().is_none());
                    let record = store
                        .get_raw("provision_credentials")
                        .await?
                        .ok_or("missing uncertain record")?;
                    assert_eq!(record["state"], "uncertain");
                    handle.stop().await?;
                    drop(handle);
                    drop(supervisor);
                    assert_eq!(original.used_bytes(), baseline);
                }
                peer.await??;
            }
            Ok::<(), Box<dyn Error + Send + Sync>>(())
        })
        .await??;
        Ok(())
    }
}
