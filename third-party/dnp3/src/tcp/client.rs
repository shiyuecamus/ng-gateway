use crate::app::{Listener, Shutdown};
use crate::tcp::{
    ClientConnectionHandler, ClientState, ConnectionInfo, EndpointInner, PostConnectionHandler,
};
use crate::util::phys::PhysLayer;
use crate::util::session::{Enabled, RunError, Session, StopReason};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpSocket;
#[cfg(feature = "unstable")]
use {crate::util::shutdown::until_cancelled, tokio_util::sync::CancellationToken};

pub(crate) struct ClientTask {
    session: Session,
    connect_handler: Box<dyn ClientConnectionHandler>,
    post_connection: PostConnectionHandler,
    listener: Box<dyn Listener<ClientState>>,
}

impl ClientTask {
    pub(crate) fn new(
        session: Session,
        connect_handler: Box<dyn ClientConnectionHandler>,
        post_connection: PostConnectionHandler,
        listener: Box<dyn Listener<ClientState>>,
    ) -> Self {
        Self {
            connect_handler,
            post_connection,
            session,
            listener,
        }
    }

    pub(crate) async fn run(&mut self) {
        let _ = self.run_impl().await;
        self.listener.update(ClientState::Shutdown).get().await;
    }

    #[cfg(feature = "unstable")]
    /// One physical connection per owner; the external supervisor owns retries.
    pub(crate) async fn run_single_connection(&mut self, stop: Option<&CancellationToken>) {
        let connect = async {
            if self.session.enabled() == Enabled::No {
                self.listener.update(ClientState::Disabled).get().await;
                self.session.wait_for_enabled().await.ok()?;
            }
            self.listener.update(ClientState::Connecting).get().await;
            self.connect().await.ok().map(|(physical, _, _)| physical)
        };
        if let Some(Some(mut physical)) = until_cancelled(stop, connect).await {
            let session = async {
                self.listener.update(ClientState::Connected).get().await;
                self.session.run(&mut physical).await
            };
            if matches!(
                until_cancelled(stop, session).await,
                None | Some(RunError::Stop(_))
            ) {
                physical.close_tls().await;
            }
        }
        let _ = until_cancelled(stop, async {
            self.listener.update(ClientState::Shutdown).get().await;
        })
        .await;
    }

    async fn run_impl(&mut self) -> Result<(), Shutdown> {
        loop {
            if self.session.enabled() == Enabled::No {
                self.listener.update(ClientState::Disabled).get().await;
                self.session.wait_for_enabled().await?;
            }
            if let Err(StopReason::Shutdown) = self.run_connection().await {
                return Err(Shutdown);
            }
        }
    }

    async fn run_connection(&mut self) -> Result<(), StopReason> {
        loop {
            self.run_one_connection().await?;
        }
    }

    async fn run_one_connection(&mut self) -> Result<(), StopReason> {
        self.listener.update(ClientState::Connecting).get().await;

        match self.connect().await {
            Ok((phys, addr, hostname)) => {
                self.listener.update(ClientState::Connected).get().await;
                self.run_phys(phys, addr, hostname).await
            }
            Err(delay) => {
                tracing::info!("waiting {} ms to retry connection", delay.as_millis());
                self.listener
                    .update(ClientState::WaitAfterFailedConnect(delay))
                    .get()
                    .await;
                self.session.wait_for_retry(delay).await
            }
        }
    }

    async fn connect(&mut self) -> Result<(PhysLayer, SocketAddr, Option<Arc<String>>), Duration> {
        loop {
            let conn_info = self.connect_handler.next()?;
            let settings = conn_info.settings;
            if let Some((phys, addr, hostname)) = self.connect_to_endpoint(conn_info).await {
                if let Some(master_address) = settings.master_address {
                    self.session.change_master_address(master_address);
                }

                self.connect_handler
                    .connected(addr, hostname.as_ref().map(|x| x.as_str()));
                return Ok((phys, addr, hostname));
            }
        }
    }

    async fn connect_to_endpoint(
        &mut self,
        info: ConnectionInfo,
    ) -> Option<(PhysLayer, SocketAddr, Option<Arc<String>>)> {
        match info.endpoint.inner {
            EndpointInner::Address(addr) => self
                .connect_to_addr(addr, info.timeout, info.local_endpoint, None)
                .await
                .map(|x| (x, addr, None)),
            EndpointInner::Hostname(hostname) => {
                match tokio::net::lookup_host(hostname.as_str()).await {
                    Ok(addrs) => {
                        for addr in addrs {
                            if let Some(x) = self
                                .connect_to_addr(
                                    addr,
                                    info.timeout,
                                    info.local_endpoint,
                                    Some(hostname.as_str()),
                                )
                                .await
                            {
                                return Some((x, addr, Some(hostname.clone())));
                            }
                        }
                        None
                    }
                    Err(err) => {
                        tracing::warn!("Unable to resolve: '{hostname}', err: {err}");
                        self.connect_handler.resolution_failed(hostname.as_str());
                        None
                    }
                }
            }
        }
    }

    async fn connect_to_addr(
        &mut self,
        addr: SocketAddr,
        timeout: Option<Duration>,
        local_endpoint: Option<SocketAddr>,
        hostname: Option<&str>,
    ) -> Option<PhysLayer> {
        let result = if addr.is_ipv4() {
            TcpSocket::new_v4()
        } else {
            TcpSocket::new_v6()
        };

        let socket = match result {
            Ok(x) => x,
            Err(err) => {
                tracing::warn!("unable to create socket: {}", err);
                return None;
            }
        };

        if let Some(local) = local_endpoint {
            if let Err(err) = socket.bind(local) {
                tracing::warn!("unable to bind socket to {}: {}", local, err);
                return None;
            }
        }

        match hostname {
            None => tracing::info!("connecting to {addr}"),
            Some(host) => tracing::info!("connecting to {addr} ({host})"),
        }
        self.connect_handler.connecting(addr, hostname);

        let fut = socket.connect(addr);
        let result = match timeout {
            None => fut.await,
            Some(timeout) => match tokio::time::timeout(timeout, fut).await {
                Ok(x) => x,
                Err(_) => {
                    self.connect_handler.connect_failed(addr, hostname);
                    tracing::warn!(
                        "unable to connect to {} within timeout of {:?}",
                        addr,
                        timeout
                    );
                    return None;
                }
            },
        };

        let stream = match result {
            Ok(x) => x,
            Err(err) => {
                tracing::warn!("failed to connect to {}: {}", addr, err);
                return None;
            }
        };

        crate::tcp::configure_client(&stream);

        let phys = match self.post_connection.post_connect(stream, &addr).await {
            Some(x) => x,
            None => {
                return None;
            }
        };

        tracing::info!("connected to {}", addr);

        Some(phys)
    }

    async fn run_phys(
        &mut self,
        mut phys: PhysLayer,
        addr: SocketAddr,
        hostname: Option<Arc<String>>,
    ) -> Result<(), StopReason> {
        match self.session.run(&mut phys).await {
            RunError::Stop(s) => {
                phys.close_tls().await;
                Err(s)
            }
            RunError::Link(err) => {
                tracing::warn!("connection to {addr} failed: {err}");
                let hostname = hostname.as_ref().map(|x| x.as_str());
                let reconnect_delay = self.connect_handler.disconnected(addr, hostname);

                self.listener
                    .update(ClientState::WaitAfterDisconnect(reconnect_delay))
                    .get()
                    .await;

                if !reconnect_delay.is_zero() {
                    tracing::warn!("waiting {reconnect_delay:?} to reconnect");
                    self.session.wait_for_retry(reconnect_delay).await?;
                }

                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::{parse::options::ParseOptions, ConnectStrategy, NullListener},
        link::{reader::LinkModes, EndpointAddress, LinkErrorMode},
        outstation::{
            database::EventBufferConfig, task::OutstationTask, DefaultControlHandler,
            OutstationApplication, OutstationConfig, OutstationInformation,
        },
        tcp::EndpointList,
        util::phys::PhysAddr,
    };
    use tokio::{io::AsyncReadExt, net::TcpListener};

    struct Application;
    impl OutstationApplication for Application {}
    struct Information;
    impl OutstationInformation for Information {}

    #[tokio::test]
    async fn outstation_client_retains_reconnect_while_master_attempts_retire(
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let config = OutstationConfig::new(
            EndpointAddress::try_new(1024)?,
            EndpointAddress::try_new(1)?,
            EventBufferConfig::all_types(0),
        );
        let (native, handle) = OutstationTask::create(
            Enabled::Yes,
            LinkModes::stream(LinkErrorMode::Close),
            ParseOptions::default(),
            config,
            PhysAddr::None,
            Box::new(Application),
            Box::new(Information),
            DefaultControlHandler::create(),
        );
        let delay = Duration::from_millis(1);
        let mut client = ClientTask::new(
            Session::outstation(native),
            EndpointList::single(listener.local_addr()?.to_string())
                .into_connect_handler(ConnectStrategy::new(delay, delay, delay)),
            PostConnectionHandler::Tcp,
            NullListener::create(),
        );
        let task = tokio::spawn(async move { client.run().await });
        let (first, _) = tokio::time::timeout(Duration::from_secs(1), listener.accept()).await??;
        drop(first);
        let (mut second, _) =
            tokio::time::timeout(Duration::from_secs(1), listener.accept()).await??;
        drop(handle);
        tokio::time::timeout(Duration::from_secs(1), task).await??;
        tokio::time::timeout(Duration::from_secs(1), async {
            let mut buffer = [0; 256];
            let mut received = 0;
            loop {
                let bytes = second.read(&mut buffer).await?;
                if bytes == 0 {
                    return Ok::<_, std::io::Error>(());
                }
                received += bytes;
                assert!(received <= 4096);
            }
        })
        .await??;
        Ok(())
    }
}
