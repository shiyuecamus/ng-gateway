//! Cancellation-safe UACP receiver with inline fixed headers and admitted owned frame backing.

use super::{
    frame_buffer::FrameBuffer,
    tcp_codec::{Message, TcpCodec},
    tcp_types::MESSAGE_HEADER_LEN,
};
use futures_core::Stream;
use ng_gateway_runtime::admission::ByteBudget;
use opcua_types::{Error, StatusCode};
use std::{
    pin::Pin,
    task::{Context, Poll},
};
use tokio::io::{AsyncRead, ReadBuf};

/// Read one validated UACP frame directly into its final admitted backing.
/// A cancelled `next()` retains both byte progress and quota in this actual IO owner.
pub struct FrameReader<R> {
    /// Actual stream remains owned until the enclosing transport retires.
    reader: R,
    /// Pure frame validation/decoding and its original admission domain.
    codec: TcpCodec,
    /// Fixed declarations require no heap allocation or attacker-sized staging.
    header: [u8; MESSAGE_HEADER_LEN],
    /// Fixed-header bytes already read from the actual stream.
    header_filled: usize,
    /// Exactly admitted complete frame allocation, moved into the returned message.
    frame: Option<FrameBuffer>,
    /// Declared frame length, excluding optional following fixed-header storage.
    frame_size: usize,
    /// Bytes read into the current backing, including any following fixed-header prefix.
    filled: usize,
    /// EOF/failure is terminal; no later poll can resume a rejected frame.
    terminated: bool,
}

impl<R> FrameReader<R> {
    /// Construct only inline state; frame body allocation is admitted after fixed-header validation.
    pub fn new(reader: R, codec: TcpCodec) -> Self {
        Self {
            reader,
            codec,
            header: [0; MESSAGE_HEADER_LEN],
            header_filled: 0,
            frame: None,
            frame_size: 0,
            filled: 0,
            terminated: false,
        }
    }
    /// Mutate the actual negotiation contract without replacing the reader or its partial bytes.
    pub fn codec_mut(&mut self) -> &mut TcpCodec {
        &mut self.codec
    }
    /// Borrow the original aggregate domain for adjacent handshake work.
    pub fn allocation_budget(&self) -> &ByteBudget {
        self.codec.allocation_budget()
    }
    /// Borrow the actual stream for transport metering/inspection without detaching frame state.
    pub fn get_ref(&self) -> &R {
        &self.reader
    }
    /// Retire frame backing before returning its credit when the stream fails.
    fn fail(&mut self, error: Error) -> Poll<Option<Result<Message, Error>>> {
        self.terminated = true;
        self.frame = None;
        Poll::Ready(Some(Err(error)))
    }
}

impl<R: AsyncRead + Unpin> Stream for FrameReader<R> {
    type Item = Result<Message, Error>;
    fn poll_next(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.terminated {
            return Poll::Ready(None);
        }
        if this.frame.is_some() {
            if let Err(error) = this.codec.frame_size(&this.header) {
                return this.fail(error);
            }
        }
        loop {
            if this.header_filled < MESSAGE_HEADER_LEN {
                let mut bytes = ReadBuf::new(&mut this.header[this.header_filled..]);
                match Pin::new(&mut this.reader).poll_read(context, &mut bytes) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(error)) => {
                        return this.fail(Error::new(StatusCode::BadCommunicationError, error))
                    }
                    Poll::Ready(Ok(())) => {
                        let read = bytes.filled().len();
                        if read == 0 {
                            if this.header_filled == 0 {
                                this.terminated = true;
                                return Poll::Ready(None);
                            }
                            return this.fail(Error::new(
                                StatusCode::BadConnectionClosed,
                                "EOF within UACP fixed header",
                            ));
                        }
                        this.header_filled += read;
                    }
                }
                if this.header_filled < MESSAGE_HEADER_LEN {
                    continue;
                }
            }
            if this.frame.is_none() {
                let size = match this.codec.frame_size(&this.header) {
                    Ok(size) => size,
                    Err(error) => return this.fail(error),
                };
                let mut frame = match FrameBuffer::receive(size, this.codec.allocation_budget()) {
                    Ok(frame) => frame,
                    Err(error) => return this.fail(error),
                };
                frame.data[..MESSAGE_HEADER_LEN].copy_from_slice(&this.header);
                this.frame = Some(frame);
                this.frame_size = size;
                this.filled = MESSAGE_HEADER_LEN;
            }
            let Some(frame) = this.frame.as_mut() else {
                return this.fail(Error::new(
                    StatusCode::BadInternalError,
                    "frame reader lost its admitted body",
                ));
            };
            if this.filled < this.frame_size {
                let mut bytes = ReadBuf::new(&mut frame.data[this.filled..]);
                match Pin::new(&mut this.reader).poll_read(context, &mut bytes) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(Err(error)) => {
                        return this.fail(Error::new(StatusCode::BadCommunicationError, error))
                    }
                    Poll::Ready(Ok(())) => {
                        let read = bytes.filled().len();
                        if read == 0 {
                            return this.fail(Error::new(
                                StatusCode::BadConnectionClosed,
                                "EOF within admitted UACP body",
                            ));
                        }
                        this.filled += read;
                    }
                }
                if this.filled < this.frame_size {
                    continue;
                }
            }
            let Some(mut frame) = this.frame.take() else {
                return this.fail(Error::new(
                    StatusCode::BadInternalError,
                    "complete frame lost its byte owner",
                ));
            };
            // Read-ahead never crosses the next fixed header. Its actual backing remains charged
            // to this frame until retirement; only eight inline bytes cross into the next frame.
            let next_header = this.filled - this.frame_size;
            this.header[..next_header].copy_from_slice(&frame.data[this.frame_size..this.filled]);
            frame.data.truncate(this.frame_size);
            this.header_filled = next_header;
            this.frame_size = 0;
            this.filled = 0;
            let message = this.codec.decode_frame(frame);
            if message.is_err() {
                this.terminated = true;
            }
            return Poll::Ready(Some(message));
        }
    }
}
