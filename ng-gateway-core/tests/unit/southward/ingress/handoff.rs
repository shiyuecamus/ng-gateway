//! A slow consumer of the real acquisition handoff. The producer wakes
//! this reader after publication, before returning the ingress receipt.

use super::{Fixture, ObservationEvent};
use futures::FutureExt;
use std::{
    error::Error,
    future::Future,
    pin::Pin,
    sync::{
        mpsc::{self, Receiver, SyncSender},
        Arc,
    },
    task::{Context, Wake, Waker},
    time::Duration,
};

struct Reader(SyncSender<SyncSender<()>>);

impl Wake for Reader {
    fn wake(self: Arc<Self>) {
        let (release, resumed) = mpsc::sync_channel(1);
        if self.0.try_send(release).is_ok() {
            // A dropped reader or failed assertion must not strand the writer.
            let _outcome = resumed.recv_timeout(Duration::from_secs(5));
        }
    }
}

pub(super) struct PendingRead {
    ready: Receiver<SyncSender<()>>,
    event: Pin<Box<dyn Future<Output = Option<ObservationEvent>>>>,
}

impl PendingRead {
    pub(super) fn register(fixture: &Fixture) -> Result<Self, Box<dyn Error>> {
        let mut stream = fixture.manager.subscribe_observations(1, 1, 64 * 1024)?;
        let mut event = Box::pin(async move { stream.recv().await });
        let (notify, ready) = mpsc::sync_channel(1);
        let waker = Waker::from(Arc::new(Reader(notify)));
        assert!(event
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending());
        Ok(Self { ready, event })
    }

    pub(super) fn accepted(
        self,
        expected: &[(i32, i32)],
    ) -> Result<SyncSender<()>, Box<dyn Error>> {
        let release = self.ready.recv_timeout(Duration::from_secs(5))?;
        let Some(Some(ObservationEvent::Batch(batch))) = self.event.now_or_never() else {
            return Err("missing accepted handoff at the registered wake".into());
        };
        assert!(batch
            .samples()
            .map(|(_, device, sample)| (device, sample.point_id))
            .eq(expected.iter().copied()));
        Ok(release)
    }
}
