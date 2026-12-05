//! Streaming stored ZIP output with original-domain queue and physical buffer admission.

use crate::zip_stream::stored::Stored;
use parking_lot::RawMutex;
use zip::DateTime;
mod stored;

use bytes::Bytes;
use futures_intrusive::{buffer::ArrayBuf, channel::GenericChannel};
use ng_gateway_runtime::{
    admission::output::{Buffer as OutputBuffer, Output},
    allocation::Shared,
};
use std::{
    future::{poll_fn, Future},
    io::{ErrorKind as StdErrorKind, Result as StdResult, Write},
    mem,
    path::PathBuf,
    pin::pin,
};
use tokio::runtime::Handle;

/// The single fixed ZIP queue uses existing intrusive waiters and inline 32-slot storage.
type ZipQueue =
    GenericChannel<RawMutex, StdResult<Bytes>, ArrayBuf<StdResult<Bytes>, [StdResult<Bytes>; 32]>>;

/// One fixed original-domain channel retains exactly the existing 32 pending chunks.
struct ZipChannel {
    /// Inline ring backing is part of the admitted shared control allocation.
    queue: ZipQueue,
    /// The same original host drives only the native channel wait.
    runtime: Handle,
    /// Native producer checks the original output before another emitted chunk.
    owner: Output,
}
/// The sole native ZIP producer; dropping it closes the receiver's data stream.
pub struct ZipSender(Shared<ZipChannel>);
/// The sole response consumer; dropping it wakes a blocked real native producer.
pub struct ZipReceiver(Shared<ZipChannel>);

/// Admit the complete fixed queue/control before any native producer factory.
pub fn channel(owner: Output, runtime: Handle) -> StdResult<(ZipSender, ZipReceiver)> {
    owner.check_output()?;
    let original = owner.allocation_budget().clone();
    let shared = Shared::try_new(&original, move || ZipChannel {
        queue: GenericChannel::new(),
        runtime,
        owner,
    })?;
    Ok((ZipSender(shared.clone()), ZipReceiver(shared)))
}
impl ZipSender {
    /// Keep the original fixed-count backpressure while waiting on the real host channel.
    pub fn blocking_send(&self, value: StdResult<Bytes>) -> StdResult<()> {
        self.0.owner.check_output()?;
        let mut pending = pin!(self.0.queue.send(value));
        self.0.runtime.block_on(poll_fn(|context| {
            self.0.owner.poll_output(context)?;
            pending
                .as_mut()
                .poll(context)
                .map_err(|_| StdErrorKind::BrokenPipe.into())
        }))
    }
}
impl Drop for ZipSender {
    fn drop(&mut self) {
        self.0.queue.close();
    }
}
impl ZipReceiver {
    /// Receive one actual admitted chunk without materializing another queue or executor.
    pub async fn recv(&self) -> Option<StdResult<Bytes>> {
        self.0.queue.receive().await
    }
}
impl Drop for ZipReceiver {
    fn drop(&mut self) {
        self.0.queue.close();
        while let Ok(value) = self.0.queue.try_receive() {
            drop(value);
        }
    }
}

/// The ZIP writer owns physical bytes until their final native Bytes alias retires.
pub struct ChannelWriter<'a> {
    /// The caller retains the sole producer so it can report a failed archive.
    tx: &'a ZipSender,
    /// Actual backing and its producing receipt move together on each flush.
    buf: OutputBuffer,
}
impl<'a> ChannelWriter<'a> {
    const CHUNK: usize = 64 * 1024;
    fn new(tx: &'a ZipSender, owner: Output) -> StdResult<Self> {
        Ok(Self {
            tx,
            buf: OutputBuffer::new(owner)?,
        })
    }
    fn flush_chunk(&mut self) -> StdResult<()> {
        if self.buf.as_ref().is_empty() {
            return Ok(());
        }
        let owner = self.buf.owner().clone();
        let replacement = OutputBuffer::new(owner.clone())?;
        let bytes = mem::replace(&mut self.buf, replacement);
        let chunk = Bytes::from_owner(bytes);
        self.tx.blocking_send(Ok(chunk))
    }
}
impl Write for ChannelWriter<'_> {
    fn write(&mut self, mut bytes: &[u8]) -> StdResult<usize> {
        let written = bytes.len();
        while !bytes.is_empty() {
            let count = (Self::CHUNK - self.buf.as_ref().len()).min(bytes.len());
            self.buf.write_all(&bytes[..count])?;
            bytes = &bytes[count..];
            if self.buf.as_ref().len() == Self::CHUNK {
                self.flush_chunk()?;
            }
        }
        Ok(written)
    }
    fn flush(&mut self) -> StdResult<()> {
        self.flush_chunk()
    }
}

/// Write a stored ZIP with unchanged format and safe names under the actual native owner.
/// Errors propagate explicitly; archive completion is never invoked by Drop.
pub fn stream_zip_stored(
    entries: Vec<(String, PathBuf)>,
    tx: &ZipSender,
    owner: Output,
) -> StdResult<()> {
    owner.check_output()?;
    let original = owner.allocation_budget().clone();
    let archive = Stored::prepare(&original, entries, DateTime::default_for_write())?;
    let mut writer = ChannelWriter::new(tx, owner.clone())?;
    archive.write_to(&mut writer, &owner)?;
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ng_gateway_runtime::admission::{
        blocking::BlockingWork, future::AdmittedFuture, output::OutputOwner, ByteBudget,
    };
    use std::{
        error::Error,
        fs,
        io::{Cursor, Error as IoError, ErrorKind as StdErrorKind, Read, Result as StdResult},
        sync::mpsc,
        task::Context,
        thread,
        time::Duration,
    };
    use tokio::runtime::Builder;
    use zip::ZipArchive;

    #[derive(Debug)]
    pub(super) struct FixtureOutput(pub(super) ByteBudget);
    impl OutputOwner for FixtureOutput {
        fn check_output(&self) -> StdResult<()> {
            Ok(())
        }
        fn poll_output(&self, _: &mut Context<'_>) -> StdResult<()> {
            Ok(())
        }
        fn allocation_budget(&self) -> &ByteBudget {
            &self.0
        }
        fn spawn_blocking(
            &self,
            _: BlockingWork,
        ) -> StdResult<AdmittedFuture<'static, StdResult<()>>> {
            Err(StdErrorKind::Unsupported.into())
        }
        fn cancel_output(&self) {}
    }

    #[test]
    fn receiver_departure_wakes_the_full_fixed_native_queue() -> Result<(), Box<dyn Error>> {
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let output = Output::new(FixtureOutput(original.clone()))?;
        let runtime = Builder::new_current_thread().enable_all().build()?;
        let (tx, rx) = channel(output, runtime.handle().clone())?;
        let (entered, entering) = mpsc::channel();
        let (done, completing) = mpsc::channel();
        let writer = thread::spawn(move || {
            for _ in 0..32 {
                tx.blocking_send(Ok(Bytes::from_static(b"queued")))?;
            }
            entered.send(()).map_err(IoError::other)?;
            let result = tx.blocking_send(Ok(Bytes::from_static(b"blocked")));
            done.send(()).map_err(IoError::other)?;
            result
        });
        entering.recv_timeout(Duration::from_secs(1))?;
        assert!(completing.recv_timeout(Duration::from_millis(20)).is_err());
        drop(rx);
        completing.recv_timeout(Duration::from_secs(1))?;
        let result = writer
            .join()
            .map_err(|_| IoError::other("ZIP sender panicked"))?;
        assert!(result.is_err_and(|error| error.kind() == StdErrorKind::BrokenPipe));
        drop(runtime);
        assert_eq!(original.used_bytes(), 24);
        Ok(())
    }

    #[test]
    fn emitted_native_alias_retains_physical_output_until_last_drop() -> Result<(), Box<dyn Error>>
    {
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let output = Output::new(FixtureOutput(original.clone()))?;
        let runtime = Builder::new_current_thread().enable_all().build()?;
        let (tx, rx) = channel(output.clone(), runtime.handle().clone())?;
        let mut writer = ChannelWriter::new(&tx, output.clone())?;
        writer.write_all(&[7; 64 * 1024])?;
        drop(writer);
        let bytes = runtime
            .block_on(rx.recv())
            .ok_or_else(|| IoError::from(StdErrorKind::UnexpectedEof))??;
        assert_eq!(bytes.len(), 64 * 1024);
        let alias = bytes.slice(1..);
        drop(tx);
        drop(rx);
        drop(output);
        drop(runtime);
        drop(bytes);
        assert!(original.used_bytes() >= 64 * 1024);
        assert_eq!(alias.len(), 64 * 1024 - 1);
        drop(alias);
        assert_eq!(original.used_bytes(), 24);
        Ok(())
    }

    #[test]
    fn stored_zip_contains_entries() -> Result<(), Box<dyn Error>> {
        let directory = tempfile::tempdir()?;
        let host = directory.path().join("host.log.2026-01-27");
        let modbus = directory.path().join("modbus.log.2026-01-27");
        fs::write(&host, b"hello host\n")?;
        fs::write(&modbus, b"hello modbus\n")?;
        let entries = vec![
            ("host.log.2026-01-27".into(), host),
            ("modbus.log.2026-01-27".into(), modbus),
        ];
        let original = ByteBudget::try_new(64 * 1024 * 1024)?;
        let output = Output::new(FixtureOutput(original.clone()))?;
        let runtime = Builder::new_current_thread().enable_all().build()?;
        let (tx, rx) = channel(output.clone(), runtime.handle().clone())?;
        let writer = thread::spawn(move || stream_zip_stored(entries, &tx, output));
        let zip_bytes = runtime.block_on(async move {
            let mut output = Vec::new();
            while let Some(item) = rx.recv().await {
                output.extend_from_slice(&item?);
            }
            Ok::<_, IoError>(output)
        })?;
        writer
            .join()
            .map_err(|_| IoError::other("ZIP test writer panicked"))??;
        let mut archive = ZipArchive::new(Cursor::new(zip_bytes))?;
        assert_eq!(archive.len(), 2);
        let mut actual = Vec::new();
        for index in 0..archive.len() {
            let mut entry = archive.by_index(index)?;
            let name = entry.name()?.into_owned();
            let mut body = Vec::new();
            entry.read_to_end(&mut body)?;
            actual.push((name, body));
        }
        actual.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            actual,
            vec![
                ("host.log.2026-01-27".into(), b"hello host\n".to_vec()),
                ("modbus.log.2026-01-27".into(), b"hello modbus\n".to_vec()),
            ]
        );
        Ok(())
    }
}
