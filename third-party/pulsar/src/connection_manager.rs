use std::{
    collections::HashMap,
    fmt::Write as _,
    hash::{Hash, Hasher},
    io,
    mem::size_of,
    sync::Arc,
    time::{Duration, Instant},
};

use bytes::Bytes;
use futures::{channel::oneshot, lock::Mutex};
use parking_lot::Mutex as CacheMutex;
use rand::Rng;
use url::Url;

use crate::{
    connection::Connection,
    error::ConnectionError,
    executor::{Executor, PayloadAdmission},
    message::admit_metadata,
    Certificate,
};

/// holds connection information for a broker
#[derive(Debug, Clone, Hash, PartialEq, Eq)]
pub struct BrokerAddress {
    /// URL we're using for connection (can be the proxy's URL)
    pub url: Url,
    /// pulsar URL for the broker we're actually contacting
    /// this must follow the IP:port format
    pub broker_url: String,
    /// true if we're connecting through a proxy
    pub proxy: bool,
}

/// One retained address shared by cache entries, connection attempts and the DNS job.
pub(crate) struct BrokerRoute {
    pub(crate) address: BrokerAddress,
    _owner: Option<Bytes>,
}

impl BrokerRoute {
    pub(crate) fn new(
        dial: &Url,
        target: &Url,
        default_port: u16,
        proxy: bool,
        admission: Option<&PayloadAdmission>,
    ) -> Result<Arc<Self>, ConnectionError> {
        let host = target.host_str().ok_or(ConnectionError::NotFound)?;
        let port = target.port().unwrap_or(default_port);
        let overflow = || io::Error::from(io::ErrorKind::OutOfMemory);
        // A colon and at most five decimal digits follow the existing host.
        let capacity = host.len().checked_add(6).ok_or_else(overflow)?;
        let owner = admit_metadata(admission, || {
            dial.as_str()
                .len()
                .checked_add(capacity)?
                .checked_add(size_of::<Self>())
        })?;
        let mut broker_url = String::new();
        broker_url
            .try_reserve_exact(capacity)
            .map_err(|_| overflow())?;
        write!(&mut broker_url, "{host}:{port}").map_err(io::Error::other)?;
        Ok(Arc::new(Self {
            address: BrokerAddress {
                url: dial.clone(),
                broker_url,
                proxy,
            },
            _owner: owner,
        }))
    }

    pub(crate) fn proxy_target(&self) -> Option<&str> {
        self.address
            .proxy
            .then_some(self.address.broker_url.as_str())
    }
}

impl PartialEq for BrokerRoute {
    fn eq(&self, other: &Self) -> bool {
        self.address == other.address
    }
}

impl Eq for BrokerRoute {}

impl Hash for BrokerRoute {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.address.hash(state);
    }
}

/// configuration for reconnection exponential back off
#[derive(Debug, Clone)]
pub struct ConnectionRetryOptions {
    /// minimum delay between connection retries
    pub min_backoff: Duration,
    /// maximum delay between reconnection retries
    pub max_backoff: Duration,
    /// maximum number of connection retries
    pub max_retries: u32,
    /// time limit to establish a connection
    pub connection_timeout: Duration,
    /// keep-alive interval for each broker connection
    pub keep_alive: Duration,
    /// maximum idle time before a connection is eligible for cleanup
    pub connection_max_idle: Duration,
}

impl Default for ConnectionRetryOptions {
    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    fn default() -> Self {
        ConnectionRetryOptions {
            min_backoff: Duration::from_millis(10),
            max_backoff: Duration::from_secs(30),
            max_retries: 12u32,
            connection_timeout: Duration::from_secs(10),
            keep_alive: Duration::from_secs(60),
            connection_max_idle: Duration::from_secs(120),
        }
    }
}

/// configuration for Pulsar operation retries
#[derive(Debug, Clone)]
pub struct OperationRetryOptions {
    /// time limit to receive an answer to a Pulsar operation
    pub operation_timeout: Duration,
    /// delay between operation retries after a ServiceNotReady error
    pub retry_delay: Duration,
    /// maximum number of operation retries. None indicates infinite retries
    pub max_retries: Option<u32>,
}

impl Default for OperationRetryOptions {
    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    fn default() -> Self {
        OperationRetryOptions {
            operation_timeout: Duration::from_secs(30),
            retry_delay: Duration::from_secs(5),
            max_retries: None,
        }
    }
}

impl OperationRetryOptions {
    pub fn allow_retry(&self, current: u32) -> bool {
        self.max_retries.is_none() || current < self.max_retries.unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_allow_retry_no_max_retries() {
        let options = OperationRetryOptions {
            operation_timeout: Duration::from_secs(30),
            retry_delay: Duration::from_secs(5),
            max_retries: None,
        };

        // If max_retries is None, it should always allow retries
        assert!(options.allow_retry(0));
        assert!(options.allow_retry(100));
        assert!(options.allow_retry(u32::MAX));
    }

    #[test]
    fn test_allow_retry_with_max_retries() {
        let options = OperationRetryOptions {
            operation_timeout: Duration::from_secs(30),
            retry_delay: Duration::from_secs(5),
            max_retries: Some(3),
        };

        // If max_retries is set to 3, we allow retries for current < 3
        assert!(options.allow_retry(0)); // current < 3
        assert!(options.allow_retry(2)); // current < 3
        assert!(!options.allow_retry(3)); // current == 3
        assert!(!options.allow_retry(4)); // current > 3
    }

    #[test]
    fn test_allow_retry_max_retries_is_zero() {
        let options = OperationRetryOptions {
            operation_timeout: Duration::from_secs(30),
            retry_delay: Duration::from_secs(5),
            max_retries: Some(0),
        };

        // If max_retries is 0, it should not allow any retries
        assert!(!options.allow_retry(0)); // current == 0
        assert!(!options.allow_retry(1)); // current > 0
    }
}

/// configuration for TLS connections
#[derive(Debug, Clone)]
pub struct TlsOptions {
    /// contains a list of PEM encoded certificates
    pub certificate_chain: Option<Vec<u8>>,

    /// allow insecure TLS connection if set to true
    ///
    /// defaults to *false*
    pub allow_insecure_connection: bool,

    /// whether hostname verification is enabled when insecure TLS connection is allowed
    ///
    /// defaults to *true*
    pub tls_hostname_verification_enabled: bool,
}

impl Default for TlsOptions {
    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    fn default() -> Self {
        Self {
            certificate_chain: None,
            allow_insecure_connection: false,
            tls_hostname_verification_enabled: true,
        }
    }
}

enum ConnectionStatus<Exe: Executor> {
    Connected {
        conn: Arc<Connection<Exe>>,
        last_used: Instant,
    },
    Connecting(Vec<oneshot::Sender<Arc<Connection<Exe>>>>),
}

type Connections<Exe> = CacheMutex<HashMap<Arc<BrokerRoute>, ConnectionStatus<Exe>>>;

/// A canceled leader must retire the route and wake the coalesced waiters.
struct ConnectionAttempt<'a, Exe: Executor> {
    connections: &'a Connections<Exe>,
    broker: &'a Arc<BrokerRoute>,
    active: bool,
}

impl<Exe: Executor> ConnectionAttempt<'_, Exe> {
    fn finish(mut self, conn: &Arc<Connection<Exe>>) {
        let previous = self.connections.lock().insert(
            Arc::clone(self.broker),
            ConnectionStatus::Connected {
                conn: Arc::clone(conn),
                last_used: Instant::now(),
            },
        );
        self.active = false;
        if let Some(ConnectionStatus::Connecting(waiters)) = previous {
            for waiter in waiters {
                let _ = waiter.send(Arc::clone(conn));
            }
        }
    }
}

impl<Exe: Executor> Drop for ConnectionAttempt<'_, Exe> {
    fn drop(&mut self) {
        if self.active {
            let attempt = self.connections.lock().remove(self.broker);
            drop(attempt);
        }
    }
}

/// Look up broker addresses for topics and partitioned topics
///
/// The ConnectionManager object provides a single interface to start
/// interacting with a cluster. It will automatically follow redirects
/// or use a proxy, and aggregate broker connections
#[derive(Clone)]
pub struct ConnectionManager<Exe: Executor> {
    base_route: Arc<BrokerRoute>,
    pub(crate) auth: Option<Arc<Mutex<Box<dyn crate::authentication::Authentication>>>>,
    pub(crate) executor: Arc<Exe>,
    connections: Arc<Connections<Exe>>,
    connection_retry_options: ConnectionRetryOptions,
    pub(crate) operation_retry_options: OperationRetryOptions,
    pub(crate) tls_options: TlsOptions,
    certificate_chain: Vec<Certificate>,
    outbound_channel_size: usize,
    pub(crate) max_frame_bytes: Option<usize>,
    request_limits: Option<crate::RequestLimits>,
    pub(crate) payload_admission: Option<PayloadAdmission>,
}

impl<Exe: Executor> ConnectionManager<Exe> {
    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub async fn new(
        url: String,
        auth: Option<Arc<Mutex<Box<dyn crate::authentication::Authentication>>>>,
        connection_retry: Option<ConnectionRetryOptions>,
        operation_retry_options: OperationRetryOptions,
        tls: Option<TlsOptions>,
        outbound_channel_size: usize,
        max_frame_bytes: Option<usize>,
        request_limits: Option<crate::RequestLimits>,
        executor: Arc<Exe>,
    ) -> Result<Self, ConnectionError> {
        crate::frame_codec::FrameCodec::new(max_frame_bytes, None)?;
        let connection_retry_options = connection_retry.unwrap_or_default();
        let tls_options = tls.unwrap_or_default();
        let url = Url::parse(&url)
            .map_err(|e| {
                error!("error parsing URL: {:?}", e);
                ConnectionError::NotFound
            })
            .and_then(|url| {
                url.host_str().ok_or_else(|| {
                    error!("missing host for URL: {:?}", url);
                    ConnectionError::NotFound
                })?;
                Ok(url)
            })?;

        let certificate_chain = match tls_options.certificate_chain.as_ref() {
            None => vec![],
            Some(certificate_chain) => {
                let mut v = vec![];
                let certificates =
                    pem::parse_many(certificate_chain).map_err(std::io::Error::other)?;

                for cert in certificates.iter().rev() {
                    #[cfg(any(feature = "tokio-runtime", feature = "async-std-runtime"))]
                    v.push(Certificate::from_der(cert.contents()).map_err(std::io::Error::other)?);

                    #[cfg(all(
                        any(
                            feature = "tokio-rustls-runtime-aws-lc-rs",
                            feature = "async-std-rustls-runtime-aws-lc-rs",
                        ),
                        not(any(feature = "tokio-runtime", feature = "async-std-runtime"))
                    ))]
                    v.push(Certificate::from(cert.contents().to_vec()));
                }
                v
            }
        };

        if let Some(auth) = auth.clone() {
            auth.lock().await.initialize().await?;
        }

        let payload_admission = executor.payload_admission();
        let base_route = BrokerRoute::new(&url, &url, 6650, false, payload_admission.as_ref())?;
        drop(url);
        let manager = ConnectionManager {
            base_route,
            auth,
            executor,
            connections: Arc::new(CacheMutex::new(HashMap::new())),
            connection_retry_options,
            operation_retry_options,
            tls_options,
            certificate_chain,
            outbound_channel_size,
            max_frame_bytes,
            request_limits,
            payload_admission,
        };
        manager.get_base_connection().await?;
        Ok(manager)
    }

    pub(crate) fn base_route(&self) -> &Arc<BrokerRoute> {
        &self.base_route
    }

    /// get an active Connection from a broker address
    ///
    /// creates a connection if not available
    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub async fn get_base_connection(&self) -> Result<Arc<Connection<Exe>>, ConnectionError> {
        self.get_connection(&self.base_route).await
    }

    /// get an active Connection from a broker address
    ///
    /// creates a connection if not available
    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub(crate) async fn get_connection(
        &self,
        broker: &Arc<BrokerRoute>,
    ) -> Result<Arc<Connection<Exe>>, ConnectionError> {
        let rx = {
            let mut connections = self.connections.lock();
            match connections.get_mut(broker) {
                Some(ConnectionStatus::Connected { conn, last_used }) if conn.is_valid() => {
                    *last_used = Instant::now();
                    return Ok(Arc::clone(conn));
                }
                Some(ConnectionStatus::Connecting(waiters)) => {
                    waiters.retain(|waiter| !waiter.is_canceled());
                    let (tx, rx) = oneshot::channel();
                    waiters.push(tx);
                    Some(rx)
                }
                _ => {
                    // A replaced entry must carry the new attempt's route owner.
                    connections.remove(broker);
                    connections
                        .insert(Arc::clone(broker), ConnectionStatus::Connecting(Vec::new()));
                    None
                }
            }
        };

        if let Some(rx) = rx {
            return rx.await.map_err(|_| ConnectionError::Canceled);
        }

        let attempt = ConnectionAttempt {
            connections: &self.connections,
            broker,
            active: true,
        };
        let conn = self.connect(broker).await?;
        attempt.finish(&conn);
        Ok(conn)
    }

    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    async fn connect(
        &self,
        broker: &Arc<BrokerRoute>,
    ) -> Result<Arc<Connection<Exe>>, ConnectionError> {
        let mut current_backoff;
        let mut current_retries = 0u32;

        let start = std::time::Instant::now();
        let conn = loop {
            match Connection::new(
                Arc::clone(broker),
                self.auth.clone(),
                &self.certificate_chain,
                self.tls_options.allow_insecure_connection,
                self.tls_options.tls_hostname_verification_enabled,
                self.connection_retry_options.connection_timeout,
                self.operation_retry_options.operation_timeout,
                self.outbound_channel_size,
                self.max_frame_bytes,
                self.request_limits,
                self.executor.clone(),
            )
            .await
            {
                Ok(c) => break c,
                Err(e) if e.establish_retryable() => {
                    if current_retries >= self.connection_retry_options.max_retries {
                        return Err(e);
                    }

                    let jitter = rand::thread_rng().gen_range(0..10);
                    current_backoff = std::cmp::min(
                        self.connection_retry_options.min_backoff
                            * 2u32.saturating_pow(current_retries),
                        self.connection_retry_options.max_backoff,
                    ) + self.connection_retry_options.min_backoff * jitter;
                    current_retries += 1;

                    trace!(
                        "current retries: {}, current_backoff(pow = {}): {}ms",
                        current_retries,
                        2u32.pow(current_retries - 1),
                        current_backoff.as_millis()
                    );
                    error!(
                        "connection error, retrying connection to {} after {}ms",
                        broker.address.url,
                        current_backoff.as_millis()
                    );
                    self.executor.delay(current_backoff).await;
                }
                Err(e) => {
                    return Err(e);
                }
            }
        };
        let connection_id = conn.id();
        if let Some(url) = broker.proxy_target() {
            info!(
                "Connected n°{} to {} via proxy {} in {}ms",
                connection_id,
                url,
                broker.address.url,
                (std::time::Instant::now() - start).as_millis()
            );
        } else {
            info!(
                "Connected n°{} to {} in {}ms",
                connection_id,
                broker.address.url,
                (std::time::Instant::now() - start).as_millis()
            );
        }
        let c = Arc::new(conn);

        // set up client heartbeats for the connection
        let weak_conn = Arc::downgrade(&c);
        let mut interval = self
            .executor
            .interval(self.connection_retry_options.keep_alive);
        let res = self.executor.spawn(Box::pin(async move {
            use crate::futures::StreamExt;
            while let Some(()) = interval.next().await {
                let Some(strong_conn) = weak_conn.upgrade() else {
                    debug!(
                        "connection {} was dropped, stopping keepalive task",
                        connection_id
                    );
                    break;
                };
                if !strong_conn.is_valid() {
                    debug!(
                        "connection {} is not valid anymore, stopping keepalive task",
                        connection_id
                    );
                    break;
                }
                let broker_url = strong_conn.url();
                if let Some(url) = strong_conn.route().proxy_target() {
                    trace!(
                        "will ping connection {} to {} via proxy {}",
                        connection_id,
                        url,
                        broker_url
                    );
                } else {
                    trace!("will ping connection {} to {}", connection_id, broker_url);
                }
                if let Err(e) = strong_conn.sender().send_ping().await {
                    error!(
                        "could not ping connection {} to the server at {}: {}",
                        connection_id, broker_url, e
                    );
                }
            }
        }));
        if res.is_err() {
            error!("the executor could not spawn the keepalive future");
            return Err(ConnectionError::Shutdown);
        }

        Ok(c)
    }

    /// tests that all connections are valid and still used
    #[cfg_attr(feature = "telemetry", tracing::instrument(skip_all))]
    pub(crate) fn check_connections(&self) {
        trace!("cleaning invalid or unused connections");
        self.connections
            .lock()
            .retain(|broker, ref mut connection| match connection {
                ConnectionStatus::Connecting(_) => {
                    trace!("Retaining connection in `Connecting` state");
                    true
                }
                ConnectionStatus::Connected { conn, last_used } => {
                    let max_idle = self.connection_retry_options.connection_max_idle;
                    let idle_time = last_used.elapsed();
                    let recently_used = idle_time < max_idle;
                    let strong_count = Arc::strong_count(conn);
                    let is_valid = conn.is_valid();

                    // Keep connection if valid AND (actively held OR recently used)
                    // This allows periodic use (like topic refresh) while cleaning up truly abandoned connections
                    let should_retain = is_valid && (strong_count > 1 || recently_used);

                    trace!(
                        "checking broker {} connection {}, is_valid: {}, strong_count: {}, idle_time: {:?}, max_idle: {:?}, recently_used: {}",
                        broker.address.url,
                        conn.id(),
                        is_valid,
                        strong_count,
                        idle_time,
                        max_idle,
                        recently_used
                    );
                    if !should_retain {
                        info!(
                            "Removing {} connection {} to {} (max_idle: {:?}, idle_time: {:?})",
                            if is_valid { "unused" } else { "invalid" },
                            conn.id(),
                            broker.address.url,
                            max_idle,
                            idle_time
                        );
                    }
                    should_retain
                }
            });
    }
}
