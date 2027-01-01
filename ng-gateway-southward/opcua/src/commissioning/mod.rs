//! Discovery owns a separate endpoint catalogue, PKI directory and optional
//! session. It has no channel identity, collection scheduler or subscription.

use browse::OperationLimits;
mod browse;
pub(crate) mod observation;
mod transport;

use self::transport::{address, Bound};
use crate::{
    connector::{read_public_identity, OpcUaConnector, TRUST_PREPARATION},
    credential,
    session::load_namespace_map,
    task::OwnedTask,
    trust,
    types::{OpcUaChannelConfig, SecurityMode},
};
use async_trait::async_trait;
use ng_gateway_models::commissioning::{Entry, EntryKind, Problem, Protocol};
use ng_gateway_plugin_runtime::budget::native_budget;
use ng_gateway_runtime::admission::{future::AdmittedFuture, ByteBudget};
use ng_gateway_sdk::{
    engineering::AssetDigest,
    error::{DriverError, DriverResult},
    southward::{
        commissioning::{directory::Directory, Command, Context, IsolatedTarget, Page, Session},
        opcua_client::ClientIdentity,
    },
};
use ng_gateway_southward_transport::isolated;
use opcua_client::{Client, ClientBuilder, Session as UaSession};
use opcua_core::comms::url::EndpointUrl;
use opcua_crypto::SecurityPolicy as UaPolicy;
use opcua_types::{
    admission::{shared::SharedDecoded, DecodeScope, Decoded},
    EndpointDescription, Error as UaError, MessageSecurityMode, StatusCode,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{future::Future, sync::Arc, time::Duration};
use tempfile::{Builder, TempDir};
use tokio::{
    runtime::{Handle, RuntimeFlavor},
    sync::{oneshot, Mutex},
    task, time,
};
use tokio_util::sync::CancellationToken;

/// This object is dormant until the original host acknowledges its creation.
pub(crate) struct Station {
    target: Arc<IsolatedTarget>,
    config: OpcUaChannelConfig,
    state: Mutex<Option<Discovery>>,
}

struct Discovery {
    budget: ByteBudget,
    directory: Option<Directory>,
    session: Option<Connection>,
    endpoints: Decoded<Vec<EndpointDescription>>,
    client: Client,
    ordinal: u64,
    work: u32,
    pki: TempDir,
    client_identity: Option<Decoded<ClientIdentity>>,
}

struct Connection {
    session: SharedDecoded<UaSession>,
    owner: OwnedTask,
    server: String,
    limits: OperationLimits,
}

fn invalid(reason: &'static str) -> DriverError {
    DriverError::ValidationError(reason.into())
}
fn issue(problem: Problem) -> DriverError {
    DriverError::Commissioning(problem)
}

fn classify(status: StatusCode, fallback: Problem) -> DriverError {
    match status {
        StatusCode::BadEncodingLimitsExceeded | StatusCode::BadOutOfMemory => {
            DriverError::DataAdmission
        }
        StatusCode::BadTimeout => DriverError::Timeout(Duration::ZERO),
        StatusCode::BadCertificateInvalid
        | StatusCode::BadCertificateTimeInvalid
        | StatusCode::BadCertificateIssuerTimeInvalid
        | StatusCode::BadCertificateHostNameInvalid
        | StatusCode::BadCertificateUriInvalid
        | StatusCode::BadCertificateUseNotAllowed
        | StatusCode::BadCertificateIssuerUseNotAllowed
        | StatusCode::BadCertificateUntrusted
        | StatusCode::BadCertificateRevocationUnknown
        | StatusCode::BadCertificateIssuerRevocationUnknown
        | StatusCode::BadCertificateRevoked
        | StatusCode::BadCertificateIssuerRevoked
        | StatusCode::BadCertificateChainIncomplete => issue(Problem::ServerTrust),
        StatusCode::BadIdentityTokenInvalid
        | StatusCode::BadIdentityTokenRejected
        | StatusCode::BadUserAccessDenied
            if fallback == Problem::Session =>
        {
            issue(Problem::UserDenied)
        }
        StatusCode::BadUserAccessDenied | StatusCode::BadNotReadable => issue(Problem::Access),
        _ => issue(fallback),
    }
}

fn service(error: UaError) -> DriverError {
    classify(error.status(), Problem::Directory)
}
fn phase(problem: Problem) -> impl FnOnce(DriverError) -> DriverError {
    move |error| match error {
        DriverError::ValidationError(_) | DriverError::ConfigurationError(_) => issue(problem),
        DriverError::Commissioning(Problem::Directory) => issue(problem),
        other => other,
    }
}

/// Await one finite operation; any in-flight dedicated transport belongs to this job.
async fn exchange<T>(
    context: &Context,
    future: impl Future<Output = Result<T, UaError>>,
) -> DriverResult<T> {
    let remaining = context.remaining()?;
    tokio::select! {
        biased;
        _=context.cancel.cancelled()=>Err(DriverError::ServiceUnavailable),
        _=time::sleep_until(context.deadline.into())=>Err(DriverError::Timeout(remaining)),
        result=future=>result.map_err(service),
    }
}

impl Station {
    pub(crate) fn prepare(target: IsolatedTarget) -> DriverResult<Arc<dyn Session>> {
        let config: OpcUaChannelConfig = serde_json::from_value(target.config.clone())
            .map_err(|_| invalid("invalid OPC UA connection settings"))?;
        config.validate()?;
        let endpoint =
            address(&config.url).ok_or_else(|| invalid("an exact OPC TCP address is required"))?;
        isolated::validate(&target, Protocol::OpcUa, endpoint)?;
        Ok(Arc::new(Self {
            target: Arc::new(target),
            config,
            state: Mutex::new(None),
        }))
    }

    fn transport(&self, budget: &ByteBudget, context: &Context) -> DriverResult<Bound> {
        let url = EndpointUrl::new(&self.config.url, DecodeScope::new(budget)).map_err(service)?;
        Ok(Bound {
            url,
            target: Arc::clone(&self.target),
            context: context.clone(),
        })
    }

    /// A new trust directory lives only as long as this explicitly authorized job.
    async fn open(&self, context: &Context) -> DriverResult<Discovery> {
        let budget = native_budget(&context.budget).map_err(|_| DriverError::DataAdmission)?;
        let _work = budget
            .reserve(2 * 1024 * 1024)
            .ok_or(DriverError::DataAdmission)?;
        let remaining = context.remaining()?;
        let permit = tokio::select! {
            biased;
            _=context.cancel.cancelled()=>return Err(DriverError::ServiceUnavailable),
            _=time::sleep_until(context.deadline.into())=>return Err(DriverError::Timeout(remaining)),
            result=TRUST_PREPARATION.acquire()=>result.map_err(|_|DriverError::ServiceUnavailable)?,
        };
        if !matches!(
            Handle::current().runtime_flavor(),
            RuntimeFlavor::MultiThread
        ) {
            return Err(DriverError::ServiceUnavailable);
        }
        let (pki, client, client_identity) = task::block_in_place(|| {
            let pki = Builder::new()
                .prefix("gateway-opcua-")
                .tempdir()
                .map_err(|_| invalid("cannot isolate OPC UA trust storage"))?;
            let client = ClientBuilder::new(pki.path(), budget.clone())
                .application_name(&self.config.application_name)
                .application_uri(&self.config.application_uri)
                .create_sample_keypair(false)
                .session_retry_limit(0)
                .trust_server_certs(false)
                .request_timeout(remaining)
                .client()
                .map_err(|_| invalid("cannot initialize OPC UA discovery"))?;
            let identity = if self.config.security_mode != SecurityMode::None {
                let dir = trust::application(&context.installation, &self.config)
                    .map_err(phase(Problem::ClientIdentity))?;
                let digest =
                    OpcUaConnector::materialize_client_certificate(&self.config, &dir, &budget)
                        .map_err(phase(Problem::ClientIdentity))?;
                Some(read_public_identity(&dir, digest, &budget)?)
            } else {
                None
            };
            Ok::<_, DriverError>((pki, client, identity))
        })?;
        drop(permit);
        let endpoints = exchange(
            context,
            client.get_endpoints(self.transport(&budget, context)?, &[], &[]),
        )
        .await
        .map_err(phase(Problem::Connection))?;
        if endpoints.is_empty() || endpoints.len() > self.target.limits.items as usize {
            return Err(invalid("missing or excessive OPC UA endpoints"));
        }
        Ok(Discovery {
            budget,
            directory: None,
            session: None,
            endpoints,
            client,
            ordinal: 0,
            work: 0,
            pki,
            client_identity,
        })
    }

    fn matches(&self, endpoint: &EndpointDescription) -> bool {
        let desired = UaPolicy::from(self.config.security_policy);
        let mode = MessageSecurityMode::from(self.config.security_mode);
        endpoint.endpoint_url.as_ref() == self.config.url
            && self
                .config
                .server_uri
                .as_ref()
                .is_none_or(|uri| endpoint.server.application_uri.as_ref() == uri)
            && endpoint.security_mode == mode
            && UaPolicy::from_uri(endpoint.security_policy_uri.as_ref()) == desired
            && credential::offered(endpoint, self.config.auth)
    }

    /// Discovery results are data, never additional outbound destinations.
    async fn services(
        &self,
        state: &Discovery,
        context: &Context,
        output: &mut Directory,
    ) -> DriverResult<()> {
        let servers = exchange(
            context,
            state
                .client
                .find_servers(self.transport(&state.budget, context)?, None, None),
        )
        .await?;
        for server in servers.iter() {
            let uri = server.application_uri.as_ref();
            let name = server.application_name.text.as_ref();
            output.push(Entry{
                native_id:format!("application:{uri}"),parent:String::new(),label:if name.is_empty(){uri}else{name}.into(),
                purpose:EntryKind::Service,key:None,data_type:None,unit:None,readable:false,writable:false,
                configuration:json!({"kind":"application","serverUri":uri,"productUri":server.product_uri.as_ref()}),
                sample:None,unavailable:None,
            },1024+uri.len()+name.len(),context)?;
        }
        for endpoint in state.endpoints.iter() {
            let url = endpoint.endpoint_url.as_ref();
            let uri = endpoint.server.application_uri.as_ref();
            let policy = endpoint.security_policy_uri.as_ref();
            let mode = endpoint.security_mode as i32;
            let matched = self.matches(endpoint);
            let digest = endpoint
                .server_certificate
                .value
                .as_ref()
                .filter(|cert| !cert.is_empty())
                .map(|cert| hex::encode(Sha256::digest(cert)));
            let identity = serde_json::to_vec(&(url, uri, policy, mode, &digest))
                .map_err(|_| DriverError::DataAdmission)?;
            let id = hex::encode(Sha256::digest(&identity));
            let destination_ok = address(url) == Some(self.target.endpoint);
            let offered: Vec<_> = endpoint
                .user_identity_tokens
                .as_deref()
                .unwrap_or_default()
                .iter()
                .map(|t| format!("{:?}", t.token_type))
                .collect();
            output.push(Entry{
                native_id:format!("endpoint:{id}"),parent:format!("application:{uri}"),label:format!("{url} · {:?}",endpoint.security_mode),
                purpose:EntryKind::Service,key:None,data_type:None,unit:None,readable:false,writable:false,
                configuration:json!({"kind":"endpoint","serverUri":uri,"url":url,"policyUri":policy,"securityMode":mode,
                    "certificateSha256":digest,"userTokenTypes":offered,"matchesConfiguration":matched,
                    "clientIdentity":if matched{state.client_identity.as_deref()}else{None}}),
                sample:None,unavailable:(!destination_ok).then(||"outside_isolated_target".into()),
            },2048+identity.len()*3+offered.len()*128+if matched&&state.client_identity.is_some(){98304}else{0},context)?;
        }
        Ok(())
    }

    /// Credentials are used only after a unique endpoint has been selected and
    /// the independently configured certificate trust policy has been installed.
    async fn connect(&self, state: &Discovery, context: &Context) -> DriverResult<Connection> {
        let mut matching = state
            .endpoints
            .iter()
            .filter(|endpoint| self.matches(endpoint));
        let selected = matching.next().ok_or_else(|| issue(Problem::Endpoint))?;
        if matching.next().is_some() {
            return Err(issue(Problem::Endpoint));
        }
        let server = selected.server.application_uri.as_ref().to_owned();
        if server.is_empty() {
            return Err(issue(Problem::Endpoint));
        }
        let permit = TRUST_PREPARATION
            .try_acquire()
            .map_err(|_| DriverError::DataAdmission)?;
        let remaining = context.remaining()?;
        let client = task::block_in_place(|| {
            trust::prepare_at(
                state.pki.path(),
                &self.config,
                DecodeScope::new(&state.budget),
            )
            .map_err(phase(Problem::ServerTrust))?;
            let identity = if state.client_identity.is_some() {
                trust::application(&context.installation, &self.config)?
            } else {
                state.pki.path().to_path_buf()
            };
            let expected = match state.client_identity.as_deref() {
                Some(ClientIdentity::Secure { sha256_hex, .. }) => Some(
                    sha256_hex
                        .parse::<AssetDigest>()
                        .map(<[u8; 32]>::from)
                        .map_err(|_| invalid("invalid stored client identity"))?,
                ),
                Some(ClientIdentity::None) => {
                    return Err(invalid("inconsistent local application certificate"))
                }
                None => None,
            };
            OpcUaConnector::session_client(
                &self.config,
                state.pki.path(),
                &identity,
                &state.budget,
                expected,
                Some(remaining),
            )
            .map_err(phase(Problem::ClientIdentity))
        })?;
        drop(permit);
        let source = self.transport(&state.budget, context)?;
        let current = exchange(context, client.get_endpoints(source.clone(), &[], &[])).await?;
        let endpoint = current
            .try_map(|list| {
                let mut candidates = list.into_iter().filter(|e| e == selected);
                let selected = candidates
                    .next()
                    .ok_or(StatusCode::BadSecurityChecksFailed)?;
                if candidates.next().is_some() {
                    return Err(StatusCode::BadSecurityChecksFailed);
                }
                Ok(selected)
            })
            .map_err(|_| issue(Problem::EndpointChanged))?;
        let identity = {
            let _permit = TRUST_PREPARATION
                .try_acquire()
                .map_err(|_| DriverError::DataAdmission)?;
            context.remaining()?;
            task::block_in_place(|| {
                credential::load(&context.installation, &self.config, &state.budget)
            })
            .map_err(phase(Problem::Credential))?
        };
        context.remaining()?;
        let (session, event_loop) = client
            .session_builder()
            .with_connector(source)
            .connect_to_endpoint_directly(endpoint)
            .map_err(service)?
            .user_identity_token(identity)
            .build(Arc::clone(client.certificate_store()))
            .map_err(service)?;
        let cancel = CancellationToken::new();
        let stopped = cancel.clone();
        let (end, mut ended) = oneshot::channel();
        let task = AdmittedFuture::new(&state.budget, move || async move {
            tokio::select! {
                biased;
                _=stopped.cancelled()=>{},
                status=event_loop.run()=>{let _observed=end.send(status);}
            }
        })
        .ok_or(DriverError::DataAdmission)?;
        let mut owner = OwnedTask::new(tokio::spawn(task), cancel, "OPC UA isolated event loop");
        let result = tokio::select! {
            biased;
            _=context.cancel.cancelled()=>Err(DriverError::ServiceUnavailable),
            _=time::sleep_until(context.deadline.into())=>Err(DriverError::Timeout(remaining)),
            status=&mut ended=>Err(status.map_or_else(|_|issue(Problem::Session),|code|classify(code,Problem::Session))),
            result=session.wait_for_connection()=>if result{Ok(())}else{
                // The lifecycle may wake before the event-loop future publishes its
                // terminal status. Preserve the real refusal under the original deadline.
                let status=time::timeout_at(context.deadline.into(),&mut ended).await.ok().and_then(Result::ok);
                Err(status.map_or_else(||issue(Problem::Session),|code|classify(code,Problem::Session)))
            },
        };
        session.disable_reconnects();
        if let Err(reason) = result {
            owner.shutdown().await?;
            session.retire_server_session();
            return Err(reason);
        }
        let mut connection = Connection {
            session,
            owner,
            server,
            limits: OperationLimits::default(),
        };
        let initialized = async {
            load_namespace_map(&connection.session, context.deadline).await?;
            OperationLimits::read(&connection.session, context).await
        }
        .await;
        match initialized {
            Ok(limits) => {
                connection.limits = limits;
                Ok(connection)
            }
            Err(error) => {
                connection.close(context).await?;
                Err(error)
            }
        }
    }
}

impl Connection {
    async fn close(mut self, context: &Context) -> DriverResult<()> {
        self.session.disable_reconnects();
        let response = time::timeout_at(context.deadline.into(), self.session.disconnect()).await;
        self.owner.shutdown().await?;
        self.session.retire_server_session();
        if !matches!(response, Ok(Ok(()))) {
            return Err(DriverError::ShutdownIncomplete {
                reason: "OPC UA close acknowledgement unavailable".into(),
            });
        }
        Ok(())
    }
}

#[async_trait]
impl Session for Station {
    async fn execute(&self, command: Command, context: Context) -> DriverResult<Page> {
        let mut current = self.state.lock().await;
        match command {
            Command::Open if current.is_none() => {
                *current = Some(self.open(&context).await?);
                Ok(Page {
                    stage: "endpoints_available".into(),
                    ..Page::default()
                })
            }
            Command::Close => {
                if let Some(mut state) = current.take() {
                    let result = match state.session.take() {
                        Some(connection) => connection.close(&context).await,
                        None => Ok(()),
                    };
                    let Discovery { client, pki, .. } = state;
                    drop(client);
                    task::block_in_place(|| pki.close()).map_err(|_| {
                        DriverError::ShutdownIncomplete {
                            reason: "temporary OPC UA identity retirement failed".into(),
                        }
                    })?;
                    result?;
                }
                Ok(Page {
                    stage: "closed".into(),
                    ..Page::default()
                })
            }
            Command::Next => current
                .as_mut()
                .and_then(|s| s.directory.as_mut())
                .ok_or(DriverError::ServiceUnavailable)?
                .page(&context),
            Command::Services | Command::Browse { .. } => {
                let state = current.as_mut().ok_or(DriverError::ServiceUnavailable)?;
                state.directory = None;
                state.ordinal = state
                    .ordinal
                    .checked_add(1)
                    .ok_or(DriverError::DataAdmission)?;
                let stage = if matches!(command, Command::Services) {
                    "opcua_services"
                } else {
                    "opcua_directory"
                };
                let mut output = Directory::new(
                    &context,
                    self.target.limits,
                    stage,
                    state.ordinal.to_string(),
                )?;
                if let Command::Browse { parent } = command {
                    if state.session.is_none() {
                        state.session = Some(self.connect(state, &context).await?);
                    }
                    let connection = state
                        .session
                        .as_ref()
                        .ok_or(DriverError::ServiceUnavailable)?;
                    browse::children(
                        connection,
                        &parent,
                        &context,
                        self.target.limits,
                        &mut state.work,
                        &mut output,
                    )
                    .await?;
                } else {
                    self.services(state, &context, &mut output).await?;
                }
                let result = output.page(&context)?;
                state.directory = Some(output);
                Ok(result)
            }
            _ => Err(invalid(
                "this operation is unavailable on the OPC UA temporary session",
            )),
        }
    }
}
