use opcua_types::admission::shared::SharedDecoded;
use opcua_types::Error;

use tokio::{pin, select};
use tracing::info;

use crate::session_identity::SessionIdentity;
use crate::transport::{Connector, SecureChannelEventLoop, TransportPollResult};
use opcua_types::StatusCode;

use super::Session;

/// This struct manages the task of connecting to the server.
/// It will only make a single attempt, so whatever is calling it is responsible for retries.
pub(super) struct SessionConnector {
    inner: SharedDecoded<Session>,
}

/// When the session connects to the server, this describes
/// how that happened, whether a new session was created, or an old session was reactivated.
#[derive(Debug, Clone)]
pub enum SessionConnectMode {
    /// A new session was created with session ID given by the inner [`SessionIdentity`]
    NewSession(SessionIdentity),
    /// An old session was reactivated with session ID given by the inner [`SessionIdentity`]
    ReactivatedSession(SessionIdentity),
}

impl SessionConnector {
    pub(super) fn new(session: SharedDecoded<Session>) -> Self {
        Self { inner: session }
    }

    pub(super) async fn try_connect<T: Connector>(
        &self,
        connector: &T,
    ) -> Result<(SecureChannelEventLoop<T::Transport>, SessionConnectMode), Error> {
        self.connect_and_activate(connector).await
    }

    async fn connect_and_activate<T: Connector>(
        &self,
        connector: &T,
    ) -> Result<(SecureChannelEventLoop<T::Transport>, SessionConnectMode), Error> {
        let close_deadline = std::time::Instant::now()
            .checked_add(self.inner.request_timeout)
            .ok_or(StatusCode::BadTimeout)?;
        let mut event_loop = self.inner.channel.connect_no_retry(connector).await?;

        let activate_fut = self.ensure_and_activate_session();
        pin!(activate_fut);

        let res = loop {
            select! {
                r = event_loop.poll() => {
                    if let TransportPollResult::Closed(c) = r {
                        return Err(Error::new(c,"Transport closed while activating session"));
                    }
                },
                r = &mut activate_fut => break r,
            }
        };

        let id = match res {
            Ok(id) => id,
            Err(e) => {
                if let Err(error) = self.inner.channel.close_channel(close_deadline).await {
                    tracing::warn!(status = %error.status(), "Activation cleanup could not send channel close");
                }
                if tokio::time::timeout_at(close_deadline.into(), async {
                    loop {
                        if matches!(event_loop.poll().await, TransportPollResult::Closed(_)) {
                            break;
                        }
                    }
                })
                .await
                .is_err()
                {
                    tracing::warn!("Activation cleanup exhausted its original deadline");
                }
                drop(event_loop);

                return Err(e);
            }
        };

        Ok((event_loop, id))
    }

    async fn ensure_and_activate_session(&self) -> Result<SessionConnectMode, Error> {
        let should_create_session = !self.inner.channel.has_session();

        if should_create_session {
            self.inner.create_session().await?;
        }

        let reconnect = match self.inner.activate_session().await {
            Err(status_code) if !should_create_session => {
                info!(
                    "Session activation failed on reconnect, error = {}, creating a new session",
                    status_code
                );
                self.inner.retire_server_session();
                let id = self.inner.create_session().await?;
                self.inner.activate_session().await?;
                SessionConnectMode::NewSession(id)
            }
            Err(e) => return Err(e),
            Ok(_) => {
                let session_id = self
                    .inner
                    .channel
                    .server_session()
                    .ok_or(StatusCode::BadSessionIdInvalid)?;
                if should_create_session {
                    SessionConnectMode::NewSession(session_id)
                } else {
                    SessionConnectMode::ReactivatedSession(session_id)
                }
            }
        };

        if self.inner.recreate_subscriptions
            && matches!(&reconnect, SessionConnectMode::NewSession(_))
        {
            self.inner.transfer_subscriptions_from_old_session().await?;
        }

        Ok(reconnect)
    }
}
