//! One supervised attempt owns every native session and retires them together.
use crate::material::PoolPermit;
use ng_gateway_sdk::error::{DriverError, DriverResult};
use rust_ethernet_ip::EipClient;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

pub(crate) struct EipSessionPool {
    pub(crate) clients: Vec<Arc<SessionSlot>>,
    next: AtomicUsize,
    pub(crate) cancellation: CancellationToken,
}
/// The mutex guard and slot Arc retain catalog admission across native awaits.
pub(crate) struct SessionSlot {
    // Field order is an invariant: native owners drop before their capacity permit.
    pub(crate) client: Mutex<Option<EipClient>>,
    _capacity: Arc<PoolPermit>,
}
impl EipSessionPool {
    pub(crate) fn new(
        clients: Vec<EipClient>,
        cancellation: CancellationToken,
        capacity: Arc<PoolPermit>,
    ) -> DriverResult<Self> {
        capacity.check_count(clients.len())?;
        if clients.is_empty() {
            return Err(DriverError::ConfigurationError(
                "Empty native CIP session pool".into(),
            ));
        }
        let mut slots = Vec::with_capacity(clients.len());
        for client in clients {
            slots.push(Arc::new(SessionSlot {
                client: Mutex::new(Some(client)),
                _capacity: Arc::clone(&capacity),
            }));
        }
        Ok(Self {
            clients: slots,
            next: AtomicUsize::new(0),
            cancellation,
        })
    }
    pub(crate) fn pick(&self) -> DriverResult<Arc<SessionSlot>> {
        self.check()?;
        let slot = self.next.fetch_add(1, Ordering::Relaxed) % self.clients.len();
        Ok(Arc::clone(&self.clients[slot]))
    }
    pub(crate) fn check(&self) -> DriverResult<()> {
        if self.cancellation.is_cancelled() {
            Err(DriverError::ServiceUnavailable)
        } else {
            Ok(())
        }
    }
    pub(crate) fn retire(&self) {
        self.cancellation.cancel();
    }
    pub(crate) fn len(&self) -> usize {
        self.clients.len()
    }
    pub(crate) async fn close(&self) {
        self.retire();
        for slot in &self.clients {
            drop(slot.client.lock().await.take());
        }
    }
}
