//! Original-image retirement for opaque results and host reservations.

use super::{
    abi::{
        NgDriverModelIdentity, NgNativeObject, NG_OBJECT_CAPABILITY_REPLY,
        NG_OBJECT_COLLECTION_OUTCOME, NG_OBJECT_COLLECTION_PLAN, NG_OBJECT_COMMISSIONING_SESSION,
        NG_OBJECT_DELIVERY_TICKET, NG_OBJECT_DRIVER_ACTION, NG_OBJECT_DRIVER_CHANNEL,
        NG_OBJECT_DRIVER_DEVICE, NG_OBJECT_DRIVER_POINT, NG_OBJECT_ENGINEERING_ARTIFACT,
        NG_OBJECT_ENGINEERING_COMPILATION, NG_OBJECT_ENGINEERING_MODEL_INPUT,
        NG_OBJECT_ENGINEERING_ORIGINAL, NG_OBJECT_INGRESS_RESERVATION,
        NG_OBJECT_NORTHWARD_INSTANCE, NG_OBJECT_PLUGIN_CONFIG, NG_OBJECT_PREPARED_MATERIAL,
        NG_OBJECT_SOUTHWARD_INSTANCE, NG_STATUS_BUSY, NG_STATUS_INVALID_BUFFER, NG_STATUS_OK,
        NG_STATUS_PLUGIN_FAILURE,
    },
    commissioning::Issued,
    engineering_model::HostedModelInput,
    northward_delivery::Ticket,
    northward_instance::Instance,
    owned,
    southward_instance::{collection::PreparedCollection, DriverInstance},
};
use crate::{
    admission::{ByteBudget, ByteLease},
    allocation::{BackingOwner, Shared},
    capability::Reply as CapabilityReply,
    collection::CollectionOutcome,
    engineering::{Artifact, CompilationOutput, Original},
    ffi::owned::Prepared,
    northward::{NorthwardIngress, PluginConfig},
    southward::{
        preparation::Prepared as PreparedMaterial, RuntimeAction, RuntimeChannel, RuntimeDevice,
        RuntimePoint,
    },
};

use std::{
    alloc::Layout,
    io::Result as StdResult,
    num::NonZeroU64,
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{atomic::AtomicUsize, Arc},
};
use tokio::sync::mpsc::OwnedPermit;

/// One result belongs to its creating library until the host accepts it.
pub struct OfferedObject(NgNativeObject);

pub(super) enum DriverModel {
    Channel(Arc<dyn RuntimeChannel>),
    Device(Arc<dyn RuntimeDevice>),
    Point(Arc<dyn RuntimePoint>),
    Action(Arc<dyn RuntimeAction>),
}

pub(super) struct DriverModelOwner {
    value: DriverModel,
    credit: ByteLease,
}

impl DriverModelOwner {
    /// Settle only after conversion has dropped the decoded input. The separate
    /// scratch reservation remains live until the receiver can take the model.
    pub(super) fn new(value: DriverModel, credit: ByteLease) -> Option<Self> {
        let mut owner = Self { value, credit };
        let (value, backing) = match &owner.value {
            DriverModel::Channel(channel) => (
                Layout::for_value(channel.as_ref()),
                channel.retained_backing_bytes(),
            ),
            DriverModel::Point(point) => (
                Layout::for_value(point.as_ref()),
                point.retained_backing_bytes(),
            ),
            DriverModel::Device(_) | DriverModel::Action(_) => return Some(owner),
        };
        if let Some(backing) = backing {
            let (layout, _) = Layout::new::<[AtomicUsize; 2]>().extend(value).ok()?;
            let bytes = layout.pad_to_align().size().checked_add(backing)?;
            if !owner.credit.shrink_to(bytes) {
                return None;
            }
        }
        Some(owner)
    }
}

impl DriverModel {
    fn role(&self) -> u32 {
        match self {
            Self::Channel(_) => NG_OBJECT_DRIVER_CHANNEL,
            Self::Device(_) => NG_OBJECT_DRIVER_DEVICE,
            Self::Point(_) => NG_OBJECT_DRIVER_POINT,
            Self::Action(_) => NG_OBJECT_DRIVER_ACTION,
        }
    }

    pub(super) fn identity(&self) -> NgDriverModelIdentity {
        let (id, parent_id) = match self {
            Self::Channel(channel) => (channel.id(), channel.driver_id()),
            Self::Device(device) => (device.id(), device.channel_id()),
            Self::Point(point) => (point.id(), point.device_id()),
            Self::Action(action) => (action.id(), action.device_id()),
        };
        NgDriverModelIdentity { id, parent_id }
    }
}

impl OfferedObject {
    /// Offer only the dormant session that has never attached or opened a connection.
    pub(super) fn commissioning(
        storage: Prepared<Shared<Issued>>,
        session: Shared<Issued>,
    ) -> Self {
        Self(NgNativeObject {
            handle: storage.publish(session),
            kind: NG_OBJECT_COMMISSIONING_SESSION,
            reserved: 0,
        })
    }

    pub(super) fn driver(storage: Prepared<DriverModelOwner>, config: DriverModelOwner) -> Self {
        let kind = config.value.role();
        Self(NgNativeObject {
            handle: storage.publish(config),
            kind,
            reserved: 0,
        })
    }

    pub(super) fn plugin(
        storage: Prepared<Arc<dyn PluginConfig>>,
        config: Arc<dyn PluginConfig>,
    ) -> Self {
        Self(NgNativeObject {
            handle: storage.publish(config),
            kind: NG_OBJECT_PLUGIN_CONFIG,
            reserved: 0,
        })
    }

    pub(super) fn northward_instance(
        storage: Prepared<Shared<Instance>>,
        instance: Shared<Instance>,
    ) -> Self {
        Self(NgNativeObject {
            handle: storage.publish(instance),
            kind: NG_OBJECT_NORTHWARD_INSTANCE,
            reserved: 0,
        })
    }

    pub(super) fn southward_instance(
        storage: Prepared<Shared<DriverInstance>>,
        instance: Shared<DriverInstance>,
    ) -> Self {
        Self(NgNativeObject {
            handle: storage.publish(instance),
            kind: NG_OBJECT_SOUTHWARD_INSTANCE,
            reserved: 0,
        })
    }

    pub(super) fn delivery_ticket(
        storage: Prepared<Shared<Ticket>>,
        ticket: Shared<Ticket>,
    ) -> Self {
        Self(NgNativeObject {
            handle: storage.publish(ticket),
            kind: NG_OBJECT_DELIVERY_TICKET,
            reserved: 0,
        })
    }

    pub(super) fn collection(
        storage: Prepared<CollectionOutcome>,
        outcome: CollectionOutcome,
    ) -> Self {
        Self(NgNativeObject {
            handle: storage.publish(outcome),
            kind: NG_OBJECT_COLLECTION_OUTCOME,
            reserved: 0,
        })
    }

    pub(super) fn capability(storage: Prepared<CapabilityReply>, reply: CapabilityReply) -> Self {
        Self(NgNativeObject {
            handle: storage.publish(reply),
            kind: NG_OBJECT_CAPABILITY_REPLY,
            reserved: 0,
        })
    }

    pub(super) fn material(
        storage: Prepared<PreparedMaterial>,
        material: PreparedMaterial,
    ) -> Self {
        Self(NgNativeObject {
            handle: storage.publish(material),
            kind: NG_OBJECT_PREPARED_MATERIAL,
            reserved: 0,
        })
    }

    pub(super) fn compilation(
        storage: Prepared<Arc<CompilationOutput>>,
        result: Arc<CompilationOutput>,
    ) -> Self {
        Self(NgNativeObject {
            handle: storage.publish(result),
            kind: NG_OBJECT_ENGINEERING_COMPILATION,
            reserved: 0,
        })
    }

    pub(super) fn model_input(
        storage: Prepared<HostedModelInput>,
        input: HostedModelInput,
    ) -> Self {
        Self(NgNativeObject {
            handle: storage.publish(input),
            kind: NG_OBJECT_ENGINEERING_MODEL_INPUT,
            reserved: 0,
        })
    }

    pub(super) const fn offer(&self) -> NgNativeObject {
        self.0
    }

    pub(super) fn engineering_original(storage: Prepared<Original>, original: Original) -> Self {
        Self(NgNativeObject {
            handle: storage.publish(original),
            kind: NG_OBJECT_ENGINEERING_ORIGINAL,
            reserved: 0,
        })
    }

    pub(super) fn accepted(mut self) {
        self.0 = NgNativeObject::absent();
    }
}

/// # Safety
/// The caller borrows an original same-image driver model while its host owner retains it.
pub(super) unsafe fn driver_model<'a>(object: NgNativeObject) -> Option<&'a DriverModel> {
    if object.reserved != 0
        || !matches!(
            object.kind,
            NG_OBJECT_DRIVER_CHANNEL
                | NG_OBJECT_DRIVER_DEVICE
                | NG_OBJECT_DRIVER_POINT
                | NG_OBJECT_DRIVER_ACTION
        )
    {
        return None;
    }
    // SAFETY: These types share one opaque owner within the verified issuing image.
    let owner = unsafe { owned::borrow::<DriverModelOwner>(object.handle) }?;
    let model = &owner.value;
    (model.role() == object.kind).then_some(model)
}

// SAFETY: Only constructors of admitted Send and Sync values create an offered object.
unsafe impl Send for OfferedObject {}

impl Drop for OfferedObject {
    fn drop(&mut self) {
        if !self.0.handle.is_null() {
            // SAFETY: An unaccepted offer remains the creating image's responsibility.
            let status = unsafe { release(self.0) };
            if status != NG_STATUS_OK {
                tracing::error!(status, "original native object retirement was refused");
            }
        }
    }
}

/// # Safety
/// The incoming lease retains this exact plugin configuration throughout the borrow.
pub(super) unsafe fn plugin_config<'a>(
    object: NgNativeObject,
) -> Option<&'a Arc<dyn PluginConfig>> {
    if object.kind != NG_OBJECT_PLUGIN_CONFIG || object.reserved != 0 {
        return None;
    }
    // SAFETY: The host validated origin and retained the object until consumption ends.
    unsafe { owned::borrow::<Arc<dyn PluginConfig>>(object.handle) }
}

/// The actual reserved slot in one host application's event queue.
pub struct IngressReservation {
    pub owner: NonZeroU64,
    pub permit: OwnedPermit<NorthwardIngress>,
}

/// Storage admitted before the host reserves a queue slot.
pub struct PreparedIngressReservation(Prepared<IngressReservation>);

impl PreparedIngressReservation {
    /// Admit the opaque reservation control before touching the host queue.
    pub fn new(original: &ByteBudget) -> StdResult<Self> {
        Prepared::new(original).map(Self)
    }

    /// Offer the original slot without crossing a Tokio type in the C table.
    pub fn publish(
        self,
        owner: NonZeroU64,
        permit: OwnedPermit<NorthwardIngress>,
    ) -> OfferedObject {
        OfferedObject(NgNativeObject {
            handle: self.0.publish(IngressReservation { owner, permit }),
            kind: NG_OBJECT_INGRESS_RESERVATION,
            reserved: 0,
        })
    }
}

/// Consume this original queue reservation and keep its admission through publication.
///
/// # Safety
/// The host owns the live issued reservation and has exclusive use of its handle.
pub unsafe fn take_ingress_reservation(
    raw: NgNativeObject,
) -> Option<BackingOwner<IngressReservation, ByteLease>> {
    if raw.kind != NG_OBJECT_INGRESS_RESERVATION || raw.reserved != 0 {
        return None;
    }
    // SAFETY: This asks the issuing image to consume its exclusive original address.
    let (value, credit) = unsafe { owned::take::<IngressReservation>(raw.handle) }?;
    Some(BackingOwner::new(value, credit))
}

/// Release an accepted opaque object in its creating image.
///
/// # Safety
/// The caller transfers the sole outstanding handle with its originally issued
/// kind and no active borrows.
pub unsafe extern "C" fn release(object: NgNativeObject) -> u32 {
    if object.reserved != 0 {
        return NG_STATUS_INVALID_BUFFER;
    }
    if object.kind == NG_OBJECT_NORTHWARD_INSTANCE {
        // SAFETY: The host still owns the exact original instance until retirement succeeds.
        let Some(instance) = (unsafe { owned::borrow::<Shared<Instance>>(object.handle) }) else {
            return NG_STATUS_INVALID_BUFFER;
        };
        if !instance.lifecycle.releasable() {
            return NG_STATUS_BUSY;
        }
    }
    if object.kind == NG_OBJECT_SOUTHWARD_INSTANCE {
        // SAFETY: The host retains its exact driver until the native stop reports success.
        let Some(instance) = (unsafe { owned::borrow::<Shared<DriverInstance>>(object.handle) })
        else {
            return NG_STATUS_INVALID_BUFFER;
        };
        if !instance.lifecycle.releasable() {
            return NG_STATUS_BUSY;
        }
    }
    let retired = catch_unwind(AssertUnwindSafe(|| match object.kind {
        // SAFETY: The original owner supplies the issued role and relinquishes this handle.
        NG_OBJECT_DRIVER_CHANNEL
        | NG_OBJECT_DRIVER_DEVICE
        | NG_OBJECT_DRIVER_POINT
        | NG_OBJECT_DRIVER_ACTION => {
            // SAFETY: All four driver tags carry a DriverModelOwner and transfer release here.
            unsafe { owned::retire::<DriverModelOwner>(object.handle) }
        }
        // SAFETY: The original owner supplies the issued role and relinquishes this handle.
        NG_OBJECT_PLUGIN_CONFIG => unsafe { owned::retire::<Arc<dyn PluginConfig>>(object.handle) },
        // SAFETY: The peer returns the issued host slot before publishing an event.
        NG_OBJECT_INGRESS_RESERVATION => unsafe {
            owned::retire::<IngressReservation>(object.handle)
        },
        // SAFETY: This instance is unstarted or has reported its actual shutdown.
        NG_OBJECT_NORTHWARD_INSTANCE => unsafe { owned::retire::<Shared<Instance>>(object.handle) },
        // SAFETY: The issuing image retires an unstarted driver through this exact type.
        NG_OBJECT_SOUTHWARD_INSTANCE => unsafe {
            owned::retire::<Shared<DriverInstance>>(object.handle)
        },
        // SAFETY: Only the original image owns the live ticket and its private receipt slot.
        NG_OBJECT_DELIVERY_TICKET => unsafe { owned::retire::<Shared<Ticket>>(object.handle) },
        // SAFETY: The original driver owns this prepared group's converted models and leases.
        NG_OBJECT_COLLECTION_PLAN => unsafe {
            owned::retire::<Shared<PreparedCollection>>(object.handle)
        },
        // SAFETY: The issuing image owns every output buffer and its original release.
        NG_OBJECT_COLLECTION_OUTCOME => unsafe {
            owned::retire::<CollectionOutcome>(object.handle)
        },
        // SAFETY: The issuing image retains the exact admitted body and its original host receipt.
        NG_OBJECT_CAPABILITY_REPLY => unsafe { owned::retire::<CapabilityReply>(object.handle) },
        // SAFETY: The issuing host owns the original byte receipt.
        NG_OBJECT_ENGINEERING_ORIGINAL => unsafe { owned::retire::<Original>(object.handle) },
        // SAFETY: Only the original host retires this verified model original.
        NG_OBJECT_ENGINEERING_MODEL_INPUT => unsafe {
            owned::retire::<HostedModelInput>(object.handle)
        },
        // SAFETY: The issuing image retires its exact resources and original host permit.
        NG_OBJECT_PREPARED_MATERIAL => unsafe { owned::retire::<PreparedMaterial>(object.handle) },
        // SAFETY: The issuing library owns this opaque handle until its single retirement.
        NG_OBJECT_COMMISSIONING_SESSION => unsafe {
            owned::retire::<Shared<Issued>>(object.handle)
        },
        // SAFETY: Only the original native job issued and can retire its typed artifact.
        NG_OBJECT_ENGINEERING_ARTIFACT => unsafe {
            owned::retire::<Box<dyn Artifact>>(object.handle)
        },
        // SAFETY: The original host owns the complete result reservation and optional foreign value.
        NG_OBJECT_ENGINEERING_COMPILATION => unsafe {
            owned::retire::<Arc<CompilationOutput>>(object.handle)
        },
        _ => false,
    }));
    match retired {
        Ok(true) => NG_STATUS_OK,
        Ok(false) => NG_STATUS_INVALID_BUFFER,
        Err(_) => NG_STATUS_PLUGIN_FAILURE,
    }
}
