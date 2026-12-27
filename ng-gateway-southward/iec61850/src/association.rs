//! One owned TCP association. Every operation has the caller's absolute deadline.
//! A failed/cancelled exchange poisons this link; its owner must drop the socket.
use crate::{
    config::{self, MmsConfig, Transport},
    stream::Stream,
    tls::Security,
};
use acse::{Apdu, AssociateRequest, EntityName, External, Limits as AcseLimits};
use acse_state::{
    Association, ConnectResult, Input, Limits as AcseStateLimits, Role as AcseStateRole, State,
};
use ber::{BitString, DecodeBudget as BerDecodeBudget, Limits};
use bytes::Bytes;
use data::Limits as DataLimits;
use initiate::{
    CallingCapabilities, Initiate, Kind, Limits as InitiateLimits, Negotiated, NegotiationLimits,
    ParameterCbb, Service as InitiateService,
};
use mms::{Limits as MmsLimits, Request};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    southward::types::CollectionType,
};
use ng_proto_iec61850::{
    acse::{codec as acse, machine as acse_state},
    asn1::{DecodeBudget, EmbeddedValue, Limits as BudgetLimits, ObjectIdentifier},
    ber::{self, Element, EncodeLimits, Reader},
    mms::{
        codec as mms, data, initiate,
        owner::{self, ReceiveOutcome, RequestOwner, Ticket, WriteCompletion},
    },
    presentation::{codec as presentation, machine as presentation_state},
    session::{codec as session, machine as session_state},
    transport::{Connect, Reassembler, Tpdu, TpduSize, TpktDecoder, TransportLimits},
};
use owner::{Limits as OwnerLimits, Sweep};
use presentation::{
    ConnectRequest, Context, Limits as PresentationLimits, Pdv, Ppdu, Service, UserData,
};
use presentation_state::{
    Limits as PresentationStateLimits, Presentation, Role as PresentationStateRole,
};
use session::{
    Connection, DecodeBudget as SessionDecodeBudget, EncodeBudget,
    EncodeLimits as SessionEncodeLimits, Limits as SessionLimits, Spdu,
};
use session_state::{Indication, Input as SessionStateInput, Role, Session};
use std::{
    borrow::Cow,
    fmt::Display,
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    io::{self as tokio_io, AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf},
    time,
};
use tokio_util::sync::CancellationToken;

pub(crate) fn error(error: impl Display) -> DriverError {
    DriverError::SessionError(format!("IEC MMS: {error}"))
}
pub(crate) fn budget() -> DriverResult<DecodeBudget> {
    DecodeBudget::new(BudgetLimits {
        ber: Limits {
            max_depth: 64,
            ..Limits::default()
        },
        ..BudgetLimits::default()
    })
    .map_err(error)
}
fn element(bytes: &[u8]) -> DriverResult<Element<'_>> {
    let mut budget = BerDecodeBudget::new(Limits::default()).map_err(error)?;
    let mut reader = Reader::new(bytes, &mut budget).map_err(error)?;
    let value = reader
        .read()
        .map_err(error)?
        .ok_or_else(|| error("empty ASN.1 value"))?;
    reader.finish().map_err(error)?;
    Ok(value)
}
fn session_bytes(spdu: Spdu<'_>) -> DriverResult<Bytes> {
    session::encode_tsdu(
        spdu,
        &mut EncodeBudget::new(SessionEncodeLimits::default()).map_err(error)?,
    )
    .map_err(error)
}
fn presentation_bytes(ppdu: &Ppdu<'_>, service: Service) -> DriverResult<Bytes> {
    presentation::encode(
        ppdu,
        service,
        PresentationLimits::default(),
        EncodeLimits::default(),
        &mut budget()?,
    )
    .map_err(error)
}
fn optional_selector(text: &Option<String>, max: usize) -> DriverResult<Option<Vec<u8>>> {
    text.as_deref()
        .map(|value| config::selector(value, max))
        .transpose()
}

pub(crate) struct PendingWrite {
    pub ticket: Ticket,
    deadline: Instant,
    frame: Bytes,
    frame_offset: usize,
    packet: Option<Bytes>,
    packet_end: usize,
    packet_offset: usize,
}

/// Sending may stop before the correlated response-evidence window closes.
#[derive(Clone, Copy)]
pub(crate) struct RequestDeadlines {
    pub send: Instant,
    pub response: Instant,
}

impl PendingWrite {
    pub(crate) fn started(&self) -> bool {
        self.frame_offset != 0 || self.packet_offset != 0
    }
}

pub(crate) enum WriteStep {
    More,
    Complete(Ticket),
}

pub(crate) struct Writer {
    stream: WriteHalf<Stream>,
    size: TpduSize,
}

impl Writer {
    /// One cancellable write or flush step. The frame cursor advances only
    /// after the operating system reports bytes written.
    pub(crate) async fn advance(&mut self, pending: &mut PendingWrite) -> DriverResult<WriteStep> {
        if Instant::now() >= pending.deadline {
            return Err(error("MMS writer deadline elapsed"));
        }
        if pending.packet.is_none() {
            if pending.frame_offset == pending.frame.len() {
                self.stream.flush().await.map_err(error)?;
                if Instant::now() >= pending.deadline {
                    return Err(error("MMS writer completed after deadline"));
                }
                return Ok(WriteStep::Complete(pending.ticket));
            }
            let max_payload = self.size.max_payload().map_err(error)?;
            let end = pending
                .frame_offset
                .saturating_add(max_payload)
                .min(pending.frame.len());
            pending.packet = Some(
                Tpdu::Data {
                    end_of_tsdu: end == pending.frame.len(),
                    payload: pending.frame.slice(pending.frame_offset..end),
                }
                .encode_tpkt(self.size)
                .map_err(error)?,
            );
            pending.packet_end = end;
            pending.packet_offset = 0;
        }
        let packet = pending
            .packet
            .as_ref()
            .ok_or_else(|| error("MMS writer lost its packet"))?;
        let written = self
            .stream
            .write(&packet[pending.packet_offset..])
            .await
            .map_err(error)?;
        if written == 0 {
            return Err(error("MMS transport write made no progress"));
        }
        pending.packet_offset += written;
        if pending.packet_offset == packet.len() {
            pending.frame_offset = pending.packet_end;
            pending.packet = None;
        }
        Ok(WriteStep::More)
    }
}

/// Only the Session reader can issue this association-bound input.
pub(crate) struct SessionPayload {
    epoch: u64,
    bytes: Bytes,
    // A received input has one cumulative allowance, including failed decoding.
    budget: Option<DecodeBudget>,
}

/// Construct a view over the same receipt without panicking on a bad range.
fn retain_slice(owner: &Bytes, part: &[u8]) -> DriverResult<Bytes> {
    let offset = part
        .as_ptr()
        .addr()
        .checked_sub(owner.as_ptr().addr())
        .ok_or_else(|| error("embedded value before received buffer"))?;
    let end = offset
        .checked_add(part.len())
        .filter(|end| *end <= owner.len())
        .ok_or_else(|| error("embedded value exceeds received buffer"))?;
    Ok(owner.slice(offset..end))
}

pub(crate) struct Link {
    stream: Option<Stream>,
    reader: Option<ReadHalf<Stream>>,
    /// The exact live TLS identity and material obligation, independent of MMS source time.
    security: Option<Arc<Security>>,
    /// Session-owned checks include idle associations; a timer never grants new trust.
    next_security_check: Option<Instant>,
    decoder: TpktDecoder,
    reassembly: Reassembler,
    size: TpduSize,
    origin: Instant,
    epoch: u64,
    session: Session,
    presentation: Presentation,
    association: Association,
    owner: Option<RequestOwner>,
    codec_limits: MmsLimits,
    poisoned: bool,
    pub send_bound: usize,
    pub receive_bound: usize,
    pub has_directory: bool,
    pub has_write: bool,
}
/// An engineering association has no process ingress and never enables reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Purpose {
    Acquisition(CollectionType),
    Discovery,
}

impl Link {
    pub fn new(
        stream: impl Into<Stream>,
        cfg: &MmsConfig,
        epoch: u64,
        timeout_ms: u64,
    ) -> DriverResult<Self> {
        let stream = stream.into();
        let security = stream.security();
        if matches!(&cfg.transport, Transport::Tls { .. }) != security.is_some() {
            return Err(config::config_error(
                "MMS stream and selected transport security disagree",
            ));
        }
        let next_security_check = security.as_ref().map(|_| Instant::now());
        let max_tsdu = cfg
            .limits
            .max_pdu_bytes
            .checked_add(4096)
            .ok_or_else(|| error("TSDU bound overflow"))?;
        Ok(Self {
            stream: Some(stream),
            reader: None,
            security,
            next_security_check,
            decoder: TpktDecoder::new(128 * 1024, TpduSize::Default).map_err(error)?,
            reassembly: Reassembler::new(TransportLimits {
                max_tsdu_bytes: max_tsdu,
                max_segments: 4096,
            })
            .map_err(error)?,
            size: TpduSize::Default,
            origin: Instant::now(),
            epoch,
            session: Session::new(Role::Initiator, timeout_ms, 0).map_err(error)?,
            presentation: Presentation::new(
                PresentationStateRole::Initiator,
                PresentationStateLimits {
                    wait_timeout_ms: timeout_ms,
                    ..PresentationStateLimits::default()
                },
                0,
            )
            .map_err(error)?,
            association: Association::new(
                AcseStateRole::Initiator,
                AcseStateLimits {
                    wait_timeout_ms: timeout_ms,
                    ..AcseStateLimits::default()
                },
                0,
            )
            .map_err(error)?,
            owner: None,
            codec_limits: MmsLimits {
                max_variables: cfg.limits.max_read_variables,
                max_named_list_members: cfg.limits.max_dataset_members,
                max_report_results: cfg.limits.max_report_results,
                max_names: cfg.limits.max_discovery_names.min(4096),
                data: DataLimits {
                    max_depth: usize::from(cfg.limits.max_nesting),
                    max_children: usize::try_from(cfg.limits.max_array_elements).map_err(error)?,
                    max_string_bytes: cfg.limits.max_pdu_bytes,
                    max_bit_string_bytes: cfg.limits.max_pdu_bytes,
                    ..DataLimits::default()
                },
                ..MmsLimits::default()
            },
            poisoned: false,
            send_bound: cfg.limits.max_pdu_bytes,
            receive_bound: cfg.limits.max_pdu_bytes,
            has_directory: false,
            has_write: false,
        })
    }
    fn transport(&mut self) -> DriverResult<&mut Stream> {
        self.stream
            .as_mut()
            .ok_or_else(|| error("transport already closed"))
    }

    /// The single association owner retains and executes these checks through idle periods.
    pub(crate) async fn check_security(&mut self, cancel: &CancellationToken) -> DriverResult<()> {
        if self
            .next_security_check
            .is_none_or(|deadline| Instant::now() < deadline)
        {
            return Ok(());
        }
        if let Some(security) = &self.security {
            let deadline = Instant::now()
                .checked_add(security.operation_timeout())
                .ok_or_else(|| config::config_error("TLS material check deadline overflow"))?;
            security.check(cancel, deadline).await?;
            self.next_security_check = Some(
                Instant::now()
                    .checked_add(security.check_interval())
                    .ok_or_else(|| config::config_error("TLS security check deadline overflow"))?,
            );
        }
        Ok(())
    }

    /// Fold the security wakeup into the existing request/RCB scheduler.
    pub(crate) fn next_security_deadline(&self) -> Option<Instant> {
        self.next_security_check
    }
    pub(crate) fn activate(&mut self) -> DriverResult<Writer> {
        if self.reader.is_some() {
            return Err(error("MMS actor transport is already active"));
        }
        let stream = self
            .stream
            .take()
            .ok_or_else(|| error("MMS transport is unavailable"))?;
        let (reader, writer) = tokio_io::split(stream);
        self.reader = Some(reader);
        Ok(Writer {
            stream: writer,
            size: self.size,
        })
    }

    /// Keep both transport halves through a planned TLS close without flushing pending MMS data.
    pub(crate) async fn close_tls(
        self,
        mut writer: Writer,
        unfinished_write: bool,
        deadline: Instant,
    ) -> StdResult<()> {
        if self.security.is_none() || self.poisoned || unfinished_write {
            return Ok(());
        }
        let timed_out = || {
            IoError::new(
                StdErrorKind::TimedOut,
                "TLS close_notify exceeded its deadline",
            )
        };
        if Instant::now() >= deadline {
            return Err(timed_out());
        }
        tokio::select! {
            biased;
            _ = time::sleep_until(deadline.into()) => Err(timed_out()),
            result = writer.stream.shutdown() => result,
        }
    }

    async fn read_transport(&mut self, bytes: &mut [u8]) -> DriverResult<usize> {
        if let Some(reader) = self.reader.as_mut() {
            reader.read(bytes).await.map_err(error)
        } else {
            self.transport()?.read(bytes).await.map_err(error)
        }
    }
    fn wire_budget(&self) -> DriverResult<DecodeBudget> {
        // One cumulative budget covers Presentation and the nested MMS parse.
        // Descriptor/allocation ceilings remain independent complexity quotas.
        let bound = self.receive_bound + 4096;
        DecodeBudget::new(BudgetLimits {
            ber: Limits {
                max_depth: 64,
                max_input_bytes: bound * 3,
                max_work: bound * 8,
                ..Limits::default()
            },
            max_work: bound * 8,
            ..BudgetLimits::default()
        })
        .map_err(error)
    }
    fn session_limits(&self) -> SessionLimits {
        let bound = self.receive_bound + 4096;
        SessionLimits {
            max_tsdu_bytes: bound,
            max_user_data_bytes: bound,
            max_input_bytes: bound * 2,
            max_work: bound * 4,
            ..SessionLimits::default()
        }
    }
    fn now(&self) -> DriverResult<u64> {
        u64::try_from(self.origin.elapsed().as_millis()).map_err(error)
    }
    fn deadline_ms(&self, deadline: Instant) -> DriverResult<u64> {
        u64::try_from(
            deadline
                .checked_duration_since(self.origin)
                .ok_or_else(|| error("request deadline predates association"))?
                .as_millis(),
        )
        .map_err(error)
    }
    pub fn codec_limits(&self) -> MmsLimits {
        self.codec_limits
    }
    pub fn invalidate(&mut self) {
        self.poisoned = true;
    }
    pub fn poisoned(&self) -> bool {
        self.poisoned
    }
    async fn packet(&mut self) -> DriverResult<Tpdu> {
        loop {
            if let Some(packet) = self.decoder.next_packet().map_err(error)? {
                return Tpdu::decode(packet).map_err(error);
            }
            let mut bytes = [0u8; 8192];
            let count = self.read_transport(&mut bytes).await?;
            if count == 0 {
                return Err(error("transport closed"));
            }
            self.decoder.push(&bytes[..count]).map_err(error)?;
        }
    }
    /// Cancellation-safe: all partial framing/reassembly lives on this owner.
    pub async fn tsdu(&mut self) -> DriverResult<Bytes> {
        loop {
            let Tpdu::Data {
                end_of_tsdu,
                payload,
            } = self.packet().await?
            else {
                return Err(error("unexpected COTP control during association"));
            };
            if let Some(bytes) = self.reassembly.push(end_of_tsdu, payload).map_err(error)? {
                return Ok(bytes);
            }
        }
    }
    /// Session validation is the asynchronous boundary. The caller keeps these
    /// bytes alive while Presentation and MMS borrow their original storage.
    pub(crate) async fn receive_payload(&mut self) -> DriverResult<SessionPayload> {
        let received = self.tsdu().await?;
        let outcome = self
            .session
            .receive(
                self.now()?,
                &received,
                &mut SessionDecodeBudget::new(self.session_limits()).map_err(error)?,
            )
            .map_err(error)?;
        let Some(Indication::Data(payload)) = outcome.indication else {
            return Err(error("peer released/aborted Session during MMS exchange"));
        };
        Ok(SessionPayload {
            epoch: self.epoch,
            bytes: retain_slice(&received, payload)?,
            budget: Some(self.wire_budget()?),
        })
    }

    /// Parse a server frame exactly once. Its raw MMS slice is retained for
    /// pending or interleaved work, never reconstructed from parsed fields.
    pub(crate) fn classify<'a>(
        &mut self,
        input: &'a mut SessionPayload,
    ) -> DriverResult<(Bytes, ReceiveOutcome<'a>)> {
        if input.epoch != self.epoch {
            return Err(error("MMS data belongs to a retired association"));
        }
        let mut decode = input
            .budget
            .take()
            .ok_or_else(|| error("MMS session data was already processed"))?;
        let frame = self
            .presentation
            .receive_single(&input.bytes, 3, self.now()?, &mut decode)
            .map_err(error)?;
        let raw = retain_slice(&input.bytes, frame.as_ref())?;
        let now = self.now()?;
        let result = self
            .owner
            .as_mut()
            .ok_or_else(|| error("missing request owner"))?
            .receive(input.epoch, frame, now)
            .map_err(error)?;
        Ok((raw, result))
    }
    pub(crate) fn calling_window(&self) -> DriverResult<u16> {
        self.owner
            .as_ref()
            .map(RequestOwner::calling_window)
            .ok_or_else(|| error("MMS not initiated"))
    }
    pub(crate) fn supports_service(&self, service: InitiateService) -> DriverResult<bool> {
        self.owner
            .as_ref()
            .map(|owner| owner.supports_service(service))
            .ok_or_else(|| error("MMS not initiated"))
    }
    pub(crate) fn outstanding_count(&self) -> DriverResult<usize> {
        self.owner
            .as_ref()
            .map(RequestOwner::outstanding_count)
            .ok_or_else(|| error("MMS not initiated"))
    }
    pub(crate) fn next_retirement_deadline(&self) -> DriverResult<Option<Instant>> {
        self.owner
            .as_ref()
            .ok_or_else(|| error("MMS not initiated"))?
            .next_deadline_ms()
            .map(|millis| {
                self.origin
                    .checked_add(Duration::from_millis(millis))
                    .ok_or_else(|| error("MMS retirement deadline overflow"))
            })
            .transpose()
    }
    pub(crate) fn expire(&mut self) -> DriverResult<Sweep> {
        let now = self.now()?;
        self.owner
            .as_mut()
            .ok_or_else(|| error("MMS not initiated"))?
            .expire(now)
            .map_err(error)
    }
    pub(crate) fn cancel(&mut self, ticket: Ticket) -> DriverResult<Sweep> {
        let now = self.now()?;
        self.owner
            .as_mut()
            .ok_or_else(|| error("MMS not initiated"))?
            .cancel(ticket, now)
            .map_err(error)
    }
    async fn send(&mut self, bytes: Bytes, deadline: Instant) -> DriverResult<()> {
        let max_payload = self.size.max_payload().map_err(error)?;
        let mut offset = 0;
        while offset < bytes.len() {
            let end = offset.saturating_add(max_payload).min(bytes.len());
            let packet = Tpdu::Data {
                end_of_tsdu: end == bytes.len(),
                payload: bytes.slice(offset..end),
            }
            .encode_tpkt(self.size)
            .map_err(error)?;
            self.write_packet(&packet, deadline).await?;
            offset = end;
        }
        self.transport()?.flush().await.map_err(error)
    }
    async fn write_packet(&mut self, packet: &[u8], deadline: Instant) -> DriverResult<()> {
        let mut offset = 0;
        while offset < packet.len() {
            if Instant::now() >= deadline {
                return Err(error("MMS transport deadline elapsed before write"));
            }
            let written = self
                .transport()?
                .write(&packet[offset..])
                .await
                .map_err(error)?;
            if written == 0 {
                return Err(error("MMS transport write made no progress"));
            }
            offset += written;
        }
        Ok(())
    }
    pub async fn establish(
        &mut self,
        cfg: &MmsConfig,
        purpose: Purpose,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> DriverResult<()> {
        let result = tokio::select! {biased;_ = cancel.cancelled()=>Err(DriverError::ServiceUnavailable),_ = time::sleep_until(deadline.into())=>Err(error("association deadline elapsed")),result=self.establish_inner(cfg,purpose,deadline)=>result};
        if result.is_err() {
            self.poisoned = true;
        }
        result
    }
    async fn establish_inner(
        &mut self,
        cfg: &MmsConfig,
        purpose: Purpose,
        deadline: Instant,
    ) -> DriverResult<()> {
        let a = &cfg.association;
        let cr = Connect {
            source_reference: 1,
            tpdu_size: TpduSize::Default,
            calling_selector: optional_selector(&a.calling_transport, 32)?.map(Bytes::from),
            called_selector: optional_selector(&a.called_transport, 32)?.map(Bytes::from),
            ..Connect::default()
        };
        let packet = Tpdu::ConnectionRequest(cr.clone())
            .encode_tpkt(TpduSize::Default)
            .map_err(error)?;
        self.write_packet(&packet, deadline).await?;
        let Tpdu::ConnectionConfirm(cc) = self.packet().await? else {
            return Err(error("expected COTP CC"));
        };
        cc.validate_confirmation(&cr).map_err(error)?;
        self.size = cc.tpdu_size;
        self.decoder.set_negotiated_size(self.size).map_err(error)?;
        let mut calling = CallingCapabilities::default()
            .parameter(ParameterCbb::Str1)
            .parameter(ParameterCbb::Str2)
            .parameter(ParameterCbb::Vnam)
            .parameter(ParameterCbb::Valt)
            .service(InitiateService::GetNameList)
            .service(InitiateService::Read)
            .service(InitiateService::GetVariableAccessAttributes);
        calling = calling.service(InitiateService::GetNamedTypeAttributes);
        if purpose == Purpose::Acquisition(CollectionType::Report) {
            calling = calling
                .parameter(ParameterCbb::Vlis)
                .service(InitiateService::Write)
                .service(InitiateService::GetNamedVariableListAttributes)
                .information_reports();
        }
        if purpose == Purpose::Discovery {
            calling = calling
                .parameter(ParameterCbb::Vlis)
                .service(InitiateService::GetNamedVariableListAttributes);
        }
        let parameters = calling.parameter_bytes();
        let services = calling.service_bytes();
        // This client accepts no reverse confirmed requests. Reports are
        // unconfirmed and have their own announced service capability.
        let proposal = Initiate {
            kind: Kind::Request,
            local_detail: Some(i32::try_from(cfg.limits.max_pdu_bytes).map_err(error)?),
            max_outstanding_calling: i16::try_from(cfg.limits.max_outstanding_requests)
                .map_err(error)?,
            max_outstanding_called: 0,
            nesting_level: Some(i8::try_from(cfg.limits.max_nesting).map_err(error)?),
            version: 1,
            parameter_support: BitString::new(5, &parameters).map_err(error)?.into(),
            services_supported: BitString::new(3, &services).map_err(error)?.into(),
        };
        let initiate_wire = initiate::encode(
            &proposal,
            InitiateLimits::default(),
            EncodeLimits::default(),
            &mut budget()?,
        )
        .map_err(error)?;
        let called_title = a.called_ap_title.as_deref().map(config::oid).transpose()?;
        let calling_title = a.calling_ap_title.as_deref().map(config::oid).transpose()?;
        let aarq = AssociateRequest {
            version_one: true,
            application_context: ObjectIdentifier::new(&[0x28, 0xca, 0x22, 2, 3]).map_err(error)?,
            called: EntityName {
                application_title: called_title
                    .as_deref()
                    .map(ObjectIdentifier::new)
                    .transpose()
                    .map_err(error)?,
                entity_qualifier: a.called_ae_qualifier,
                ..EntityName::default()
            },
            calling: EntityName {
                application_title: calling_title
                    .as_deref()
                    .map(ObjectIdentifier::new)
                    .transpose()
                    .map_err(error)?,
                entity_qualifier: a.calling_ae_qualifier,
                ..EntityName::default()
            },
            implementation_information: None,
            information: vec![External {
                direct_reference: None,
                indirect_reference: Some(3),
                descriptor: None,
                encoding: EmbeddedValue::SingleAsn1(element(&initiate_wire)?),
            }],
        };
        self.association
            .step(Input::Associate(&aarq), self.now()?)
            .map_err(error)?;
        let aarq = acse::encode(
            &Apdu::AssociateRequest(aarq),
            AcseLimits::default(),
            EncodeLimits::default(),
            &mut budget()?,
        )
        .map_err(error)?;
        let transfer = ObjectIdentifier::new(&[0x51, 1]).map_err(error)?;
        let cp = ConnectRequest {
            version_one: true,
            calling_selector: optional_selector(&a.calling_presentation, 16)?.map(Cow::Owned),
            called_selector: optional_selector(&a.called_presentation, 16)?.map(Cow::Owned),
            user_session_requirements: None,
            contexts: vec![
                Context {
                    id: 1,
                    abstract_syntax: ObjectIdentifier::new(&[0x52, 1, 0, 1]).map_err(error)?,
                    transfer_syntaxes: vec![transfer.clone()],
                },
                Context {
                    id: 3,
                    abstract_syntax: ObjectIdentifier::new(&[0x28, 0xca, 0x22, 2, 1])
                        .map_err(error)?,
                    transfer_syntaxes: vec![transfer],
                },
            ],
            user_data: Some(UserData::Fully(vec![Pdv {
                transfer_syntax: None,
                context_id: 1,
                value: EmbeddedValue::SingleAsn1(element(&aarq)?),
            }])),
        };
        self.presentation
            .propose(&cp, false, self.now()?)
            .map_err(error)?;
        let cp = presentation_bytes(&Ppdu::ConnectRequest(cp), Service::ConnectRequest)?;
        let calling = optional_selector(&a.calling_session, 16)?;
        let called = optional_selector(&a.called_session, 16)?;
        let mut cn = Connection::duplex_v2(&cp);
        cn.calling_selector = calling.as_deref();
        cn.called_selector = called.as_deref();
        let outcome = self
            .session
            .step(self.now()?, SessionStateInput::Connect(cn))
            .map_err(error)?;
        let wire = session_bytes(
            outcome
                .outgoing
                .ok_or_else(|| error("Session did not produce CN"))?,
        )?;
        self.send(wire, deadline).await?;
        let accepted = self.tsdu().await?;
        let outcome = self
            .session
            .receive(
                self.now()?,
                &accepted,
                &mut SessionDecodeBudget::new(self.session_limits()).map_err(error)?,
            )
            .map_err(error)?;
        let Some(Indication::Connected(accept)) = outcome.indication else {
            return Err(error(format!(
                "Session connection rejected: {:?}",
                outcome.protocol_error
            )));
        };
        let mut decode = self.wire_budget()?;
        let Ppdu::ConnectAccept(mut cpa) = presentation::decode(
            accept.user_data,
            Service::ConnectAccepted,
            PresentationLimits::default(),
            &mut decode,
        )
        .map_err(error)?
        else {
            return Err(error("expected Presentation CPA"));
        };
        self.presentation
            .accept(&cpa, true, self.now()?)
            .map_err(error)?;
        let Some(UserData::Fully(mut pdvs)) = cpa.user_data.take() else {
            return Err(error("AARE requires fully encoded Presentation data"));
        };
        if pdvs.len() != 1 || pdvs[0].context_id != 1 {
            return Err(error("AARE context mismatch"));
        }
        let EmbeddedValue::SingleAsn1(aare) = pdvs.remove(0).value else {
            return Err(error("AARE encoding mismatch"));
        };
        let Apdu::AssociateResponse(mut aare) =
            acse::decode_element(aare, AcseLimits::default(), &mut decode).map_err(error)?
        else {
            return Err(error("expected ACSE AARE"));
        };
        self.association
            .step(
                Input::ConnectConfirmation {
                    result: ConnectResult::Accepted,
                    response: Some(&aare),
                },
                self.now()?,
            )
            .map_err(error)?;
        if self.association.state() != State::Associated {
            return Err(error("ACSE association refused"));
        }
        if aare.information.len() != 1
            || aare.information[0].indirect_reference != Some(3)
            || aare.information[0].direct_reference.is_some()
        {
            return Err(error("Initiate EXTERNAL context/transfer syntax mismatch"));
        }
        let EmbeddedValue::SingleAsn1(response) = aare.information.remove(0).encoding else {
            return Err(error("Initiate encoding mismatch"));
        };
        let response = initiate::decode_element(response, InitiateLimits::default(), &mut decode)
            .map_err(error)?;
        let negotiated = Negotiated::from_response(
            &proposal,
            &response,
            NegotiationLimits {
                max_pdu_bytes: cfg.limits.max_pdu_bytes,
                max_outstanding_calling: cfg.limits.max_outstanding_requests,
                max_outstanding_called: 0,
                max_nesting: cfg.limits.max_nesting,
                max_capability_bytes: 32,
            },
        )
        .map_err(error)?;
        if purpose != Purpose::Discovery {
            for service in [
                InitiateService::Read,
                InitiateService::GetVariableAccessAttributes,
            ] {
                if !negotiated.supports(service) {
                    return Err(error(format!(
                        "peer does not advertise required {service:?}"
                    )));
                }
            }
            if !negotiated.supports_parameter(2) {
                return Err(error("peer did not negotiate named-variable access"));
            }
            if purpose == Purpose::Acquisition(CollectionType::Report) {
                for service in [
                    InitiateService::Write,
                    InitiateService::GetNamedVariableListAttributes,
                ] {
                    if !negotiated.supports(service) {
                        return Err(error(format!(
                            "peer does not advertise required {service:?}"
                        )));
                    }
                }
                if !negotiated.supports_parameter(ParameterCbb::Vlis.support_bit()) {
                    return Err(error("peer did not negotiate named-variable-list access"));
                }
                if !negotiated.supports_information_reports() {
                    return Err(error("peer does not advertise InformationReport support"));
                }
            }
        }
        self.has_directory = negotiated.supports(InitiateService::GetNameList);
        self.has_write = negotiated.supports(InitiateService::Write);
        self.codec_limits.data.max_depth = usize::from(negotiated.max_nesting());
        self.send_bound = negotiated.send_pdu_bytes();
        self.receive_bound = negotiated.receive_pdu_bytes();
        let retained_request_bytes = cfg
            .limits
            .max_pdu_bytes
            .checked_add(4096)
            .and_then(|bytes| bytes.checked_mul(usize::from(cfg.limits.max_outstanding_requests)))
            .ok_or_else(|| error("MMS request-owner byte budget overflow"))?;
        self.owner = Some(
            RequestOwner::new(
                self.epoch,
                OwnerLimits {
                    max_pending: usize::from(cfg.limits.max_outstanding_requests),
                    // Includes encoded frames and all pending correlation descriptors.
                    max_retained_bytes: retained_request_bytes,
                    retired_response_grace_ms: cfg.limits.retired_response_grace_ms,
                },
                negotiated,
                self.codec_limits,
                self.now()?,
            )
            .map_err(error)?,
        );
        Ok(())
    }
    /// Admit and transmit one request without waiting for its response. Only the
    /// association owner may use this; it must classify every received frame.
    pub(crate) async fn submit(
        &mut self,
        request: &Request<'_>,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> DriverResult<Ticket> {
        if self.reader.is_some() {
            return Err(error(
                "actor-owned MMS writer must be used after activation",
            ));
        }
        if self.poisoned {
            return Err(error("association is poisoned"));
        }
        if self.outstanding_count()? >= usize::from(self.calling_window()?) {
            return Err(error("negotiated MMS calling window is full"));
        }
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(DriverError::ServiceUnavailable),
            _ = time::sleep_until(deadline.into()) => Err(error("MMS request deadline elapsed")),
            result = self.submit_inner(request, deadline) => result,
        };
        if result.is_err() {
            self.poisoned = true;
        }
        result
    }
    async fn submit_inner(
        &mut self,
        request: &Request<'_>,
        deadline: Instant,
    ) -> DriverResult<Ticket> {
        let pending = self.prepare_request(
            request,
            RequestDeadlines {
                send: deadline,
                response: deadline,
            },
        )?;
        let ticket = pending.ticket;
        self.send(pending.frame, deadline).await?;
        if self.written(ticket)? != WriteCompletion::AwaitingResponse {
            return Err(error("write completed outside request deadline"));
        }
        Ok(ticket)
    }
    pub(crate) fn prepare_request(
        &mut self,
        request: &Request<'_>,
        deadlines: RequestDeadlines,
    ) -> DriverResult<PendingWrite> {
        if self.poisoned || deadlines.response < deadlines.send || Instant::now() >= deadlines.send
        {
            return Err(error("MMS association is poisoned or request has expired"));
        }
        if self.outstanding_count()? >= usize::from(self.calling_window()?) {
            return Err(error("negotiated MMS calling window is full"));
        }
        let now = self.now()?;
        let end = self.deadline_ms(deadlines.response)?;
        let owner = self
            .owner
            .as_mut()
            .ok_or_else(|| error("MMS not initiated"))?;
        let ticket = owner
            .admit(request, end, now, EncodeLimits::default(), &mut budget()?)
            .map_err(error)?;
        let now = self.now()?;
        let lease = self
            .owner
            .as_mut()
            .ok_or_else(|| error("missing request owner"))?
            .begin_send(ticket, now)
            .map_err(error)?;
        let data = UserData::Fully(vec![Pdv {
            transfer_syntax: None,
            context_id: 3,
            value: EmbeddedValue::SingleAsn1(element(&lease.bytes)?),
        }]);
        self.presentation
            .validate_user_data(&data, self.now()?)
            .map_err(error)?;
        let bytes = presentation_bytes(&Ppdu::Data(data), Service::Data { simple: false })?;
        let outcome = self
            .session
            .step(self.now()?, SessionStateInput::Data(&bytes))
            .map_err(error)?;
        let frame = session_bytes(
            outcome
                .outgoing
                .ok_or_else(|| error("Session rejected outgoing Data"))?,
        )?;
        Ok(PendingWrite {
            ticket,
            deadline: deadlines.send,
            frame,
            frame_offset: 0,
            packet: None,
            packet_end: 0,
            packet_offset: 0,
        })
    }
    pub(crate) fn written(&mut self, ticket: Ticket) -> DriverResult<WriteCompletion> {
        let now = self.now()?;
        self.owner
            .as_mut()
            .ok_or_else(|| error("missing request owner"))?
            .written(ticket, now)
            .map_err(error)
    }
}
/// The association has no asynchronous cleanup and never flushes on drop. All
/// native I/O is polled by its owning task, which the supervised session joins.
impl Drop for Link {
    fn drop(&mut self) {
        drop(self.reader.take());
        drop(self.stream.take());
        if let Some(owner) = self.owner.as_mut() {
            if let Err(cause) = owner.transport_closed() {
                tracing::warn!(%cause,"MMS owner retirement failed during transport teardown");
            }
        }
    }
}
