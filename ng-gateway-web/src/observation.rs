//! Observe the real monitor connection's batches and acknowledgements in an isolated Release.

use ng_gateway_contracts::management::connection::{ApplicationState, StreamReceipt};
use ng_gateway_domain::ports::observation::ObservationCursor;
use std::{
    env,
    fs::OpenOptions,
    io::{BufWriter, Error as IoError, Result as StdResult, Write},
    sync::{
        atomic::{AtomicU64, Ordering},
        Mutex, OnceLock,
    },
    time::Instant,
};
use uuid::Uuid;

const OUTPUT_ENV: &str = "NG_MEASURE_MONITOR_TRACE";
const MAX_ROWS: usize = 65_536;
static RECORDING: OnceLock<Option<Recorder>> = OnceLock::new();

struct Recorder {
    origin: Instant,
    generation: AtomicU64,
    rows: Mutex<Rows>,
}

struct Rows {
    entries: Vec<(u128, Monitor, Transport)>,
    full: bool,
}

enum Transport {
    Subscribed,
    Encoded {
        sequence: u64,
        messages: usize,
        bytes: usize,
        capacity: usize,
    },
    Acknowledged {
        sequence: u64,
        subscription: Uuid,
        receipt: StreamReceipt,
        cursor: Option<ObservationCursor>,
    },
    Closed {
        failed: bool,
        retired: bool,
        sequence: u64,
    },
}

fn recorder() -> Option<&'static Recorder> {
    RECORDING
        .get_or_init(|| {
            env::var_os(OUTPUT_ENV)?;
            Some(Recorder {
                origin: Instant::now(),
                generation: AtomicU64::new(0),
                rows: Mutex::new(Rows {
                    entries: Vec::with_capacity(MAX_ROWS),
                    full: false,
                }),
            })
        })
        .as_ref()
}

impl Recorder {
    fn record(&self, monitor: Monitor, event: Transport) {
        if let Ok(mut rows) = self.rows.lock() {
            if rows.entries.len() == MAX_ROWS {
                rows.full = true;
                return;
            }
            rows.entries
                .push((self.origin.elapsed().as_nanos(), monitor, event));
        }
    }

    fn write(&self, mut output: impl Write) -> StdResult<()> {
        let rows = self
            .rows
            .lock()
            .map_err(|_| IoError::other("monitor observations are unavailable"))?;
        if rows.full {
            return Err(IoError::other(
                "monitor observations exceeded their row bound",
            ));
        }
        for (at, monitor, event) in &rows.entries {
            monitor.write(&mut output, *at, event)?;
        }
        output.flush()
    }
}

/// Identity of a real authorized WebSocket and its original credential generation.
#[derive(Clone, Copy)]
pub(crate) struct Monitor {
    client: u16,
    instance: u64,
    credential: i64,
}

impl Monitor {
    /// Record only an actual authorized workload subscription.
    pub(crate) fn subscribed(label: &str, credential: impl FnOnce() -> i64) -> Option<Self> {
        let owner = recorder()?;
        let client = label.strip_prefix("foundation-")?.parse().ok()?;
        let instance = owner.generation.fetch_add(1, Ordering::Relaxed) + 1;
        let monitor = Self {
            client,
            instance,
            credential: credential(),
        };
        owner.record(monitor, Transport::Subscribed);
        Some(monitor)
    }

    /// Capture the size and capacity of the actual body passed to the original connection.
    pub(crate) fn encoded(self, sequence: u64, messages: usize, bytes: usize, capacity: usize) {
        self.record(Transport::Encoded {
            sequence,
            messages,
            bytes,
            capacity,
        });
    }

    /// Observe the accepted acknowledgement for the original open sequence.
    pub(crate) fn acknowledged(
        self,
        sequence: u64,
        subscription: Uuid,
        receipt: StreamReceipt,
        cursor: Option<ObservationCursor>,
    ) {
        self.record(Transport::Acknowledged {
            sequence,
            subscription,
            receipt,
            cursor,
        });
    }

    /// Observe the actual transport retirement result.
    pub(crate) fn closed(self, failed: bool, retired: bool, sequence: u64) {
        self.record(Transport::Closed {
            failed,
            retired,
            sequence,
        });
    }

    fn record(self, event: Transport) {
        if let Some(owner) = recorder() {
            owner.record(self, event);
        }
    }

    fn write(self, output: &mut impl Write, at: u128, event: &Transport) -> StdResult<()> {
        let Self {
            client,
            instance,
            credential,
        } = self;
        match event {
            Transport::Subscribed => writeln!(output, "subscribed\t{at}\t{client}\t{instance}\t{credential}"),
            Transport::Encoded { sequence, messages, bytes, capacity } => writeln!(
                output, "encoded\t{at}\t{client}\t{instance}\t{credential}\t{sequence}\t{messages}\t{bytes}\t{capacity}",
            ),
            Transport::Acknowledged{sequence,subscription,receipt,cursor}=>{
                let transfer=receipt.transfer_id;
                let part=receipt.part;
                let state=match receipt.state{ApplicationState::Staged=>"staged",ApplicationState::Applied=>"applied"};
                let (generation,version)=cursor.map_or((0,0),|c|(c.activation_generation,c.version));
                writeln!(output,"acked\t{at}\t{client}\t{instance}\t{credential}\t{sequence}\t{subscription}\t{transfer}\t{part}\t{state}\t{generation}\t{version}")
            }
            Transport::Closed { failed, retired, sequence } => writeln!(
                output, "closed\t{at}\t{client}\t{instance}\t{credential}\t{sequence}\t{failed}\t{retired}",
            ),
        }
    }
}

/// Write the raw monitor records when the measured Gateway has joined its original owners.
pub fn write() -> StdResult<()> {
    let Some(path) = env::var_os(OUTPUT_ENV) else {
        return Ok(());
    };
    let output = OpenOptions::new().write(true).create_new(true).open(path)?;
    if let Some(owner) = RECORDING.get().and_then(Option::as_ref) {
        return owner.write(BufWriter::new(output));
    }
    // The registered zero-client control produces no transport rows.
    Ok(())
}
