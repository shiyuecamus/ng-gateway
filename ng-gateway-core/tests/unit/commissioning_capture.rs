//! Controls the real producer without running a database consumer.
use super::{
    capture::{Page, Registration},
    WindowState,
};
use crate::{
    commissioning::mailbox::{Receiver, Writers},
    southward::state::ChannelStateStore,
};
use ng_gateway_domain::{
    domain::commissioning::verification::{Fact, RunId},
    ports::{channel_activation::Attempt, commissioning::Window},
};
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use std::{
    error::Error,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};
use tokio::sync::{oneshot, Notify};
use uuid::Uuid;

pub(crate) struct Probe {
    state: Arc<WindowState>,
    frames: Receiver<Page>,
    id: RunId,
}
impl Probe {
    pub fn attach(
        store: &Arc<ChannelStateStore>,
        budget: &ByteBudget,
        count: usize,
        points: Vec<i32>,
    ) -> Result<Self, Box<dyn Error>> {
        let state = Arc::new(WindowState {
            until: Instant::now() + Duration::from_secs(15),
            gaps: AtomicU64::new(0),
            changed: Notify::new(),
            retained: AtomicU64::new(0),
        });
        let (queue, frames) = Writers::Serialized.open(budget, count)?;
        let id = RunId::try_from(Uuid::new_v4())?;
        let window = Window {
            id,
            attempt: Attempt {
                boot_id: Uuid::new_v4(),
                channel_id: 1,
                revision: 1,
                number: 1,
            },
            points,
            applications: vec![],
            deadline_ms: 1,
            credit: ByteLease::new(budget.clone()),
        };
        let (attach, mut attached) = oneshot::channel();
        Registration {
            window,
            routes: None,
            state: Arc::clone(&state),
            queue,
            attach,
        }
        .install(store)?;
        let bound = attached.try_recv()?.upgrade().ok_or("attachment retired")?;
        assert!(Arc::ptr_eq(store, &bound));
        Ok(Self { state, frames, id })
    }

    pub fn facts(&mut self) -> Result<Vec<Fact>, Box<dyn Error>> {
        let mut rows = Vec::new();
        while let Ok(frame) = self.frames.channel.try_recv() {
            for row in frame.detach()?.rows {
                rows.push(row.original()?);
            }
        }
        Ok(rows)
    }

    pub fn close(&self, store: &ChannelStateStore) -> u64 {
        store.disarm(self.id);
        self.state.gaps.load(Ordering::Acquire)
    }
}
