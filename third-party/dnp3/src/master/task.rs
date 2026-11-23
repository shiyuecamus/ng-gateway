use tracing::Instrument;

use crate::app::format::write;
use crate::app::parse::parser::Response;
use crate::app::{BufferSize, ControlField, Sequence};
use crate::decode::DecodeLevel;
use crate::link::error::LinkError;
use crate::link::EndpointAddress;
use crate::master::association::{AssociationMap, Next};
use crate::master::error::TaskError;
use crate::master::messages::{MasterMsg, Message};
use crate::master::tasks::{AppTask, AssociationTask, NonReadTask, ReadTask, RequestWriter, Task};
use crate::master::{Association, MasterChannelConfig};
use crate::transport::{FragmentAddr, TransportReader, TransportResponse, TransportWriter};
use crate::util::buffer::Buffer;
use crate::util::channel::Receiver;
use crate::util::phys::PhysLayer;

use crate::app::parse::options::ParseOptions;
use crate::link::reader::LinkModes;
use crate::util::session::{Enabled, RunError, StopReason};
use tokio::time::Instant;

/// combines the session with transport stuff
pub(crate) struct MasterTask {
    session: MasterSession,
    reader: TransportReader,
    writer: TransportWriter,
    observer: Option<std::sync::Arc<dyn crate::physical::PhysicalObserver>>,
}

impl MasterTask {
    pub(crate) fn new(
        initial_state: Enabled,
        link_modes: LinkModes,
        parse_options: ParseOptions,
        config: MasterChannelConfig,
        messages: Receiver<Message>,
    ) -> Self {
        Self::with_associations(
            initial_state,
            AssociationMap::new(),
            link_modes,
            parse_options,
            config,
            messages,
        )
    }

    pub(crate) fn with_associations(
        enabled: Enabled,
        associations: AssociationMap,
        link_modes: LinkModes,
        parse_options: ParseOptions,
        config: MasterChannelConfig,
        messages: Receiver<Message>,
    ) -> Self {
        let session = MasterSession::new(
            enabled,
            config.decode_level,
            config.tx_buffer_size,
            messages,
            associations,
        );
        let (reader, writer) = crate::transport::create_master_transport_layer(
            link_modes,
            parse_options,
            config.master_address,
            config.rx_buffer_size,
        );
        Self {
            session,
            reader,
            writer,
            observer: config.physical_observer,
        }
    }

    pub(crate) fn seed_link(&mut self, seed_data: &[u8]) -> Result<(), scursor::WriteError> {
        self.reader.seed_link(seed_data)
    }

    #[cfg(test)]
    pub(crate) fn set_rx_frame_info(&mut self, info: crate::link::header::FrameInfo) {
        self.reader.get_inner().set_rx_frame_info(info);
    }

    pub(crate) fn enabled(&self) -> Enabled {
        self.session.enabled
    }

    #[cfg(feature = "unstable")]
    pub(crate) fn start(&mut self, now: Instant) {
        self.session.associations.start(now);
    }

    pub(crate) async fn run(&mut self, io: &mut PhysLayer) -> RunError {
        io.set_observer(self.observer.as_ref().map(std::sync::Arc::clone));
        let ret = self
            .session
            .run(io, &mut self.writer, &mut self.reader)
            .await;

        self.writer.reset();
        self.reader.reset();

        ret
    }

    pub(crate) async fn process_next_message(&mut self) -> Result<(), StopReason> {
        self.session.process_next_message().await
    }
}

struct MasterSession {
    enabled: Enabled,
    decode_level: DecodeLevel,
    associations: AssociationMap,
    messages: Receiver<Message>,
    tx_buffer: Buffer,
}

struct ReadState {
    destination: FragmentAddr,
    first: bool,
    sequence: Sequence,
    lifetime: crate::util::lifetime::RequestLifetime,
    deadline: Instant,
    fragments: usize,
    bytes: usize,
    max_fragments: usize,
    max_bytes: usize,
}

enum ReadResponseAction {
    Ignore,
    ReadNext,
    Complete,
}

impl MasterSession {
    fn new(
        initial_state: Enabled,
        decode_level: DecodeLevel,
        tx_buffer_size: BufferSize<249, 2048>,
        messages: Receiver<Message>,
        associations: AssociationMap,
    ) -> Self {
        Self {
            enabled: initial_state,
            decode_level,
            associations,
            messages,
            tx_buffer: tx_buffer_size.create_buffer(),
        }
    }

    /// Run the master until an error or shutdown occurs.
    async fn run(
        &mut self,
        io: &mut PhysLayer,
        writer: &mut TransportWriter,
        reader: &mut TransportReader,
    ) -> RunError {
        loop {
            let result = match self.get_next_task() {
                Next::Now(task) => {
                    let id = task.details.get_id();
                    let address = task.dest.link.raw_value();
                    self.run_task(io, task, writer, reader)
                        .instrument(tracing::info_span!("task", "type" = ?id, "dest" = address))
                        .await
                }
                Next::NotBefore(time) => self.idle_until(time, io, writer, reader).await,
                Next::None => self.idle_forever(io, writer, reader).await,
            };

            if let Err(err) = result {
                self.reset(err);

                if RunError::Stop(StopReason::Shutdown) == err {
                    self.messages.close_and_drain();
                }

                return err;
            }
        }
    }

    /// Wait until a message is received or a response is received.
    ///
    /// Returns an error only if shutdown or link layer error occurred.
    async fn idle_forever(
        &mut self,
        io: &mut PhysLayer,
        writer: &mut TransportWriter,
        reader: &mut TransportReader,
    ) -> Result<(), RunError> {
        loop {
            let decode_level = self.decode_level;
            tokio::select! {
                result = self.process_message(true) => {
                   // we need to recheck the tasks
                   return Ok(result?);
                }
                result = reader.read(io, decode_level) => {
                   result?;
                   match reader.pop_response() {
                        Some(TransportResponse::Response(addr, response)) => {
                            self.notify_link_activity(addr.link);
                            return self.handle_fragment_while_idle(io, writer, addr, response).await
                        }
                        Some(TransportResponse::LinkLayerMessage(msg)) => self.notify_link_activity(msg.source),
                        Some(TransportResponse::Error(_)) => return Ok(()), // ignore the malformed response
                        None => return Ok(()),
                   }
                }
            }
        }
    }

    /// Wait until a message is received, a response is received, or we reach the defined time.
    ///
    /// Returns an error only if shutdown or link layer error occured.
    async fn idle_until(
        &mut self,
        instant: Instant,
        io: &mut PhysLayer,
        writer: &mut TransportWriter,
        reader: &mut TransportReader,
    ) -> Result<(), RunError> {
        loop {
            let decode_level = self.decode_level;
            tokio::select! {
                result = self.process_message(true) => {
                   // we need to recheck the tasks
                   return Ok(result?);
                }
                result = reader.read(io, decode_level) => {
                   result?;
                   match reader.pop_response() {
                        Some(TransportResponse::Response(addr, response)) => {
                            self.notify_link_activity(addr.link);
                            return self.handle_fragment_while_idle(io, writer, addr, response).await
                        }
                        Some(TransportResponse::LinkLayerMessage(msg)) => self.notify_link_activity(msg.source),
                        Some(TransportResponse::Error(_)) => return Ok(()), // ignore the malformed response
                        None => return Ok(()),
                   }
                }
                _ = tokio::time::sleep_until(instant) => {
                   return Ok(());
                }
            }
        }
    }

    pub(crate) async fn process_next_message(&mut self) -> Result<(), StopReason> {
        self.process_message(false).await
    }

    async fn process_message(&mut self, is_connected: bool) -> Result<(), StopReason> {
        let message = self.messages.receive().await?;
        match message {
            Message::Master(msg) => {
                self.process_master_message(msg);
                if is_connected && self.enabled != Enabled::Yes {
                    return Err(StopReason::Disable);
                }
            }
            Message::Association(msg) => {
                if let Ok(association) = self.associations.get_mut(msg.address) {
                    association.process_message(msg.details, is_connected);
                } else {
                    msg.on_association_failure();
                }
            }
        }
        Ok(())
    }

    fn process_master_message(&mut self, msg: MasterMsg) {
        match msg {
            MasterMsg::EnableCommunication(enabled) => {
                match enabled {
                    Enabled::Yes => tracing::info!("communication enabled"),
                    Enabled::No => tracing::info!("communication disabled"),
                }
                self.enabled = enabled;
            }
            MasterMsg::AddAssociation(
                address,
                config,
                read_handler,
                assoc_handler,
                assoc_info,
                callback,
            ) => {
                callback.complete(self.associations.register(Association::new(
                    address,
                    config,
                    read_handler,
                    assoc_handler,
                    assoc_info,
                )));
            }
            MasterMsg::RemoveAssociation(address) => {
                self.associations.remove(address);
            }
            MasterMsg::SetDecodeLevel(level) => {
                self.decode_level = level;
            }
            MasterMsg::GetDecodeLevel(promise) => {
                promise.complete(Ok(self.decode_level));
            }
        }
    }

    fn reset(&mut self, err: RunError) {
        self.associations.reset(err);
    }

    /// Run a specific task.
    ///
    /// Returns an error only if shutdown or link layer error occurred.
    async fn run_task(
        &mut self,
        io: &mut PhysLayer,
        task: AssociationTask,
        writer: &mut TransportWriter,
        reader: &mut TransportReader,
    ) -> Result<(), RunError> {
        let result = match task.details {
            Task::App(t) => {
                let task_type = t.as_task_type();
                let function = t.function();

                if let Ok(assoc) = self.associations.get_mut(task.dest.link) {
                    assoc.notify_task_start(task_type, function, assoc.seq());
                }

                let res: Result<Sequence, TaskError> = match t {
                    AppTask::Read(t) => self.run_read_task(io, task.dest, t, writer, reader).await,
                    AppTask::NonRead(t) => {
                        self.run_non_read_task(io, task.dest, t, writer, reader)
                            .await
                    }
                };

                if let Ok(assoc) = self.associations.get_mut(task.dest.link) {
                    match res {
                        Ok(seq) => {
                            assoc.notify_task_success(task_type, function, seq);
                        }
                        Err(err) => {
                            assoc.notify_task_fail(task_type, err);
                        }
                    }
                }

                res.map(|_| ())
            }
            Task::LinkStatus(promise) => {
                let res = self
                    .run_link_status_task(io, task.dest, writer, reader)
                    .await;
                promise.complete(res);
                res
            }
        };

        // if a task error occurs, if might be a run error
        match result {
            Ok(()) => Ok(()),
            Err(err) => match err {
                TaskError::Shutdown
                | TaskError::ControlInterrupted
                | TaskError::ReadInterrupted
                | TaskError::ReadResponseLimit
                | TaskError::ReadAdmissionRejected => Err(RunError::Stop(StopReason::Shutdown)),
                TaskError::Disabled => Err(RunError::Stop(StopReason::Disable)),
                TaskError::Link(err) => Err(RunError::Link(err)),
                _ => Ok(()),
            },
        }
    }

    async fn run_non_read_task(
        &mut self,
        io: &mut PhysLayer,
        dest: FragmentAddr,
        task: NonReadTask,
        writer: &mut TransportWriter,
        reader: &mut TransportReader,
    ) -> Result<Sequence, TaskError> {
        let mut next = NextStep::Continue(task);

        loop {
            next = match next {
                NextStep::Continue(task) => {
                    self.run_single_non_read_task(io, dest, task, writer, reader)
                        .await?
                }
                NextStep::Complete(seq) => {
                    return Ok(seq);
                }
            }
        }
    }

    async fn run_single_non_read_task(
        &mut self,
        io: &mut PhysLayer,
        dest: FragmentAddr,
        mut task: NonReadTask,
        writer: &mut TransportWriter,
        reader: &mut TransportReader,
    ) -> Result<NextStep, TaskError> {
        // Serialize the complete request before the host grant can be committed.
        let prepared = self.format_request(dest, &task);
        let (seq, length) = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                task.on_task_error(self.associations.get_mut(dest.link).ok(), error);
                return Err(error);
            }
        };
        if let Err(error) = task.before_control_send().await {
            task.on_task_error(self.associations.get_mut(dest.link).ok(), error);
            return Err(error);
        }
        let control = task.control().map(|context| {
            (
                context.deadline(),
                context.cancellation().clone(),
                context.lifetime.clone(),
            )
        });
        let payload = self.tx_buffer.get(length).ok_or(TaskError::WriteError)?;
        let sent = if let Some((deadline, cancellation, lifetime)) = &control {
            tokio::select! {
                biased;
                _ = cancellation.cancelled() => Err(TaskError::ControlInterrupted),
                _ = tokio::time::sleep_until(*deadline) => Err(TaskError::ControlInterrupted),
                result = writer.write(io, self.decode_level, dest, payload, Some(lifetime)) => result.map_err(TaskError::from),
            }
        } else {
            writer
                .write(io, self.decode_level, dest, payload, None)
                .await
                .map_err(TaskError::from)
        };
        if let Err(error) = sent {
            let error = if control
                .as_ref()
                .is_some_and(|(_, _, lifetime)| lifetime.admit().is_err())
            {
                TaskError::ControlInterrupted
            } else {
                error
            };
            task.on_task_error(self.associations.get_mut(dest.link).ok(), error);
            return Err(error);
        }
        let timeout = self.associations.get_timeout(dest.link)?;
        let deadline = control
            .as_ref()
            .map_or(timeout.deadline_from_now(), |(deadline, _, _)| {
                (*deadline).min(timeout.deadline_from_now())
            });
        let cancellation = async {
            match &control {
                Some((_, token, _)) => token.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::pin!(cancellation);

        loop {
            tokio::select! {
                biased;
                _ = &mut cancellation => {
                    task.on_task_error(self.associations.get_mut(dest.link).ok(), TaskError::ControlInterrupted);
                    return Err(TaskError::ControlInterrupted);
                }
                _ = tokio::time::sleep_until(deadline) => {
                    tracing::warn!("no response within timeout: {}", timeout);
                    let error = if control.is_some() { TaskError::ControlInterrupted } else { TaskError::ResponseTimeout };
                    task.on_task_error(self.associations.get_mut(dest.link).ok(), error);
                    return Err(error);
                }
                x = reader.read(io, self.decode_level) => {
                    if let Err(err) = x {
                        task.on_task_error(self.associations.get_mut(dest.link).ok(), err.into());
                        return Err(err.into());
                    }

                    match reader.pop_response() {
                        Some(TransportResponse::Response(source, response)) => {
                            self.notify_link_activity(dest.link);

                            let result = self
                                .validate_non_read_response(dest, seq, io, writer, source, response)
                                .await;

                            match result {
                                // continue reading responses until timeout
                                Ok(None) => continue,
                                Ok(Some(response)) => {
                                    match self.associations.get_mut(dest.link) {
                                        Err(x) => {
                                            task.on_task_error(None, x.into());
                                            return Err(x.into());
                                        }
                                        Ok(association) => {
                                            association.process_iin(response.header.iin);
                                            return match task.handle_response(association, response).await? {
                                                Some(next) => {
                                                    Ok(NextStep::Continue(next))
                                                }
                                                None => {
                                                    Ok(NextStep::Complete(seq))
                                                }
                                            }
                                        }
                                    }
                                }
                                Err(err) => {
                                    task.on_task_error(self.associations.get_mut(dest.link).ok(), err);
                                    return Err(err);
                                }
                            }
                        }
                        Some(TransportResponse::LinkLayerMessage(msg)) => self.notify_link_activity(msg.source),
                        Some(TransportResponse::Error(err)) => {
                            task.on_task_error(self.associations.get_mut(dest.link).ok(), err.into());
                            return Err(err.into());
                        },
                        None => continue,
                    }
                }
                y = self.process_message(true) => {
                    match y {
                        Ok(_) => (), // unless shutdown, proceed to next event
                        Err(err) => {
                            task.on_task_error(self.associations.get_mut(dest.link).ok(), err.into());
                            return Err(err.into());
                        }
                    }
                }
            }
        }
    }

    async fn validate_non_read_response<'a>(
        &mut self,
        destination: FragmentAddr,
        seq: Sequence,
        io: &mut PhysLayer,
        writer: &mut TransportWriter,
        source: FragmentAddr,
        response: Response<'a>,
    ) -> Result<Option<Response<'a>>, TaskError> {
        if response.header.function.is_unsolicited() {
            self.handle_unsolicited(source, &response, io, writer)
                .await?;
            return Ok(None);
        }

        if source.link != destination.link {
            tracing::warn!(
                "Received response from {} while expecting response from {}",
                source.link,
                destination.link
            );
            return Ok(None);
        }

        if response.header.control.seq != seq {
            tracing::warn!(
                "unexpected sequence number in response: {}",
                response.header.control.seq.value()
            );
            return Ok(None);
        }

        if !response.header.control.is_fir_and_fin() {
            return Err(TaskError::MultiFragmentResponse);
        }

        Ok(Some(response))
    }

    async fn run_read_task(
        &mut self,
        io: &mut PhysLayer,
        dest: FragmentAddr,
        mut task: ReadTask,
        writer: &mut TransportWriter,
        reader: &mut TransportReader,
    ) -> Result<Sequence, TaskError> {
        let result = self
            .execute_read_task(io, dest, &mut task, writer, reader)
            .await;

        let association = self.associations.get_mut(dest.link).ok();

        match result {
            Ok(_) => {
                if let Some(association) = association {
                    task.complete(association);
                } else {
                    task.on_task_error(None, TaskError::NoSuchAssociation(dest.link));
                }
            }
            Err(err) => task.on_task_error(association, err),
        }

        result
    }

    async fn execute_read_task(
        &mut self,
        io: &mut PhysLayer,
        dest: FragmentAddr,
        task: &mut ReadTask,
        writer: &mut TransportWriter,
        reader: &mut TransportReader,
    ) -> Result<Sequence, TaskError> {
        let options = task.options().cloned();
        if let Some(options) = &options {
            options.check()?;
        }
        let policy = self.associations.get_timeout(dest.link)?;
        let limits = self.associations.get_mut(dest.link)?.read_limits();
        let lifetime = options
            .as_ref()
            .map(|options| options.lifetime.clone())
            .unwrap_or_else(|| {
                crate::util::lifetime::RequestLifetime::new(
                    policy.deadline_from_now().into_std(),
                    tokio_util::sync::CancellationToken::new(),
                )
            });
        let deadline = lifetime.deadline().min(policy.deadline_from_now());
        let (max_fragments, max_bytes) = options.as_ref().map_or(limits, |options| {
            (
                options.max_fragments.min(limits.0),
                options.max_bytes.min(limits.1),
            )
        });
        let seq = tokio::select! {
            biased;
            _ = lifetime.cancellation().cancelled() => return Err(TaskError::ReadCancelledBeforeSend),
            _ = tokio::time::sleep_until(deadline) => return Err(TaskError::ReadExpiredBeforeSend),
            result = self.send_request(io, dest, task, writer, Some(&lifetime)) => match result {
                Err(error) if lifetime.admit().is_err() => { let _ = error; return Err(TaskError::ReadInterrupted); },
                result => result?,
            },
        };
        let mut state = ReadState {
            destination: dest,
            first: true,
            sequence: seq,
            lifetime: lifetime.clone(),
            deadline,
            fragments: 0,
            bytes: 0,
            max_fragments,
            max_bytes,
        };

        // read responses until we get a FIN or an error occurs
        loop {
            loop {
                tokio::select! {
                    biased;
                    _ = lifetime.cancellation().cancelled() => return Err(TaskError::ReadInterrupted),
                    _ = tokio::time::sleep_until(deadline) => return Err(if options.is_some() { TaskError::ReadInterrupted } else { TaskError::ResponseTimeout }),
                    x = reader.read(io, self.decode_level) => {
                        x?;
                        match reader.pop_response() {
                            Some(TransportResponse::Response(addr, response)) => {
                                self.notify_link_activity(addr.link);
                                let action = tokio::select! {
                                    biased;
                                    _ = lifetime.cancellation().cancelled() => return Err(TaskError::ReadInterrupted),
                                    _ = tokio::time::sleep_until(deadline) => return Err(TaskError::ReadInterrupted),
                                    result = self.process_read_response(&mut state, task, io, writer, (addr, response)) => result?,
                                };
                                match action {
                                    // continue reading responses on the inner loop
                                    ReadResponseAction::Ignore => continue,
                                    // read task complete
                                    ReadResponseAction::Complete => return Ok(state.sequence),
                                    // break to the outer loop and read another response
                                    ReadResponseAction::ReadNext => {
                                        state.first = false;
                                        state.sequence = self.associations.get_mut(addr.link)?.increment_seq();
                                        break;
                                    }
                                }
                            }
                            Some(TransportResponse::LinkLayerMessage(msg)) => self.notify_link_activity(msg.source),
                            Some(TransportResponse::Error(err)) => return Err(err.into()),
                            None => continue
                        }
                    }
                    y = self.process_message(true) => {
                        y?; // unless shutdown, proceed to next event
                    }
                }
            }
        }
    }

    async fn process_read_response(
        &mut self,
        state: &mut ReadState,
        task: &mut ReadTask,
        io: &mut PhysLayer,
        writer: &mut TransportWriter,
        incoming: (FragmentAddr, Response<'_>),
    ) -> Result<ReadResponseAction, TaskError> {
        let (source, response) = incoming;
        let destination = state.destination;
        let seq = state.sequence;
        let is_first = state.first;
        if response.header.function.is_unsolicited() {
            self.handle_unsolicited(source, &response, io, writer)
                .await?;
            return Ok(ReadResponseAction::Ignore);
        }

        if source.link != destination.link {
            tracing::warn!(
                "Received response from {} while expecting response from {}",
                source.link,
                destination.link
            );
            return Ok(ReadResponseAction::Ignore);
        }

        if response.header.control.seq != seq {
            tracing::warn!(
                "response with seq: {} doesn't match expected seq: {}",
                response.header.control.seq.value(),
                seq.value()
            );
            return Ok(ReadResponseAction::Ignore);
        }

        state.fragments = state
            .fragments
            .checked_add(1)
            .filter(|count| *count <= state.max_fragments)
            .ok_or(TaskError::ReadResponseLimit)?;
        state.bytes = state
            .bytes
            .checked_add(response.raw_objects.len() + 4)
            .filter(|bytes| *bytes <= state.max_bytes)
            .ok_or(TaskError::ReadResponseLimit)?;
        state
            .lifetime
            .admit()
            .map_err(|_| TaskError::ReadInterrupted)?;

        // now do validations

        if response.header.control.fir && !is_first {
            return Err(TaskError::UnexpectedFir);
        }

        if !response.header.control.fir && is_first {
            return Err(TaskError::NeverReceivedFir);
        }

        if !response.header.control.fin && !response.header.control.con {
            return Err(TaskError::NonFinWithoutCon);
        }

        if response.header.iin.has_bad_request_error() {
            return Err(TaskError::RejectedByIin2(response.header.iin));
        }

        let association = self.associations.get_mut(destination.link)?;
        association.process_iin(response.header.iin);
        let context = crate::master::ReadContext::new(
            state.deadline.into_std(),
            state.lifetime.cancellation().clone(),
        );
        task.process_response(association, response.header, response.objects?, &context)
            .await?;

        if response.header.control.con {
            self.confirm_solicited(io, destination, seq, writer, &state.lifetime)
                .await?;
        }

        if response.header.control.fin {
            Ok(ReadResponseAction::Complete)
        } else {
            Ok(ReadResponseAction::ReadNext)
        }
    }

    fn get_next_task(&mut self) -> Next<AssociationTask> {
        self.associations.next_task()
    }
}

// Unsolicited processing
impl MasterSession {
    async fn handle_fragment_while_idle(
        &mut self,
        io: &mut PhysLayer,
        writer: &mut TransportWriter,
        source: FragmentAddr,
        response: Response<'_>,
    ) -> Result<(), RunError> {
        if response.header.function.is_unsolicited() {
            self.handle_unsolicited(source, &response, io, writer)
                .await
                .map_err(|error| match error {
                    TaskError::Link(link) => RunError::Link(link),
                    _ => RunError::Stop(StopReason::Shutdown),
                })?;
        } else {
            tracing::warn!(
                "unexpected response with sequence: {}",
                response.header.control.seq.value()
            )
        }

        Ok(())
    }

    async fn handle_unsolicited(
        &mut self,
        source: FragmentAddr,
        response: &Response<'_>,
        io: &mut PhysLayer,
        writer: &mut TransportWriter,
    ) -> Result<(), TaskError> {
        let association = match self.associations.get_mut(source.link).ok() {
            Some(x) => x,
            None => {
                tracing::warn!(
                    "received unsolicited response from unknown address: {}",
                    source.link
                );
                return Ok(());
            }
        };

        association.process_iin(response.header.iin);

        let valid = association.handle_unsolicited_response(response).await?;

        // Send confirmation if required and wasn't ignored
        if valid && response.header.control.con {
            self.confirm_unsolicited(io, source, response.header.control.seq, writer)
                .await?;
        }

        Ok(())
    }
}

// Sending methods
impl MasterSession {
    async fn confirm_solicited(
        &mut self,
        io: &mut PhysLayer,
        dest: FragmentAddr,
        seq: Sequence,
        writer: &mut TransportWriter,
        lifetime: &crate::util::lifetime::RequestLifetime,
    ) -> Result<(), LinkError> {
        let mut cursor = self.tx_buffer.write_cursor();
        write::confirm_solicited(seq, &mut cursor)?;
        writer
            .write(
                io,
                self.decode_level,
                dest,
                cursor.written(),
                Some(lifetime),
            )
            .await?;
        Ok(())
    }

    async fn confirm_unsolicited(
        &mut self,
        io: &mut PhysLayer,
        dest: FragmentAddr,
        seq: Sequence,
        writer: &mut TransportWriter,
    ) -> Result<(), LinkError> {
        let mut cursor = self.tx_buffer.write_cursor();
        write::confirm_unsolicited(seq, &mut cursor)?;

        writer
            .write(io, self.decode_level, dest, cursor.written(), None)
            .await?;
        Ok(())
    }

    fn format_request<U>(
        &mut self,
        addr: FragmentAddr,
        request: &U,
    ) -> Result<(Sequence, usize), TaskError>
    where
        U: RequestWriter,
    {
        let association = self.associations.get_mut(addr.link)?;
        let seq = association.increment_seq();
        let mut cursor = self.tx_buffer.write_cursor();
        let mut header =
            write::start_request(ControlField::request(seq), request.function(), &mut cursor)?;
        request.write(&mut header)?;
        Ok((seq, cursor.written().len()))
    }

    async fn send_request<U>(
        &mut self,
        io: &mut PhysLayer,
        addr: FragmentAddr,
        request: &U,
        writer: &mut TransportWriter,
        lifetime: Option<&crate::util::lifetime::RequestLifetime>,
    ) -> Result<Sequence, TaskError>
    where
        U: RequestWriter,
    {
        let (seq, length) = self.format_request(addr, request)?;
        let payload = self.tx_buffer.get(length).ok_or(TaskError::WriteError)?;
        writer
            .write(io, self.decode_level, addr, payload, lifetime)
            .await?;
        Ok(seq)
    }
}

// Link status stuff
impl MasterSession {
    async fn run_link_status_task(
        &mut self,
        io: &mut PhysLayer,
        destination: FragmentAddr,
        writer: &mut TransportWriter,
        reader: &mut TransportReader,
    ) -> Result<(), TaskError> {
        // Send link status request
        tracing::info!("sending link status request (for {})", destination.link);
        writer
            .send_link_status_request(io, self.decode_level, destination)
            .await?;

        loop {
            let timeout = self.associations.get_timeout(destination.link)?;
            // Wait for something on the link
            tokio::select! {
                _ = tokio::time::sleep_until(timeout.deadline_from_now()) => {
                    tracing::warn!("no response within timeout: {}", timeout);
                    return Err(TaskError::ResponseTimeout);
                }
                x = reader.read(io, self.decode_level) => {
                    x?;
                    match reader.pop_response() {
                        Some(TransportResponse::Response(addr, response)) => {
                            self.notify_link_activity(addr.link);
                            self.handle_fragment_while_idle(io, writer, addr, response).await?;
                            return Err(TaskError::UnexpectedResponseHeaders);
                        }
                        Some(TransportResponse::LinkLayerMessage(msg)) => {
                            self.notify_link_activity(msg.source);
                            return Ok(());
                        }
                        Some(TransportResponse::Error(_)) => return Err(TaskError::UnexpectedResponseHeaders),
                        None => continue,
                    }
                }
                y = self.process_message(true) => {
                    y?; // unless shutdown, proceed to next event
                }
            }
        }
    }

    fn notify_link_activity(&mut self, source: EndpointAddress) {
        if let Ok(association) = self.associations.get_mut(source) {
            association.on_link_activity();
        }
    }
}

enum NextStep {
    Continue(NonReadTask),
    Complete(Sequence),
}
