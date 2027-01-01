//! One temporary association. No process ingress, report owner, control grants or fallback routes.

use crate::{
    association::{error, Link, Purpose},
    config::{config_error, identifier, ChannelConfig, MmsConfig, Transport},
    connector::handshake,
    query::{Directory as Names, Query},
    tls::{Material, Purpose as TlsPurpose},
};
use async_trait::async_trait;
use bytes::Bytes;
use ng_gateway_models::{
    commissioning::{Coverage, Entry, EntryKind, Protocol},
    generation::{ConfigEpoch, SessionEpoch},
};
use ng_gateway_sdk::{
    admission::ByteLease,
    error::{DriverError, DriverResult},
    ingress::IngressGeneration,
    southward::{
        commissioning::{directory::Directory, Command, Context, IsolatedTarget, Page, Session},
        transport::{noop::NoopSouthwardTransportMeter, stream::MeteredStream},
        types::CollectionType,
    },
};
use ng_gateway_southward_transport::isolated;
use ng_proto_iec61850::mms::{
    codec::{Pdu, Response},
    initiate::Service,
    owner::ReceiveOutcome,
};
use serde_json::json;
use std::{collections::HashSet, net::SocketAddr, sync::Arc, time::Duration};
use tokio::{sync::Mutex, time};
use tokio_util::sync::CancellationToken;

pub(crate) struct Association {
    target: IsolatedTarget,
    config: Box<MmsConfig>,
    generation: IngressGeneration,
    tls: Option<Arc<Material>>,
    active: Mutex<State>,
    _resources: ByteLease,
}

#[derive(Default)]
struct State {
    link: Option<Link>,
    directory: Option<Directory>,
    reply: Option<ByteLease>,
    work: u32,
    started: bool,
    stopped: bool,
}

impl Association {
    /// Parse only the original channel proposal. Test connections never install RCB settings.
    pub(crate) fn prepare(
        mut target: IsolatedTarget,
        context: &Context,
    ) -> DriverResult<Arc<dyn Session>> {
        context.remaining()?;
        let config: ChannelConfig = serde_json::from_value(target.config.take())
            .map_err(|_| config_error("invalid IEC 61850 association profile"))?;
        let mut config = match config {
            ChannelConfig::Mms(config) => config,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            ChannelConfig::Goose(_) => {
                return Err(config_error("GOOSE does not open an MMS association"))
            }
        };
        config.validate(if config.report_sources.is_empty() {
            CollectionType::Collection
        } else {
            CollectionType::Report
        })?;
        config.report_sources = Vec::new();
        let (host, port, security) = match &config.transport {
            Transport::Tcp { host, port } => (host, *port, None),
            Transport::Tls {
                host,
                port,
                security,
            } => (host, *port, Some(security)),
        };
        isolated::validate(
            &target,
            Protocol::Iec61850,
            SocketAddr::new(host.parse().map_err(error)?, port),
        )?;
        if target.draft_revision == 0 || context.generation == 0 {
            return Err(config_error("missing commissioning generation"));
        }
        // TPKT decoder, bounded reassembly, request, decoded type tree, and at most one response.
        let tls_bytes = security.map_or(Ok(0), |policy| {
            policy.material_envelope_bytes(policy.limits.max_material_bytes)
        })?;
        let resources = context
            .budget
            .reserve(
                tls_bytes
                    .saturating_add(768 * 1024)
                    .saturating_add(config.limits.max_pdu_bytes.saturating_mul(24)),
            )
            .ok_or(DriverError::DataAdmission)?;
        let tls = match security {
            Some(policy) => Some(Arc::new(Material::new(
                policy,
                Arc::clone(
                    context
                        .revocations
                        .as_ref()
                        .ok_or_else(|| config_error("missing host revocation comparison"))?,
                ),
            ))),
            None => None,
        };
        let generation = IngressGeneration {
            config_epoch: ConfigEpoch::from_raw(target.draft_revision)
                .ok_or_else(|| config_error("missing commissioning generation"))?,
            session_epoch: SessionEpoch::from_raw(context.generation)
                .ok_or_else(|| config_error("missing commissioning generation"))?,
        };
        Ok(Arc::new(Self {
            target,
            config,
            tls,
            generation,
            active: Mutex::new(State::default()),
            _resources: resources,
        }))
    }

    async fn open(&self, context: &Context, cancel: &CancellationToken) -> DriverResult<Link> {
        let timeout = context.remaining()?;
        let tls = match &self.tls {
            Some(material) => Some((
                material,
                material
                    .inspect(&context.cancel.clone().into(), context.deadline)
                    .await?,
            )),
            None => None,
        };
        let socket = isolated::connect(&self.target, context).await?;
        socket.set_nodelay(true).map_err(error)?;
        let metered = MeteredStream::new(socket, Arc::new(NoopSouthwardTransportMeter));
        let stream =
            handshake(metered, tls, TlsPurpose::Isolated, cancel, context.deadline).await?;
        let mut link = Link::new(
            stream,
            &self.config,
            self.generation.session_epoch.get(),
            u64::try_from(timeout.as_millis()).map_err(error)?.max(1),
        )?;
        link.establish(&self.config, Purpose::Discovery, context.deadline, cancel)
            .await?;
        Ok(link)
    }

    fn command(&self, state: &mut State) -> DriverResult<()> {
        state.work = state
            .work
            .checked_add(1)
            .filter(|n| *n <= self.target.limits.work)
            .ok_or(DriverError::DataAdmission)?;
        Ok(())
    }

    /// Exactly one pending request. Failure or cancellation retires the entire association.
    async fn exchange<T>(
        &self,
        state: &mut State,
        context: &Context,
        cancel: &CancellationToken,
        query: &Query,
        consume: impl FnOnce(&Pdu<'_>) -> DriverResult<T>,
    ) -> DriverResult<T> {
        context.remaining()?;
        self.command(state)?;
        let link = state.link.as_mut().ok_or(DriverError::ServiceUnavailable)?;
        link.check_security(cancel).await?;
        let request = query.request();
        if !link.supports_service(request.service())? {
            return Err(config_error("requested MMS service is unavailable"));
        }
        let issued = link.submit(&request, context.deadline, cancel).await?;
        let mut payload = link.receive_payload().await?;
        context.remaining()?;
        let (_, outcome) = link.classify(&mut payload)?;
        match outcome {
            ReceiveOutcome::Matched { ticket, pdu } if ticket == issued => consume(&pdu),
            _ => Err(error(
                "unexpected report or unrelated MMS response on a discovery association",
            )),
        }
    }

    /// All available services reflect the negotiated peer. Listing roots never enables reporting.
    async fn services(
        &self,
        state: &mut State,
        context: &Context,
        cancel: &CancellationToken,
    ) -> DriverResult<Directory> {
        let link = state.link.as_ref().ok_or(DriverError::ServiceUnavailable)?;
        let mut directory = Directory::new(
            context,
            self.target.limits,
            "mms_services",
            self.generation.session_epoch.to_string(),
        )?;
        let has_directory = link.has_directory;
        for (service, name) in [
            (Service::GetNameList, "GetNameList"),
            (Service::Read, "Read"),
            (
                Service::GetVariableAccessAttributes,
                "GetVariableAccessAttributes",
            ),
            (Service::GetNamedTypeAttributes, "GetNamedTypeAttributes"),
            (
                Service::GetNamedVariableListAttributes,
                "GetNamedVariableListAttributes",
            ),
        ] {
            let available = link.supports_service(service)?;
            let entry = Entry {
                native_id: format!("service:{name}"),
                parent: String::new(),
                label: name.into(),
                purpose: EntryKind::Service,
                key: None,
                data_type: None,
                unit: None,
                readable: false,
                writable: false,
                configuration: json!({"service":name,"available":available}),
                sample: None,
                unavailable: (!available).then(|| "service_not_negotiated".into()),
            };
            directory.push(entry, 768, context)?;
        }
        if !has_directory {
            return Ok(directory);
        }
        let mut known = HashSet::new();
        let mut cursor = None;
        for _ in 0..self.config.limits.max_discovery_pages {
            let query = Query::Directory(Names::Domains {
                continue_after: cursor.take(),
            });
            let more = self
                .exchange(state, context, cancel, &query, |pdu| {
                    let Pdu::Response {
                        service:
                            Response::GetNameList {
                                names,
                                more_follows,
                            },
                        ..
                    } = pdu
                    else {
                        return Err(config_error("MMS domain directory rejected by the server"));
                    };
                    if *more_follows && names.is_empty() {
                        return Err(error("MMS domain continuation made no progress"));
                    }
                    for name in names {
                        identifier(name)?;
                        if known.len() >= self.config.limits.max_discovery_names {
                            return Err(DriverError::DataAdmission);
                        }
                        if !known.insert(name.to_string()) {
                            return Err(error("repeated MMS logical device"));
                        }
                        let entry = Entry {
                            native_id: format!("domain:{name}"),
                            parent: "service:GetNameList".into(),
                            label: name.to_string(),
                            purpose: EntryKind::Device,
                            key: None,
                            data_type: None,
                            unit: None,
                            readable: false,
                            writable: false,
                            configuration: json!({"logicalDevice":name}),
                            sample: None,
                            unavailable: None,
                        };
                        directory.push(entry, 768 + name.len() * 5, context)?;
                    }
                    cursor = names.last().map(ToString::to_string);
                    Ok(*more_follows)
                })
                .await?;
            if !more {
                return Ok(directory);
            }
        }
        Err(DriverError::DataAdmission)
    }

    async fn run(
        &self,
        state: &mut State,
        command: Command,
        context: &Context,
        cancel: &CancellationToken,
    ) -> DriverResult<Page> {
        let generation = self.generation.session_epoch.to_string();
        let coverage = Coverage {
            generation: Some(generation),
            complete: true,
            ..Coverage::default()
        };
        state.reply = None;
        match command {
            Command::Open if !state.started => {
                state.started = true;
                let link = self.open(context, cancel).await?;
                let stage = if !link.has_directory {
                    "mms_without_directory"
                } else {
                    "mms_associated"
                };
                state.link = Some(link);
                Ok(Page {
                    stage: stage.into(),
                    coverage,
                    ..Page::default()
                })
            }
            Command::Services => {
                state.directory = None;
                let mut directory = self.services(state, context, cancel).await?;
                let page = directory.page(context)?;
                state.directory = Some(directory);
                Ok(page)
            }
            Command::Next => state
                .directory
                .as_mut()
                .ok_or(DriverError::ServiceUnavailable)?
                .page(context),
            Command::Mms { service, request } => {
                state.directory = None;
                let query = Query::parse(service, request.as_bytes(), &self.config.limits)?;
                if query.retained_bytes()? > 32 * 1024 {
                    return Err(DriverError::DataAdmission);
                }
                let body: Bytes = self
                    .exchange(state, context, cancel, &query, |pdu| {
                        query.respond(context, self.generation, pdu)
                    })
                    .await?;
                state.reply = Some(
                    context
                        .budget
                        .reserve(body.len())
                        .ok_or(DriverError::DataAdmission)?,
                );
                let mms = Some(serde_json::from_slice(&body).map_err(error)?);
                Ok(Page {
                    mms,
                    coverage,
                    stage: "mms_record".into(),
                    ..Page::default()
                })
            }
            _ => Err(config_error("unsupported MMS discovery step")),
        }
    }

    async fn stop(&self, state: &mut State, context: &Context) -> DriverResult<Page> {
        state.stopped = true;
        state.reply = None;
        state.directory = None;
        if let Some(mut link) = state.link.take() {
            if !link.poisoned() {
                let writer = link.activate()?;
                if let Err(cause) = link.close_tls(writer, false, context.deadline).await {
                    tracing::warn!(%cause,"isolated MMS TLS close did not complete");
                }
            }
        }
        if let Some(material) = &self.tls {
            material.shutdown().await?;
        }
        Ok(Page {
            stage: "closed".into(),
            ..Page::default()
        })
    }
}

#[async_trait]
impl Session for Association {
    async fn execute(&self, command: Command, context: Context) -> DriverResult<Page> {
        let mut state = self
            .active
            .try_lock()
            .map_err(|_| DriverError::ServiceUnavailable)?;
        if context.generation != self.generation.session_epoch.get() {
            return Err(DriverError::ServiceUnavailable);
        }
        if matches!(command, Command::Stop | Command::Close) {
            return self.stop(&mut state, &context).await;
        }
        if state.stopped {
            return Err(DriverError::ServiceUnavailable);
        }
        let cancel = CancellationToken::new();
        let result = tokio::select! {
            biased;
            _=context.cancel.cancelled()=>Err(DriverError::ServiceUnavailable),
            _=time::sleep_until(context.deadline.into())=>Err(DriverError::Timeout(Duration::ZERO)),
            reply=self.run(&mut state,command,&context,&cancel)=>reply,
        };
        if result.is_err() {
            cancel.cancel();
            state.stopped = true;
            if let Some(link) = &mut state.link {
                link.invalidate();
            }
        }
        result
    }
}
