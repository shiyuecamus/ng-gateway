//! Original-authority native waits and bounded borrowed systemd reply/event decoding.

use super::{Action, Reason, Unit};
use futures::StreamExt;
use ng_gateway_domain::{
    error::network::ApJobResult, settings::NetworkServiceSettings, web::input::RequestInput,
};
use ng_gateway_runtime::admission::{output::Output, ByteLease};
use std::{
    future::{poll_fn, Future},
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    num::NonZeroUsize,
    task::Poll,
    time::{Duration, Instant},
};
use tokio::time;
use zbus::{
    fdo::Error as FdoError, message::Type, zvariant::DeserializeValue, AsyncDrop, Connection,
    Error as ZbusError, MatchRule, Message, MessageStream, ObjectPath, Result as ZbusResult,
};

/// Native service/method/path identity is fixed and cannot be supplied by HTTP input.
pub(super) const DESTINATION: &str = "org.freedesktop.systemd1";
pub(super) const PATH: &str = "/org/freedesktop/systemd1";
pub(super) const INTERFACE: &str = "org.freedesktop.systemd1.Manager";

/// Fixed states replace retained arbitrary native strings and fabricated inactive fallbacks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum State {
    /// An actual running unit.
    Active,
    /// A known stopped unit.
    Inactive,
    /// A known failed unit is not an active setup owner.
    Failed,
    /// A known transition cannot be claimed as terminal activation/retirement.
    Transition,
}

/// Observation preserves both unit state and any preexisting job that cannot be claimed.
#[derive(Clone, Copy)]
pub(super) struct Snapshot {
    /// Actual ActiveState, including transition/failure.
    pub state: State,
    /// A nonzero preexisting job is a busy boundary, not a new caller's ownership.
    pub job: u32,
}

/// Bounded scalar completion records do not retain native messages after parsing.
#[derive(Clone, Copy)]
struct Event {
    id: u32,
    unit: Unit,
    result: ApJobResult,
}

/// One captured original clock covers every method, signal and postcondition check.
pub(super) struct Scope<'a> {
    context: &'a RequestInput<()>,
    owner: Output,
    deadline: Instant,
    cleanup_deadline: Instant,
    maximum: usize,
}

impl<'a> Scope<'a> {
    /// Check the actual original domain before receiving work or renewing any deadline.
    pub(super) fn receive(
        context: &'a RequestInput<()>,
        settings: &NetworkServiceSettings,
    ) -> StdResult<Self> {
        context.check()?;
        let owner = context.origin().output_owner()?;
        if !context
            .origin()
            .allocation_budget()
            .is_same_domain(owner.allocation_budget())
        {
            return Err(StdErrorKind::InvalidInput.into());
        }
        let deadline = context
            .origin()
            .received_at()
            .checked_add(Duration::from_millis(settings.timeout_ms))
            .ok_or(StdErrorKind::InvalidInput)?;
        let deadline = context
            .origin()
            .deadline()
            .map_or(deadline, |earlier| earlier.min(deadline));
        let cleanup_deadline = deadline
            .checked_add(Duration::from_millis(settings.cleanup_timeout_ms))
            .ok_or(StdErrorKind::InvalidInput)?;
        let value = Self {
            context,
            owner,
            deadline,
            cleanup_deadline,
            maximum: settings.max_response_bytes,
        };
        value.check(false).map_err(|reason| match reason {
            Reason::Input(kind) => IoError::from(kind),
            _ => StdErrorKind::TimedOut.into(),
        })?;
        Ok(value)
    }

    /// Preaccepted compensation uses only its captured grace; new business always checks authority.
    pub(super) fn check(&self, cleanup: bool) -> Result<(), Reason> {
        if !cleanup {
            self.context
                .check()
                .map_err(|error| Reason::Input(error.kind()))?;
            self.owner
                .check_output()
                .map_err(|error| Reason::Input(error.kind()))?;
        }
        if Instant::now()
            >= if cleanup {
                self.cleanup_deadline
            } else {
                self.deadline
            }
        {
            return Err(Reason::Deadline);
        }
        Ok(())
    }

    /// Every actual pending native wait observes revocation and the same absolute clock.
    pub(super) async fn wait<T>(
        &self,
        future: impl Future<Output = T>,
        cleanup: bool,
    ) -> Result<T, Reason> {
        self.check(cleanup)?;
        let deadline = if cleanup {
            self.cleanup_deadline
        } else {
            self.deadline
        };
        let value = tokio::select! {
            biased;
            stopped=poll_fn(|cx| {
                if cleanup {return Poll::Pending;}
                match self.owner.poll_output(cx) {Ok(())=>Poll::Pending,Err(error)=>Poll::Ready(error)}
            })=>return Err(Reason::Input(stopped.kind())),
            ()=time::sleep_until(deadline.into())=>return Err(Reason::Deadline),
            value=future=>value,
        };
        self.check(cleanup)?;
        Ok(value)
    }

    /// The public complete-body bound precedes a business variant decode or owned data copy.
    fn message(&self, message: &Message, peer: Option<&str>, cleanup: bool) -> Result<(), Reason> {
        self.check(cleanup)?;
        if message.body().len() > self.maximum {
            return Err(Reason::OutputLimit);
        }
        if let Some(peer) = peer {
            if message.header().sender().map(|value| value.as_str()) != Some(peer) {
                return Err(Reason::PeerChanged);
            }
        }
        Ok(())
    }

    /// Native errors remain typed; a large error reply is not copied into an application diagnostic.
    fn error(&self, error: ZbusError) -> Reason {
        if let ZbusError::FDO(native) = &error {
            return match native.as_ref() {
                FdoError::AccessDenied(text) | FdoError::AuthFailed(text) => {
                    if text.len() > self.maximum {
                        Reason::OutputLimit
                    } else {
                        Reason::Denied
                    }
                }
                FdoError::NameHasNoOwner(text)
                | FdoError::ServiceUnknown(text)
                | FdoError::NoServer(text) => {
                    if text.len() > self.maximum {
                        Reason::OutputLimit
                    } else {
                        Reason::PeerChanged
                    }
                }
                _ => Reason::Bus,
            };
        }
        if let ZbusError::MethodError(name, _, message) = &error {
            if message.body().len() > self.maximum {
                return Reason::OutputLimit;
            }
            return match name.as_str() {
                "org.freedesktop.DBus.Error.AccessDenied"
                | "org.freedesktop.DBus.Error.AuthFailed"
                | "org.freedesktop.systemd1.AccessDenied" => Reason::Denied,
                "org.freedesktop.systemd1.NoSuchUnit" | "org.freedesktop.systemd1.LoadFailed" => {
                    Reason::Missing
                }
                "org.freedesktop.DBus.Error.NameHasNoOwner"
                | "org.freedesktop.DBus.Error.ServiceUnknown" => Reason::PeerChanged,
                _ => Reason::Bus,
            };
        }
        Reason::Bus
    }
}

/// One borrowed connection has one bounded AP signal receiver and one original native scope.
pub(super) struct Bus<'a> {
    pub scope: Scope<'a>,
    connection: &'a Connection,
    peer: String,
    stream: Option<MessageStream>,
    early: [Option<Event>; 64],
    event_capacity: usize,
    /// Actual peer-name backing and configured receiver capacity retire after native fields.
    _credit: ByteLease,
}

impl<'a> Bus<'a> {
    /// Admit variable application receiving before creating a native match or control method.
    pub(super) fn receive(
        context: &'a RequestInput<()>,
        connection: &'a Connection,
        settings: &NetworkServiceSettings,
    ) -> StdResult<Self> {
        let scope = Scope::receive(context, settings)?;
        let capacity = settings
            .max_response_bytes
            .checked_mul(
                settings
                    .max_pending_events
                    .checked_add(2)
                    .ok_or(StdErrorKind::OutOfMemory)?,
            )
            .and_then(|bytes| bytes.checked_add(255))
            .ok_or(StdErrorKind::OutOfMemory)?;
        let credit = context
            .origin()
            .allocation_budget()
            .reserve(capacity)
            .ok_or(StdErrorKind::OutOfMemory)?;
        let mut peer = String::new();
        peer.try_reserve_exact(255)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if peer.capacity() != 255 {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        Ok(Self {
            scope,
            connection,
            peer,
            stream: None,
            early: [None; 64],
            event_capacity: settings.max_pending_events,
            _credit: credit,
        })
    }

    /// Freeze the actual service owner; control never silently moves to a replacement peer.
    pub(super) async fn identify(&mut self) -> Result<(), Reason> {
        if !self.peer.is_empty() {
            return Ok(());
        }
        let reply = self
            .scope
            .wait(
                self.connection.call_method(
                    Some("org.freedesktop.DBus"),
                    "/org/freedesktop/DBus",
                    Some("org.freedesktop.DBus"),
                    "GetNameOwner",
                    &(DESTINATION,),
                ),
                false,
            )
            .await?
            .map_err(|error| self.scope.error(error))?;
        self.scope.message(&reply, None, false)?;
        let body = reply.body();
        let name: &str = body.deserialize().map_err(|_| Reason::Malformed)?;
        if name.is_empty() || name.len() > 255 || !name.starts_with(':') {
            return Err(Reason::Malformed);
        }
        self.peer.push_str(name);
        Ok(())
    }

    /// A later well-known-name replacement cannot authorize another control send to either peer.
    async fn ensure_owner(&self, cleanup: bool) -> Result<(), Reason> {
        let reply = self
            .scope
            .wait(
                self.connection.call_method(
                    Some("org.freedesktop.DBus"),
                    "/org/freedesktop/DBus",
                    Some("org.freedesktop.DBus"),
                    "GetNameOwner",
                    &(DESTINATION,),
                ),
                cleanup,
            )
            .await?
            .map_err(|error| self.scope.error(error))?;
        self.scope.message(&reply, None, cleanup)?;
        let body = reply.body();
        let name: &str = body.deserialize().map_err(|_| Reason::Malformed)?;
        if name != self.peer {
            return Err(Reason::PeerChanged);
        }
        Ok(())
    }

    /// Install the bounded match before Subscribe and before any actual job enqueue.
    pub(super) async fn listen(&mut self) -> Result<(), Reason> {
        self.identify().await?;
        if self.stream.is_some() {
            return Ok(());
        }
        let rule = MatchRule::builder()
            .msg_type(Type::Signal)
            .sender(self.peer.as_str())
            .path(PATH)
            .interface(INTERFACE)
            .member("JobRemoved")
            .build()
            .map_err(|_| Reason::Malformed)?;
        let maximum = NonZeroUsize::new(self.event_capacity).ok_or(Reason::EventLimit)?;
        let stream = self
            .scope
            .wait(
                MessageStream::for_match_rule(rule, self.connection, Some(maximum)),
                false,
            )
            .await?
            .map_err(|error| self.scope.error(error))?;
        self.stream = Some(stream);
        let result = self
            .scope
            .wait(
                self.connection.call_method(
                    Some(self.peer.as_str()),
                    PATH,
                    Some(INTERFACE),
                    "Subscribe",
                    &(),
                ),
                false,
            )
            .await?;
        match result {
            Ok(reply) => self.scope.message(&reply, Some(&self.peer), false),
            Err(ZbusError::MethodError(name, _, _))
                if name.as_str() == "org.freedesktop.systemd1.AlreadySubscribed" =>
            {
                Ok(())
            }
            Err(error) => Err(self.scope.error(error)),
        }
    }

    /// Unit paths are borrowed from complete bounded native replies, never retained uncharged.
    pub(super) async fn snapshot(&mut self, unit: Unit, cleanup: bool) -> Result<Snapshot, Reason> {
        if self.peer.is_empty() {
            self.identify().await?;
        }
        let path_reply = self
            .scope
            .wait(
                self.connection.call_method(
                    Some(self.peer.as_str()),
                    PATH,
                    Some(INTERFACE),
                    "GetUnit",
                    &(unit.name(),),
                ),
                cleanup,
            )
            .await?
            .map_err(|error| self.scope.error(error))?;
        self.scope.message(&path_reply, Some(&self.peer), cleanup)?;
        let path_body = path_reply.body();
        let path: ObjectPath<'_> = path_body.deserialize().map_err(|_| Reason::Malformed)?;
        let state_reply = self
            .scope
            .wait(
                self.connection.call_method(
                    Some(self.peer.as_str()),
                    path.as_str(),
                    Some("org.freedesktop.DBus.Properties"),
                    "Get",
                    &("org.freedesktop.systemd1.Unit", "ActiveState"),
                ),
                cleanup,
            )
            .await?
            .map_err(|error| self.scope.error(error))?;
        self.scope
            .message(&state_reply, Some(&self.peer), cleanup)?;
        let body = state_reply.body();
        let value: DeserializeValue<'_, &str> =
            body.deserialize().map_err(|_| Reason::Malformed)?;
        let state = match value.0 {
            "active" => State::Active,
            "inactive" => State::Inactive,
            "failed" => State::Failed,
            "activating" | "deactivating" | "reloading" | "maintenance" | "refreshing" => {
                State::Transition
            }
            _ => return Err(Reason::Malformed),
        };
        let job_reply = self
            .scope
            .wait(
                self.connection.call_method(
                    Some(self.peer.as_str()),
                    path.as_str(),
                    Some("org.freedesktop.DBus.Properties"),
                    "Get",
                    &("org.freedesktop.systemd1.Unit", "Job"),
                ),
                cleanup,
            )
            .await?
            .map_err(|error| self.scope.error(error))?;
        self.scope.message(&job_reply, Some(&self.peer), cleanup)?;
        let body = job_reply.body();
        let value: DeserializeValue<'_, (u32, ObjectPath<'_>)> =
            body.deserialize().map_err(|_| Reason::Malformed)?;
        if value.0 .0 == 0 {
            if value.0 .1.as_str() != "/" {
                return Err(Reason::Malformed);
            }
        } else if Self::job_id(value.0 .1.as_str()) != Some(value.0 .0) {
            return Err(Reason::Malformed);
        }
        Ok(Snapshot {
            state,
            job: value.0 .0,
        })
    }

    /// Accepted paths encode one positive canonical u32 job identifier, not arbitrary object names.
    fn job_id(path: &str) -> Option<u32> {
        let value = path.strip_prefix("/org/freedesktop/systemd1/job/")?;
        if value.is_empty()
            || value.starts_with('0')
            || !value.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        value.parse::<u32>().ok().filter(|id| *id != 0)
    }

    /// Decode fixed completion identity and result before dropping the actual native message.
    fn event(
        scope: &Scope<'_>,
        peer: &str,
        message: Message,
        cleanup: bool,
    ) -> Result<Option<Event>, Reason> {
        scope.message(&message, Some(peer), cleanup)?;
        let header = message.header();
        if message.message_type() != Type::Signal
            || header.path().map(|path| path.as_str()) != Some(PATH)
            || header.interface().map(|value| value.as_str()) != Some(INTERFACE)
            || header.member().map(|value| value.as_str()) != Some("JobRemoved")
        {
            return Err(Reason::Malformed);
        }
        let body = message.body();
        let (id, path, unit, result): (u32, ObjectPath<'_>, &str, &str) =
            body.deserialize().map_err(|_| Reason::Malformed)?;
        let Ok(unit) = Unit::try_from(unit) else {
            return Ok(None);
        };
        if Self::job_id(path.as_str()) != Some(id) {
            return Err(Reason::Malformed);
        }
        let result = match result {
            "done" => ApJobResult::Done,
            "canceled" => ApJobResult::Canceled,
            "timeout" => ApJobResult::Timeout,
            "failed" => ApJobResult::Failed,
            "dependency" => ApJobResult::Dependency,
            "skipped" => ApJobResult::Skipped,
            _ => return Err(Reason::Malformed),
        };
        Ok(Some(Event { id, unit, result }))
    }

    /// One early event buffer covers completion-before-ack without retaining any native messages.
    fn remember(
        early: &mut [Option<Event>; 64],
        capacity: usize,
        event: Event,
    ) -> Result<(), Reason> {
        if early[..capacity]
            .iter()
            .flatten()
            .any(|old| old.id == event.id && old.unit == event.unit)
        {
            return Err(Reason::Malformed);
        }
        let slot = early[..capacity]
            .iter_mut()
            .find(|slot| slot.is_none())
            .ok_or(Reason::EventLimit)?;
        *slot = Some(event);
        Ok(())
    }

    /// Acknowledge a queued method while concurrently receiving any legitimately early result.
    pub(super) async fn enqueue(
        &mut self,
        unit: Unit,
        action: Action,
        cleanup: bool,
    ) -> Result<u32, Reason> {
        self.ensure_owner(cleanup).await?;
        let method = match action {
            Action::Start => "StartUnit",
            Action::Stop => "StopUnit",
            Action::Restart => "RestartUnit",
            _ => return Err(Reason::Malformed),
        };
        let arguments = (unit.name(), "fail");
        let reply = self.connection.call_method(
            Some(self.peer.as_str()),
            PATH,
            Some(INTERFACE),
            method,
            &arguments,
        );
        tokio::pin!(reply);
        enum Incoming {
            Reply(ZbusResult<Message>),
            Event(Option<ZbusResult<Message>>),
        }
        loop {
            let stream = self.stream.as_mut().ok_or(Reason::Bus)?;
            let incoming=self.scope.wait(async {tokio::select! {value=&mut reply=>Incoming::Reply(value),value=stream.next()=>Incoming::Event(value)}},cleanup).await?;
            match incoming {
                Incoming::Reply(value) => {
                    let message = value.map_err(|error| self.scope.error(error))?;
                    self.scope.message(&message, Some(&self.peer), cleanup)?;
                    let body = message.body();
                    let path: ObjectPath<'_> = body.deserialize().map_err(|_| Reason::Malformed)?;
                    return Self::job_id(path.as_str()).ok_or(Reason::Malformed);
                }
                Incoming::Event(Some(Ok(message))) => {
                    if let Some(event) = Self::event(&self.scope, &self.peer, message, cleanup)? {
                        Self::remember(&mut self.early, self.event_capacity, event)?;
                    }
                }
                Incoming::Event(_) => return Err(Reason::Bus),
            }
        }
    }

    /// Only the acknowledged numeric/path/unit identity can terminate the waiting operation.
    pub(super) async fn completed(
        &mut self,
        unit: Unit,
        id: u32,
        cleanup: bool,
    ) -> Result<ApJobResult, Reason> {
        loop {
            if let Some(index) = self.early[..self.event_capacity]
                .iter()
                .position(|value| value.is_some_and(|event| event.id == id && event.unit == unit))
            {
                return self.early[index]
                    .take()
                    .map(|event| event.result)
                    .ok_or(Reason::Malformed);
            }
            let stream = self.stream.as_mut().ok_or(Reason::Bus)?;
            let message = self
                .scope
                .wait(stream.next(), cleanup)
                .await?
                .ok_or(Reason::Bus)?
                .map_err(|error| self.scope.error(error))?;
            if let Some(event) = Self::event(&self.scope, &self.peer, message, cleanup)? {
                Self::remember(&mut self.early, self.event_capacity, event)?;
            }
        }
    }

    /// Cancellation targets only the positively acknowledged native job, never all system jobs.
    pub(super) async fn cancel(&self, id: u32) -> Result<(), Reason> {
        let reply = self
            .scope
            .wait(
                self.connection.call_method(
                    Some(self.peer.as_str()),
                    PATH,
                    Some(INTERFACE),
                    "CancelJob",
                    &(id,),
                ),
                true,
            )
            .await?
            .map_err(|error| self.scope.error(error))?;
        self.scope.message(&reply, Some(&self.peer), true)
    }

    /// Await the public native match retirement future inside the already accepted cleanup scope.
    pub(super) async fn retire(&mut self) -> Result<(), Reason> {
        if let Some(stream) = self.stream.take() {
            self.scope.wait(stream.async_drop(), true).await?;
        }
        Ok(())
    }
}
