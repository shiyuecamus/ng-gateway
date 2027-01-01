//! Host-to-driver engineering operations. The native issuer alone owns protocol resources.

use super::{
    abi::{
        NgCommissioningRequest, NgFactoryHandle, NgNativeObject, NgOperationHandle,
        NG_FACTORY_COMMISSIONING_COMMAND, NG_FACTORY_COMMISSIONING_SESSION,
        NG_OBJECT_COMMISSIONING_SESSION, NG_STATUS_BUSY, NG_STATUS_CANCELLED,
        NG_STATUS_CAPABILITY_UNSUPPORTED, NG_STATUS_CONFIGURATION, NG_STATUS_EXPIRED,
        NG_STATUS_INVALID_BUFFER, NG_STATUS_OK, NG_STATUS_PLUGIN_FAILURE, NG_STATUS_RESOURCE_LIMIT,
        NG_STATUS_RESOURCE_RETIRED, NG_STATUS_SHUTDOWN_INCOMPLETE,
    },
    budget::HostBudget,
    factory::Factory,
    object::OfferedObject,
    operation::{self, Acknowledgement, AcknowledgementMode, Reply},
    owned::{self, Prepared},
    revocation::NativeRevocationCheck,
    southward_instance::DriverInstance,
    wire,
};
use crate::{
    admission::{ByteBudget, ByteLease},
    allocation::Shared,
    error::DriverError,
    revocation::Authority,
    southward::{
        commissioning::{Command, Context, Features, Session, Setup},
        DriverFactory,
    },
};
use std::{
    panic::{catch_unwind, AssertUnwindSafe},
    ptr,
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        Arc,
    },
    time::Instant,
};
use tokio::sync::Mutex;

/// Each handle is usable only by its original factory and generation.
pub(super) struct Issued {
    factory: Shared<dyn DriverFactory>,
    generation: u64,
    passive: bool,
    features: Features,
    session: Arc<dyn Session>,
    stage: Mutex<Stage>,
    lost: Arc<AtomicU32>,
    _credit: ByteLease,
}

/// A successfully decoded page is not evidence of receipt until the host actually
/// accepts the encoded page. Retire each rejected batch into the next coverage result.
struct Handoff {
    lost: Arc<AtomicU32>,
    accepted: AtomicBool,
}

impl Acknowledgement for Handoff {
    fn accept(&self) {
        self.accepted.store(true, Ordering::Release);
    }
}

impl Drop for Handoff {
    fn drop(&mut self) {
        if !self.accepted.load(Ordering::Acquire) {
            let _updated = self
                .lost
                .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                    Some(n.saturating_add(1))
                });
        }
    }
}

/// A failed open is terminal except for draining the original resources.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Dormant,
    Opening,
    Running,
    Frozen,
    Closed,
}

impl Issued {
    /// Validate the role even if an untrusted command bypassed the host's UI.
    async fn run(&self, command: Command, context: Context) -> Reply {
        let Ok(mut stage) = self.stage.try_lock() else {
            return Reply::status(NG_STATUS_BUSY);
        };
        let next = match (&*stage, &command) {
            (_, Command::Close) => Stage::Closed,
            (Stage::Dormant, Command::Open) => Stage::Running,
            (Stage::Running, Command::Stop) => Stage::Frozen,
            (Stage::Running | Stage::Frozen, Command::Next) => *stage,
            (Stage::Running, Command::Services)
                if !self.passive && self.features.contains(Features::SERVICES) =>
            {
                Stage::Running
            }
            (Stage::Running, Command::Mms { request, .. })
                if !self.passive
                    && self.features.contains(Features::MMS)
                    && (1..=16 * 1024).contains(&request.len()) =>
            {
                Stage::Running
            }
            (Stage::Running, Command::Browse { .. })
                if !self.passive && self.features.contains(Features::DIRECTORY) =>
            {
                Stage::Running
            }
            (Stage::Running, Command::Interrogate { .. })
                if !self.passive && self.features.contains(Features::INTERROGATE) =>
            {
                Stage::Running
            }
            _ => return Reply::status(NG_STATUS_CAPABILITY_UNSUPPORTED),
        };
        if matches!(command, Command::Open) {
            *stage = Stage::Opening;
        }
        let result = self.session.execute(command, context.clone()).await;
        match result {
            Ok(mut page) => {
                *stage = next;
                let lost = self.lost.load(Ordering::Acquire);
                if lost > 0 {
                    page.coverage.gaps = page.coverage.gaps.saturating_add(lost);
                    page.coverage.complete = false;
                    page.coverage.reason = Some("handoff_gap".into());
                }
                let ack = Handoff {
                    lost: Arc::clone(&self.lost),
                    accepted: AtomicBool::new(false),
                };
                match wire::bounded_json(&context.budget, context.response_bytes, &page) {
                    Ok(bytes) => {
                        Reply::bytes(NG_STATUS_OK, bytes).with_acknowledgement(Some(Arc::new(ack)))
                    }
                    Err(_) => Reply::status(NG_STATUS_RESOURCE_LIMIT),
                }
            }
            Err(error) => failure(error, &context.budget),
        }
    }
}

/// A factory may decline a role entirely. A feature query cannot construct a protocol object.
///
/// # Safety
/// The caller lends the verified factory from this image and one exclusive aligned output.
pub unsafe extern "C" fn features(raw: NgFactoryHandle, output: *mut u64) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The host retains the original southward factory for this synchronous call.
    let Some(factory) = (unsafe { owned::borrow::<Factory<Shared<dyn DriverFactory>>>(raw) })
    else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let Ok(flags) = catch_unwind(AssertUnwindSafe(|| factory.value.commissioning_features()))
    else {
        return NG_STATUS_PLUGIN_FAILURE;
    };
    // SAFETY: The aligned exclusive output was checked above and has no other borrower.
    unsafe { output.write(flags.into()) };
    NG_STATUS_OK
}

/// A copied operation input borrows its own retained native object, never raw Rust data from the host.
enum Work {
    Prepare {
        installed: Option<Shared<DriverInstance>>,
        storage: Prepared<Shared<Issued>>,
    },
    Execute(Shared<Issued>),
}

impl Work {
    /// # Safety
    /// All nonempty operands are original, retained objects of the same verified image.
    unsafe fn receive(
        opcode: u32,
        operand: NgNativeObject,
        factory: &Shared<dyn DriverFactory>,
        generation: u64,
        budget: &ByteBudget,
    ) -> Result<Self, u32> {
        match opcode {
            NG_FACTORY_COMMISSIONING_SESSION => {
                let installed = if operand.is_absent() {
                    None
                } else {
                    // SAFETY: The role-checked handle is borrowed only through the issuing table.
                    let driver = unsafe { DriverInstance::borrow(operand) }
                        .ok_or(NG_STATUS_INVALID_BUFFER)?;
                    if driver.generation != generation {
                        return Err(NG_STATUS_RESOURCE_RETIRED);
                    }
                    Some(driver.clone())
                };
                let storage = Prepared::new(budget).map_err(|_| NG_STATUS_RESOURCE_LIMIT)?;
                Ok(Self::Prepare { installed, storage })
            }
            NG_FACTORY_COMMISSIONING_COMMAND
                if operand.kind == NG_OBJECT_COMMISSIONING_SESSION && operand.reserved == 0 =>
            {
                // SAFETY: The caller retains this issued handle until its synchronous clone completes.
                let job = unsafe { owned::borrow::<Shared<Issued>>(operand.handle) }
                    .ok_or(NG_STATUS_INVALID_BUFFER)?;
                if job.generation != generation || !Shared::ptr_eq(&job.factory, factory) {
                    return Err(NG_STATUS_RESOURCE_RETIRED);
                }
                Ok(Self::Execute(job.clone()))
            }
            _ => Err(NG_STATUS_INVALID_BUFFER),
        }
    }

    /// No connection or tap can be started before the dormant object has been accepted.
    async fn run(
        self,
        bytes: &[u8],
        factory: Shared<dyn DriverFactory>,
        generation: u64,
        context: Context,
    ) -> Reply {
        if context.cancel.is_cancelled() {
            return Reply::status(NG_STATUS_CANCELLED);
        }
        let features = factory.commissioning_features();
        match self {
            Self::Prepare { installed, storage } => {
                let Some(credit) = context
                    .budget
                    .reserve(bytes.len().saturating_mul(32).saturating_add(4096))
                else {
                    return Reply::status(NG_STATUS_RESOURCE_LIMIT);
                };
                let Ok(setup) = serde_json::from_slice::<Setup>(bytes) else {
                    return Reply::status(NG_STATUS_INVALID_BUFFER);
                };
                let passive = installed.is_some();
                let result = match (setup, installed) {
                    (Setup::Isolated(target), None) if features.contains(Features::CONNECT) => {
                        if target.limits.validate().is_err()
                            || target.endpoint.port() == 0
                            || target.interface_index == 0
                            || target.draft_id.is_nil()
                            || target.draft_revision == 0
                            || target.draft_revision > i64::MAX as u64
                        {
                            return Reply::status(NG_STATUS_INVALID_BUFFER);
                        }
                        factory.prepare_isolated(target, &context)
                    }
                    (Setup::Live(scope), Some(driver))
                        if features.contains(Features::OBSERVE)
                            && driver.channel_id == scope.channel_id =>
                    {
                        let Some(_gate) = driver.lifecycle.observation(true).await else {
                            return Reply::status(NG_STATUS_RESOURCE_RETIRED);
                        };
                        driver.driver.prepare_observation(scope)
                    }
                    _ => return Reply::status(NG_STATUS_CAPABILITY_UNSUPPORTED),
                };
                let session = match result {
                    Ok(session) => session,
                    Err(error) => return failure(error, &context.budget),
                };
                let job = Shared::try_new(&context.budget, || Issued {
                    factory,
                    generation,
                    passive,
                    features,
                    session,
                    stage: Mutex::new(Stage::Dormant),
                    lost: Arc::new(AtomicU32::new(0)),
                    _credit: credit,
                });
                match job {
                    Ok(job) => Reply::offered(OfferedObject::commissioning(storage, job)),
                    Err(_) => Reply::status(NG_STATUS_RESOURCE_LIMIT),
                }
            }
            Self::Execute(job) => {
                let Ok(command) = serde_json::from_slice::<Command>(bytes) else {
                    return Reply::status(NG_STATUS_INVALID_BUFFER);
                };
                job.run(command, context).await
            }
        }
    }
}

/// Start a single operation on the issuing runtime with the actual owner budget.
///
/// # Safety
/// The host supplies a verified factory and the exact same-image input object.
/// It guarantees immutable retained bytes, live callbacks and an exclusive output.
pub unsafe extern "C" fn start(
    raw: NgFactoryHandle,
    request: NgCommissioningRequest,
    output: *mut NgOperationHandle,
) -> u32 {
    if output.is_null() || !output.is_aligned() {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: Only this synchronous call owns the output location.
    unsafe { output.write(ptr::null_mut()) };
    if !request.operation.input.objects[1].is_absent()
        || !(1..=262144).contains(&request.operation.input.bytes.len)
        || !(256..=4 * 1024 * 1024).contains(&request.max_response_bytes)
    {
        return NG_STATUS_INVALID_BUFFER;
    }
    // SAFETY: The host retains the initialized original factory until this call returns.
    let Some(factory) = (unsafe { owned::borrow::<Factory<Shared<dyn DriverFactory>>>(raw) })
    else {
        return NG_STATUS_INVALID_BUFFER;
    };
    let started = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Only this synchronous call reads the original deadline.
        let deadline = match unsafe { request.deadline.read() } {
            Ok(Some(value)) if value > Instant::now() => value,
            Ok(Some(_)) => return NG_STATUS_EXPIRED,
            _ => return NG_STATUS_INVALID_BUFFER,
        };
        // SAFETY: The original quota owner keeps these callbacks valid through the paired release.
        let Ok(issued) = (unsafe { HostBudget::from_abi(request.receiving) }) else {
            return NG_STATUS_INVALID_BUFFER;
        };
        let Ok(budget) = ByteBudget::from_host(issued) else {
            return NG_STATUS_RESOURCE_LIMIT;
        };
        let revocations = if request.revocations.is_null() {
            None
        } else {
            if request.operation.operation != NG_FACTORY_COMMISSIONING_SESSION
                || !request.operation.input.objects[0].is_absent()
                || !request.revocations.is_aligned()
            {
                return NG_STATUS_INVALID_BUFFER;
            }
            // SAFETY: The synchronous host call lends the complete comparison table until retained.
            let read =
                match unsafe { NativeRevocationCheck::from_abi(*request.revocations, &budget) } {
                    Ok(read) => read,
                    Err(status) => return status,
                };
            Some(Arc::new(read) as Arc<dyn Authority>)
        };
        let generation = request.operation.key.generation;
        // SAFETY: The input objects remain borrowed through this verified synchronous call.
        let work = match unsafe {
            Work::receive(
                request.operation.operation,
                request.operation.input.objects[0],
                &factory.value,
                generation,
                &budget,
            )
        } {
            Ok(work) => work,
            Err(code) => return code,
        };
        let original = factory.value.clone();
        let installation = factory.binding.installation_root().clone();
        let data = budget.clone();
        // SAFETY: The operation owns both the retained input and its original terminal receiver.
        unsafe {
            operation::start(
                factory.binding.handle(),
                &budget,
                request.operation,
                output,
                AcknowledgementMode::Direct,
                move |input, cancel| async move {
                    let context = Context {
                        generation,
                        revocations,
                        deadline,
                        cancel,
                        budget: data,
                        installation,
                        response_bytes: request.max_response_bytes as usize,
                    };
                    work.run(input.bytes(), original, generation, context).await
                },
            )
        }
    }));
    started.unwrap_or(NG_STATUS_PLUGIN_FAILURE)
}

/// Never return native stack traces, credential contents or source bytes through this interface.
fn failure(error: DriverError, budget: &ByteBudget) -> Reply {
    match error {
        DriverError::DataAdmission | DriverError::ResourceExhausted { .. } => {
            Reply::status(NG_STATUS_RESOURCE_LIMIT)
        }
        DriverError::Timeout(_) => Reply::status(NG_STATUS_EXPIRED),
        DriverError::CapabilityNotSupported { .. } => {
            Reply::status(NG_STATUS_CAPABILITY_UNSUPPORTED)
        }
        DriverError::ShutdownIncomplete { .. } => Reply::status(NG_STATUS_SHUTDOWN_INCOMPLETE),
        DriverError::Commissioning(problem) => {
            Reply::diagnostic(NG_STATUS_CONFIGURATION, budget, format_args!("{problem}"))
        }
        DriverError::ValidationError(_) | DriverError::ConfigurationError(_) => {
            Reply::status(NG_STATUS_CONFIGURATION)
        }
        DriverError::ServiceUnavailable | DriverError::InvalidStateError(_) => {
            Reply::status(NG_STATUS_RESOURCE_RETIRED)
        }
        _ => Reply::status(NG_STATUS_PLUGIN_FAILURE),
    }
}
