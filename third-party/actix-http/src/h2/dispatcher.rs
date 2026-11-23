use std::{
    cmp,
    error::Error as StdError,
    future::Future,
    marker::PhantomData,
    net,
    pin::{pin, Pin},
    rc::Rc,
    task::{Context, Poll},
};

use actix_codec::{AsyncRead, AsyncWrite};
use actix_service::Service;
use actix_utils::future::poll_fn;
use bytes::{Bytes, BytesMut};
use futures_core::ready;
use h2::{
    server::{Connection, SendResponse},
    Ping, PingPong,
};
use pin_project_lite::pin_project;
use tokio::time::{sleep, Sleep};

use crate::{
    body::{BodySize, BoxBody, MessageBody},
    config::ServiceConfig,
    header::{HeaderValue, CONTENT_LENGTH, DATE},
    service::HttpFlow,
    Extensions, Method, OnConnectData, Payload, Request, Response, ResponseHead,
};

const CHUNK_SIZE: usize = 16_384;

pin_project! {
    /// Dispatcher for HTTP/2 protocol.
    pub struct Dispatcher<T, S, B, X, U> {
        flow: Rc<HttpFlow<S, X, U>>,
        connection: Connection<T, Bytes>,
        conn_data: Option<Rc<Extensions>>,
        config: ServiceConfig,
        peer_addr: Option<net::SocketAddr>,
        ping_pong: Option<H2PingPong>,
        _phantom: PhantomData<B>
    }
}

impl<T, S, B, X, U> Dispatcher<T, S, B, X, U>
where
    T: AsyncRead + AsyncWrite + Unpin,
{
    pub(crate) fn new(
        mut conn: Connection<T, Bytes>,
        flow: Rc<HttpFlow<S, X, U>>,
        config: ServiceConfig,
        peer_addr: Option<net::SocketAddr>,
        conn_data: OnConnectData,
        timer: Option<Pin<Box<Sleep>>>,
    ) -> Self {
        let ping_pong = config.keep_alive().duration().map(|dur| H2PingPong {
            timer: timer
                .map(|mut timer| {
                    // reuse timer slot if it was initialized for handshake
                    timer.as_mut().reset((config.now() + dur).into());
                    timer
                })
                .unwrap_or_else(|| Box::pin(sleep(dur))),
            in_flight: false,
            ping_pong: conn.ping_pong().unwrap(),
        });

        Self {
            flow,
            config,
            peer_addr,
            connection: conn,
            conn_data: conn_data.0.map(Rc::new),
            ping_pong,
            _phantom: PhantomData,
        }
    }
}

struct H2PingPong {
    /// Handle to send ping frames from the peer.
    ping_pong: PingPong,

    /// True when a ping has been sent and is waiting for a reply.
    in_flight: bool,

    /// Timeout for pong response.
    timer: Pin<Box<Sleep>>,
}

impl<T, S, B, X, U> Future for Dispatcher<T, S, B, X, U>
where
    T: AsyncRead + AsyncWrite + Unpin,

    S: Service<Request>,
    S::Error: Into<Response<BoxBody>>,
    S::Future: 'static,
    S::Response: Into<Response<B>>,

    B: MessageBody,
{
    type Output = Result<(), crate::error::DispatchError>;

    #[inline]
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();

        loop {
            match Pin::new(&mut this.connection).poll_accept(cx)? {
                Poll::Ready(Some((req, tx))) => {
                    let (parts, body) = req.into_parts();
                    let payload = crate::h2::Payload::new(body);
                    let pl = Payload::H2 { payload };
                    let mut req = Request::with_payload(pl);
                    let head_req = parts.method == Method::HEAD;

                    let head = req.head_mut();
                    head.uri = parts.uri;
                    head.method = parts.method;
                    head.version = parts.version;
                    head.headers = parts.headers.into();
                    head.peer_addr = this.peer_addr;

                    req.conn_data.clone_from(&this.conn_data);

                    let fut = this.flow.service.call(req);
                    let config = this.config.clone();

                    // multiplex request handling with spawn task
                    tokio::task::spawn_local(async move {
                        // resolve service call and send response.
                        let res = match fut.await {
                            Ok(res) => handle_response(res.into(), tx, config, head_req).await,
                            Err(err) => {
                                let res: Response<BoxBody> = err.into();
                                handle_response(res, tx, config, head_req).await
                            }
                        };

                        // log error.
                        if let Err(err) = res {
                            match err {
                                DispatchError::SendResponse(err) => {
                                    tracing::trace!("Error sending response: {err:?}");
                                }
                                DispatchError::SendData(err) => {
                                    tracing::warn!("Send data error: {err:?}");
                                }
                                DispatchError::ResponseBody(err) => {
                                    tracing::error!("Response payload stream error: {err:?}");
                                }
                                DispatchError::HeaderPreparation(kind) => {
                                    tracing::warn!(?kind, "Response header preparation failed");
                                }
                            }
                        }
                    });
                }
                Poll::Ready(None) => return Poll::Ready(Ok(())),

                Poll::Pending => match this.ping_pong.as_mut() {
                    Some(ping_pong) => loop {
                        if ping_pong.in_flight {
                            // When there is an in-flight ping-pong, poll pong and keep-alive
                            // timer. On successful pong received, update keep-alive timer to
                            // determine the next timing of ping pong.
                            match ping_pong.ping_pong.poll_pong(cx)? {
                                Poll::Ready(_) => {
                                    ping_pong.in_flight = false;

                                    let dead_line = this.config.keep_alive_deadline().unwrap();
                                    ping_pong.timer.as_mut().reset(dead_line.into());
                                }
                                Poll::Pending => {
                                    return ping_pong.timer.as_mut().poll(cx).map(|_| Ok(()));
                                }
                            }
                        } else {
                            // When there is no in-flight ping-pong, keep-alive timer is used to
                            // wait for next timing of ping-pong. Therefore, at this point it serves
                            // as an interval instead.
                            ready!(ping_pong.timer.as_mut().poll(cx));

                            ping_pong.ping_pong.send_ping(Ping::opaque())?;

                            let dead_line = this.config.keep_alive_deadline().unwrap();
                            ping_pong.timer.as_mut().reset(dead_line.into());

                            ping_pong.in_flight = true;
                        }
                    },
                    None => return Poll::Pending,
                },
            }
        }
    }
}

enum DispatchError {
    SendResponse(h2::Error),
    SendData(h2::Error),
    ResponseBody(Box<dyn StdError>),
    HeaderPreparation(std::io::ErrorKind),
}

async fn handle_response<B>(
    res: Response<B>,
    mut tx: SendResponse<Bytes>,
    config: ServiceConfig,
    head_req: bool,
) -> Result<(), DispatchError>
where
    B: MessageBody,
{
    let (mut res, body) = res.replace_body(());
    // Keep publication authority with the original response until preparation
    // succeeds. A failed response may already have executed business work, so
    // INTERNAL_ERROR must not imply that retrying the request is safe.
    let mut size = body.size();
    let mut prepared = match res.head_mut().try_take_http2_response(config, &mut size) {
        Ok(prepared) => prepared,
        Err(error) => {
            tx.send_reset(h2::Reason::INTERNAL_ERROR);
            drop(body);
            drop(res);
            return Err(DispatchError::HeaderPreparation(error.kind()));
        }
    };
    let owner = res.head_mut().output_owner.take();
    if let Some(owner) = owner {
        prepared.extensions_mut().insert(owner);
    }
    let eof_or_head = size.is_eof() || head_req;

    // send response head and return on eof.
    let mut stream = tx
        .send_response(prepared, eof_or_head)
        .map_err(DispatchError::SendResponse)?;

    if eof_or_head {
        return Ok(());
    }

    let mut body = pin!(body);

    // poll response body and send chunks to client
    while let Some(res) = poll_fn(|cx| body.as_mut().poll_next(cx)).await {
        let mut chunk = res.map_err(|err| DispatchError::ResponseBody(err.into()))?;

        'send: loop {
            let chunk_size = cmp::min(chunk.len(), CHUNK_SIZE);

            // reserve enough space and wait for stream ready.
            stream.reserve_capacity(chunk_size);

            match poll_fn(|cx| stream.poll_capacity(cx)).await {
                // No capacity left. drop body and return.
                None => return Ok(()),

                Some(Err(err)) => return Err(DispatchError::SendData(err)),

                Some(Ok(cap)) => {
                    // split chunk to writeable size and send to client
                    let len = chunk.len();
                    let bytes = chunk.split_to(cmp::min(len, cap));

                    stream
                        .send_data(bytes, false)
                        .map_err(DispatchError::SendData)?;

                    // Current chuck completely sent. break send loop and poll next one.
                    if chunk.is_empty() {
                        break 'send;
                    }
                }
            }
        }
    }

    // response body streaming finished. send end of stream and return.
    stream
        .send_data(Bytes::new(), true)
        .map_err(DispatchError::SendData)?;

    Ok(())
}

impl ResponseHead {
    /// Take native headers into an H2 response without reconstructing their storage.
    /// The caller retires the original body before publication authority on error.
    fn try_take_http2_response(
        &mut self,
        config: ServiceConfig,
        size: &mut BodySize,
    ) -> std::io::Result<http::Response<()>> {
        let mut skip_len = size != &BodySize::Stream;
        let mut res = http::Response::new(());
        *res.status_mut() = self.status;
        *res.version_mut() = http::Version::HTTP_2;
        let mut previous_name = None;
        for (name, value) in self.headers.drain() {
            if name.is_some() {
                previous_name = name;
            }
            let name = previous_name
                .as_ref()
                .ok_or(std::io::ErrorKind::InvalidData)?;
            res.headers_mut()
                .try_append(name, value)
                .map_err(|_| std::io::ErrorKind::InvalidData)?;
        }

        match self.status {
            http::StatusCode::NO_CONTENT
            | http::StatusCode::CONTINUE
            | http::StatusCode::PROCESSING => *size = BodySize::None,
            http::StatusCode::SWITCHING_PROTOCOLS => {
                skip_len = true;
                *size = BodySize::Stream;
            }
            _ => {}
        }
        for name in [
            "connection",
            "transfer-encoding",
            "upgrade",
            "keep-alive",
            "proxy-connection",
        ] {
            res.headers_mut().remove(name);
        }
        if skip_len {
            res.headers_mut().remove(CONTENT_LENGTH);
        }
        match size {
            BodySize::None | BodySize::Stream => {}
            BodySize::Sized(0) => {
                res.headers_mut()
                    .try_insert(CONTENT_LENGTH, HeaderValue::from_static("0"))
                    .map_err(|_| std::io::ErrorKind::InvalidData)?;
            }
            BodySize::Sized(len) => {
                let mut buf = itoa::Buffer::new();
                let value = buf
                    .format(*len)
                    .parse::<HeaderValue>()
                    .map_err(|_| std::io::ErrorKind::InvalidData)?;
                res.headers_mut()
                    .try_insert(CONTENT_LENGTH, value)
                    .map_err(|_| std::io::ErrorKind::InvalidData)?;
            }
        }
        if !res.headers().contains_key(DATE) {
            let mut bytes = BytesMut::with_capacity(29);
            config.write_date_header_value(&mut bytes);
            let value = HeaderValue::from_maybe_shared(bytes.freeze())
                .map_err(|_| std::io::ErrorKind::InvalidData)?;
            res.headers_mut()
                .try_insert(DATE, value)
                .map_err(|_| std::io::ErrorKind::InvalidData)?;
        }
        Ok(res)
    }
}

#[cfg(test)]
mod header_data_tests {
    use super::{BodySize, HeaderValue, ResponseHead, ServiceConfig, CONTENT_LENGTH, DATE};
    use http::{header::SET_COOKIE, StatusCode};
    use ng_gateway_runtime::{admission::ByteBudget, allocation::mutable::Mutable};
    use std::io;

    #[actix_rt::test]
    async fn preparation_preserves_values_and_filters_hop_headers() -> io::Result<()> {
        let mut head = ResponseHead::new(StatusCode::OK);
        head.headers
            .append(SET_COOKIE, HeaderValue::from_static("one=1"));
        head.headers
            .append(SET_COOKIE, HeaderValue::from_static("two=2"));
        head.headers.insert(
            DATE,
            HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT"),
        );
        head.headers.insert(
            "connection"
                .parse()
                .map_err(|_| io::ErrorKind::InvalidData)?,
            HeaderValue::from_static("keep-alive"),
        );
        let prepared =
            head.try_take_http2_response(ServiceConfig::default(), &mut BodySize::Sized(0))?;
        assert!(head.headers.is_empty());
        assert_eq!(prepared.headers()[CONTENT_LENGTH], "0");
        assert!(!prepared.headers().contains_key("connection"));
        assert!(prepared
            .headers()
            .get_all(SET_COOKIE)
            .iter()
            .map(HeaderValue::as_bytes)
            .eq([b"one=1".as_slice(), b"two=2".as_slice()]));
        Ok(())
    }

    #[actix_rt::test]
    async fn preparation_retains_real_header_data_through_last_native_alias() -> io::Result<()> {
        let original = ByteBudget::try_new(65536)?;
        let baseline = original.used_bytes();
        let mut name = Mutable::with_capacity(&original, 32)?;
        name.extend(b"x-original-data")?;
        let name = http::header::HeaderName::from_lowercase_owned(name.freeze())
            .map_err(|_| io::ErrorKind::InvalidData)?;
        let mut value = Mutable::with_capacity(&original, 64)?;
        value.extend(b"actual original header value")?;
        let value = HeaderValue::from_maybe_shared(value.freeze())
            .map_err(|_| io::ErrorKind::InvalidData)?;
        let mut head = ResponseHead::new(StatusCode::OK);
        head.headers.insert(name, value);
        head.headers.insert(
            DATE,
            HeaderValue::from_static("Wed, 21 Oct 2015 07:28:00 GMT"),
        );
        let pressure = original
            .reserve(original.limit() - original.used_bytes())
            .ok_or(io::ErrorKind::OutOfMemory)?;
        let prepared =
            head.try_take_http2_response(ServiceConfig::default(), &mut BodySize::Sized(0))?;
        assert_eq!(
            prepared.headers()["x-original-data"],
            "actual original header value"
        );
        let alias = prepared.headers()["x-original-data"].clone();
        drop(head);
        assert_eq!(original.used_bytes(), original.limit());
        drop(prepared);
        drop(pressure);
        assert!(original.used_bytes() > baseline);
        drop(alias);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }
}
