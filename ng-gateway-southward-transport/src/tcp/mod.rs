//! Bounded endpoint establishment with a retained native resolver completion owner.

use ng_gateway_sdk::{
    admission::{task::TaskSet, ByteBudget},
    allocation::{PreparedShared, Shared},
    error::DriverError,
    southward::transport::{connect_tcp_metered, stream::MeteredStream, SouthwardTransportMeter},
};
use std::{
    error::Error as StdError,
    fmt::{self, Display, Formatter, Result as FmtResult, Write},
    io::{Error as IoError, ErrorKind as StdErrorKind, Result as StdResult},
    mem,
    net::{IpAddr, Ipv6Addr, SocketAddr, SocketAddrV6, ToSocketAddrs},
    str as std_str,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, LazyLock,
    },
    time::{Duration, Instant},
};
use tokio::{
    net::TcpStream,
    runtime::{Handle, PreparedBlockingTask},
    sync::{Mutex, Semaphore},
    time,
};
use tokio_util::sync::CancellationToken;

/// A literal address or a validated, fixed-width hostname with its original port.
#[derive(Clone, Copy, Debug)]
pub struct Endpoint {
    /// Numeric literals bypass native resolution entirely.
    address: Option<SocketAddr>,
    /// Fixed resolution input; empty for numeric literals.
    name: Name,
    /// Original remote service port.
    port: u16,
}

/// ASCII presentation copied before crossing the blocking boundary.
#[derive(Clone, Copy, Debug)]
struct Name {
    /// Fixed input backing; unused bytes are zero.
    bytes: [u8; Endpoint::MAX_HOST_BYTES],
    /// Number of meaningful presentation bytes.
    len: u8,
}

impl Default for Name {
    fn default() -> Self {
        Self {
            bytes: [0; Endpoint::MAX_HOST_BYTES],
            len: 0,
        }
    }
}

impl Endpoint {
    /// Maximum ASCII host presentation, including brackets or a terminal DNS root dot.
    pub const MAX_HOST_BYTES: usize = 254;
}

impl TryFrom<(&str, u16)> for Endpoint {
    type Error = Error;

    fn try_from((host, port): (&str, u16)) -> Result<Self, Error> {
        if port == 0 {
            return Err(Error(Kind::Invalid("TCP port must be nonzero")));
        }
        if host.is_empty() || host.len() > Self::MAX_HOST_BYTES || !host.is_ascii() {
            return Err(Error(Kind::Invalid(
                "TCP host must contain 1..254 ASCII bytes",
            )));
        }
        let literal = host
            .strip_prefix('[')
            .and_then(|value| value.strip_suffix(']'))
            .unwrap_or(host);
        if let Ok(address) = literal.parse::<IpAddr>() {
            return Ok(Self {
                address: Some(SocketAddr::new(address, port)),
                name: Name::default(),
                port,
            });
        }
        if let Some((address, scope)) = literal.rsplit_once('%') {
            if let (Ok(address), Ok(scope)) = (address.parse::<Ipv6Addr>(), scope.parse::<u32>()) {
                return Ok(Self {
                    address: Some(SocketAddr::V6(SocketAddrV6::new(address, port, 0, scope))),
                    name: Name::default(),
                    port,
                });
            }
        }
        let scoped_name = literal.rsplit_once('%').is_some_and(|(address, scope)| {
            address.parse::<Ipv6Addr>().is_ok()
                && !scope.is_empty()
                && scope
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.'))
        });
        let name = if scoped_name { literal } else { host };
        let labels = name.strip_suffix('.').unwrap_or(name);
        if !scoped_name
            && (labels.len() > 253
                || labels.split('.').any(|label| {
                    label.is_empty()
                        || label.len() > 63
                        || label.starts_with('-')
                        || label.ends_with('-')
                        || !label
                            .bytes()
                            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                }))
        {
            return Err(Error(Kind::Invalid(
                "TCP hostname has an invalid DNS label",
            )));
        }
        let mut bytes = [0; Self::MAX_HOST_BYTES];
        bytes[..name.len()].copy_from_slice(name.as_bytes());
        let len = u8::try_from(name.len())
            .map_err(|_| Error(Kind::Invalid("TCP hostname exceeds its presentation bound")))?;
        Ok(Self {
            address: None,
            name: Name { bytes, len },
            port,
        })
    }
}

/// Compact transport failure; resolution diagnostics retain their original admitted owner.
#[derive(Debug)]
pub struct Error(Kind);

#[derive(Debug)]
/// Failure categories preserve admission and lifecycle semantics.
enum Kind {
    Invalid(&'static str),
    Capacity,
    Cancelled,
    Deadline,
    Resolution(Shared<Lookup>),
    Connect(IoError),
    Worker,
}

impl Display for Error {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        match &self.0 {
            Kind::Invalid(message) => output.write_str(message),
            Kind::Capacity => {
                output.write_str("TCP resolver count or original-domain data admission exhausted")
            }
            Kind::Cancelled => output.write_str("TCP endpoint establishment cancelled"),
            Kind::Deadline => {
                output.write_str("TCP endpoint establishment exceeded its original deadline")
            }
            Kind::Resolution(value) => write!(
                output,
                "TCP hostname resolution failed: {}",
                value.diagnostic
            ),
            Kind::Connect(error) => write!(output, "TCP endpoint connection failed: {error}"),
            Kind::Worker => {
                output.write_str("TCP resolver worker failed before native completion publication")
            }
        }
    }
}

impl StdError for Error {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match &self.0 {
            Kind::Connect(error) => Some(error),
            _ => None,
        }
    }
}

impl From<Error> for DriverError {
    fn from(error: Error) -> Self {
        match &error.0 {
            Kind::Invalid(_) => Self::ConfigurationError(error.to_string()),
            Kind::Capacity => Self::ResourceExhausted {
                resource: "TCP resolver count/data".into(),
            },
            Kind::Cancelled => Self::ServiceUnavailable,
            Kind::Deadline => Self::Timeout(Duration::ZERO),
            _ => Self::SessionError(error.to_string()),
        }
    }
}

/// A bounded native diagnostic preserves its first text and explicitly marks truncation.
#[derive(Debug)]
struct Diagnostic {
    /// UTF-8 prefix stored without native allocation ownership.
    bytes: [u8; 256],
    /// Length ending at a UTF-8 boundary.
    len: usize,
    /// The full native diagnostic exceeded fixed storage.
    truncated: bool,
}

impl Diagnostic {
    /// Copy formatted diagnostics without allocating project-owned variable storage.
    fn capture(source: impl Display) -> Self {
        let mut value = Self {
            bytes: [0; 256],
            len: 0,
            truncated: false,
        };
        if write!(&mut value, "{source}").is_err() {
            value.truncated = true;
        }
        value
    }
}

impl Write for Diagnostic {
    fn write_str(&mut self, text: &str) -> FmtResult {
        let remaining = self.bytes.len() - self.len;
        let mut count = remaining.min(text.len());
        while !text.is_char_boundary(count) {
            count -= 1;
        }
        self.bytes[self.len..self.len + count].copy_from_slice(&text.as_bytes()[..count]);
        self.len += count;
        self.truncated |= count != text.len();
        Ok(())
    }
}

impl Display for Diagnostic {
    fn fmt(&self, output: &mut Formatter<'_>) -> FmtResult {
        let text = std_str::from_utf8(&self.bytes[..self.len]).map_err(|_| fmt::Error)?;
        output.write_str(text)?;
        if self.truncated {
            output.write_str(" [truncated]")?;
        }
        Ok(())
    }
}

#[derive(Debug)]
/// Fixed candidates retain native order and never silently truncate.
struct Addresses {
    /// Occupied candidates form a prefix.
    values: [Option<SocketAddr>; Connector::MAX_ADDRESSES],
    /// Number of occupied candidates.
    len: usize,
}

/// Resolution state has no variable-sized or system-owned payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Found,
    Failed,
    Limited,
}

/// Fixed publication storage is admitted before native work, regardless of its result.
#[derive(Debug)]
struct Lookup {
    /// Exactly one semantic result selects the meaningful fields below.
    outcome: Outcome,
    /// Original ordered candidates, meaningful only for a successful result.
    addresses: Addresses,
    /// Bounded native text, meaningful only for a failed result.
    diagnostic: Diagnostic,
}

impl Lookup {
    /// Preserve an error in the same fixed publication layout as successful results.
    fn failed(error: impl Display) -> Self {
        Self {
            outcome: Outcome::Failed,
            addresses: Addresses {
                values: [None; Connector::MAX_ADDRESSES],
                len: 0,
            },
            diagnostic: Diagnostic::capture(error),
        }
    }

    /// No system-owned iterator or allocation crosses the native callback boundary.
    fn system(endpoint: Endpoint) -> Self {
        if endpoint.address.is_some() {
            return Self::failed("resolver was given a literal endpoint");
        }
        let name = endpoint.name;
        let host = match std_str::from_utf8(&name.bytes[..usize::from(name.len)]) {
            Ok(host) => host,
            Err(error) => return Self::failed(error),
        };
        let iterator = match (host, endpoint.port).to_socket_addrs() {
            Ok(iterator) => iterator,
            Err(error) => return Self::failed(error),
        };
        Self::collect(iterator)
    }

    /// Refuse oversized native results after destroying their original iterator.
    fn collect(iterator: impl IntoIterator<Item = SocketAddr>) -> Self {
        let mut result = Self {
            outcome: Outcome::Found,
            addresses: Addresses {
                values: [None; Connector::MAX_ADDRESSES],
                len: 0,
            },
            diagnostic: Diagnostic::capture(""),
        };
        for address in iterator {
            if result.addresses.len == result.addresses.values.len() {
                result.outcome = Outcome::Limited;
                return result;
            }
            result.addresses.values[result.addresses.len] = Some(address);
            result.addresses.len += 1;
        }
        if result.addresses.len == 0 {
            Self::failed("native resolver returned no addresses")
        } else {
            result
        }
    }
}

/// Actual queued and running calls share this loaded image limit.
static LOOKUP_LIMIT: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(Connector::MAX_LOOKUPS_PER_IMAGE)));

/// The connector owns every real lookup handle until completion or an actual shutdown join.
///
/// One queued/running/unreaped lookup is retained per connector, with at most four
/// queued/running native calls per loaded image. Project input/result storage is fixed
/// and admitted from the host's original domain. OS/NSS temporary allocations remain
/// native/unknown; these charges do not claim a process-wide native memory ceiling.
pub struct Connector {
    /// Original host allocation domain, including retained task and result storage.
    original: ByteBudget,
    /// Authoritative transport byte observer for the returned stream.
    meter: Arc<dyn SouthwardTransportMeter>,
    /// One actual handle, including abandoned or completed but unreaped work.
    lookups: Mutex<Option<TaskSet<StdResult<Shared<Lookup>>>>>,
    /// Native execution permission outlives cancellation of the caller.
    limiter: Arc<Semaphore>,
    /// Shutdown permanently closes endpoint admission.
    stopped: CancellationToken,
    /// A native worker panic remains observable during final shutdown.
    worker_failed: AtomicBool,
}

impl Connector {
    /// Fixed maximum exported address candidates; overflow is refused, never silently truncated.
    pub const MAX_ADDRESSES: usize = 16;
    /// Native DNS execution capacity is shared by connectors in this loaded image.
    pub const MAX_LOOKUPS_PER_IMAGE: usize = 4;

    /// Keep metering and future result storage in the actual host-provided original domain.
    pub fn new(original: ByteBudget, meter: Arc<dyn SouthwardTransportMeter>) -> Self {
        Self {
            original,
            meter,
            lookups: Mutex::new(None),
            limiter: Arc::clone(&LOOKUP_LIMIT),
            stopped: CancellationToken::new(),
            worker_failed: AtomicBool::new(false),
        }
    }

    /// Reject expired or revoked authority before admitting or publishing work.
    fn check(&self, deadline: Instant, cancel: &CancellationToken) -> Result<(), Error> {
        if self.stopped.is_cancelled() || cancel.is_cancelled() {
            return Err(Error(Kind::Cancelled));
        }
        if self.worker_failed.load(Ordering::Acquire) {
            return Err(Error(Kind::Worker));
        }
        if Instant::now() >= deadline {
            return Err(Error(Kind::Deadline));
        }
        Ok(())
    }

    /// Retain the real native handle even if its original requester disappears.
    async fn resolve_with<F>(
        &self,
        endpoint: Endpoint,
        deadline: Instant,
        cancel: &CancellationToken,
        resolve: F,
    ) -> Result<Shared<Lookup>, Error>
    where
        F: FnOnce(Endpoint) -> Lookup + Send + 'static,
    {
        self.check(deadline, cancel)?;
        let mut registry = self.lookups.try_lock().map_err(|_| Error(Kind::Capacity))?;
        self.check(deadline, cancel)?;
        if registry.is_none() {
            *registry = Some(TaskSet::new(&self.original, 1).map_err(|_| Error(Kind::Capacity))?);
        }
        let tasks = registry.as_mut().ok_or(Error(Kind::Worker))?;
        while let Some(previous) = tasks.try_join_next() {
            match previous {
                Ok(result) => {
                    tracing::debug!("Retired TCP resolution result discarded before new admission");
                    drop(result);
                }
                Err(error) if error.is_cancelled() => {}
                Err(_) => {
                    self.worker_failed.store(true, Ordering::Release);
                    return Err(Error(Kind::Worker));
                }
            }
        }
        if !tasks.is_empty() {
            return Err(Error(Kind::Capacity));
        }
        let permit = Arc::clone(&self.limiter)
            .try_acquire_owned()
            .map_err(|_| Error(Kind::Capacity))?;
        let prepared =
            PreparedShared::try_new(&self.original).map_err(|_| Error(Kind::Capacity))?;
        tasks
            .try_register(|budget| {
                let work = move || {
                    let _native_slot = permit;
                    prepared.initialize(resolve(endpoint))
                };
                let credit = budget
                    .reserve(mem::size_of_val(&work))
                    .ok_or(StdErrorKind::OutOfMemory)?;
                let task = PreparedBlockingTask::new(&Handle::current(), move || {
                    let _credit = credit;
                    work()
                });
                task.try_spawn().map_err(|(error, refused)| {
                    drop(refused);
                    error
                })
            })
            .map_err(|_| Error(Kind::Capacity))?;
        let completed = tokio::select! {
            biased;
            _ = self.stopped.cancelled() => return Err(Error(Kind::Cancelled)),
            _ = cancel.cancelled() => return Err(Error(Kind::Cancelled)),
            _ = time::sleep_until(deadline.into()) => return Err(Error(Kind::Deadline)),
            result = tasks.join_next() => result,
        };
        self.check(deadline, cancel)?;
        match completed {
            Some(Ok(Ok(value))) => match value.outcome {
                Outcome::Found => Ok(value),
                Outcome::Failed => Err(Error(Kind::Resolution(value))),
                Outcome::Limited => Err(Error(Kind::Capacity)),
            },
            Some(Ok(Err(_))) => Err(Error(Kind::Capacity)),
            _ => {
                self.worker_failed.store(true, Ordering::Release);
                Err(Error(Kind::Worker))
            }
        }
    }

    /// DNS and all numeric candidates consume the same original absolute establishment deadline.
    pub async fn connect(
        &self,
        endpoint: Endpoint,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Result<MeteredStream<TcpStream>, Error> {
        self.check(deadline, cancel)?;
        let resolved = if endpoint.address.is_none() {
            Some(
                self.resolve_with(endpoint, deadline, cancel, Lookup::system)
                    .await?,
            )
        } else {
            None
        };
        self.connect_candidates(endpoint, resolved, deadline, cancel)
            .await
    }

    /// Try every admitted candidate under the original authority and deadline.
    async fn connect_candidates(
        &self,
        endpoint: Endpoint,
        resolved: Option<Shared<Lookup>>,
        deadline: Instant,
        cancel: &CancellationToken,
    ) -> Result<MeteredStream<TcpStream>, Error> {
        let mut first_error = None;
        for index in 0..Self::MAX_ADDRESSES {
            self.check(deadline, cancel)?;
            let address = match (endpoint.address, &resolved) {
                (Some(address), _) if index == 0 => Some(address),
                (None, Some(value)) if value.outcome == Outcome::Found => {
                    value.addresses.values[index]
                }
                (None, Some(_)) => return Err(Error(Kind::Worker)),
                _ => None,
            };
            let Some(address) = address else { break };
            let result = tokio::select! {
                biased;
                _ = self.stopped.cancelled() => return Err(Error(Kind::Cancelled)),
                _ = cancel.cancelled() => return Err(Error(Kind::Cancelled)),
                _ = time::sleep_until(deadline.into()) => return Err(Error(Kind::Deadline)),
                result = connect_tcp_metered(address, Arc::clone(&self.meter)) => result,
            };
            match result {
                Ok(stream) => {
                    self.check(deadline, cancel)?;
                    return Ok(stream);
                }
                Err(error) if first_error.is_none() => first_error = Some(error),
                // Keep the first endpoint failure while still trying later admitted candidates.
                Err(_) => {}
            }
        }
        Err(Error(Kind::Connect(
            first_error.unwrap_or_else(|| StdErrorKind::AddrNotAvailable.into()),
        )))
    }

    /// Cancel admission and join actual native completion; a dropped waiter retains all handles.
    pub async fn shutdown(&self) -> Result<(), Error> {
        self.stopped.cancel();
        let mut registry = self.lookups.lock().await;
        if let Some(tasks) = registry.as_mut() {
            tasks.abort_all();
            while let Some(result) = tasks.join_next().await {
                if result.is_err_and(|error| error.is_panic()) {
                    self.worker_failed.store(true, Ordering::Release);
                }
            }
            tasks.close().map_err(|_| Error(Kind::Worker))?;
        }
        if self.worker_failed.load(Ordering::Acquire) {
            return Err(Error(Kind::Worker));
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../tests/unit/tcp.rs"]
mod tests;
