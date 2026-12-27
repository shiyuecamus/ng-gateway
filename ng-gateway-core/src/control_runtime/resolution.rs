//! Closed native snapshot producers and their actual receiving/handoff owners.
use super::{ActionSnapshot, ClientIntent, ControlJsonBytes, MethodSnapshot, PointSnapshot};
use ng_gateway_domain::{
    error::{NGError, NGResult},
    json_bound::map_bound,
    json_copy::{self, CopyError, Source},
};
use ng_gateway_models::value::NGValue;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{BackingOwner, Shared},
};
use ng_gateway_sdk::{
    error::{DriverError, DriverResult},
    ingress::scalar::JsonScalar,
    southward::validation::ActionInputStorage,
};
use serde::{Serialize, Serializer};
use serde_json::Value;
use std::{
    fmt::Arguments,
    io::{ErrorKind as StdErrorKind, Result as StdResult},
    ops::Deref,
};

/// Only the closed native serializers may enter the funded byte writer.
pub(super) enum ControlJson<'a> {
    /// Existing authenticated client intent, with its original field order.
    Client(&'a ClientIntent<'a>),
    /// Original point logical/wire evidence.
    Point(&'a PointSnapshot<'a>),
    /// Original ordered action parameter evidence.
    Action(&'a ActionSnapshot<'a>),
    /// The approved signature and ordered typed Method inputs.
    Method(&'a MethodSnapshot<'a>),
}
impl Serialize for ControlJson<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Client(value) => value.serialize(serializer),
            Self::Point(value) => value.serialize(serializer),
            Self::Action(value) => value.serialize(serializer),
            Self::Method(value) => value.serialize(serializer),
        }
    }
}

/// Resolve input directly under the host receipt that will retain device work.
pub(super) struct ActionStorage<'a>(pub(super) &'a DataLease);

impl ActionInputStorage for ActionStorage<'_> {
    type Credit = ByteLease;
    type StagedText = BackingOwner<String, ByteLease>;

    fn reserve(&self, bytes: usize) -> Option<Self::Credit> {
        self.0.budget().reserve(bytes)
    }

    fn receive_scalar(
        &self,
        decoder: JsonScalar<'_>,
        output: &mut Self::Credit,
    ) -> StdResult<Option<NGValue>> {
        receive_scalar(decoder, self.0.budget(), output)
    }

    fn format(&self, arguments: Arguments<'_>) -> StdResult<String> {
        self.0.format(arguments)
    }

    fn format_staged(&self, arguments: Arguments<'_>) -> StdResult<Self::StagedText> {
        self.0.budget().format(arguments)
    }

    fn merge(&self, credit: &mut Self::Credit) -> StdResult<()> {
        self.0.merge(credit)
    }
}

fn receive_scalar(
    decoder: JsonScalar<'_>,
    original: &ByteBudget,
    output: &mut ByteLease,
) -> StdResult<Option<NGValue>> {
    if !output.is_admitted_by(original) {
        return Err(StdErrorKind::InvalidInput.into());
    }
    decoder.receive_with(
        |peak| {
            original
                .reserve(peak)
                .ok_or(StdErrorKind::OutOfMemory.into())
        },
        |backing, retained| backing.shrink_to(retained) && output.merge(backing),
    )
}

/// A typed request value is borrowed; a JSON conversion owns its new backing.
pub(super) enum PointLogical<'a> {
    /// Original ingress data remains under the real receiving capability.
    Incoming(&'a NGValue),
    /// Newly decoded variable data keeps its independent original-domain lease.
    Received(BackingOwner<NGValue, ByteLease>),
}
impl PointLogical<'_> {
    /// Admit the real decoded point before retaining its wire alias.
    pub(super) fn receive(
        decoder: JsonScalar<'_>,
        original: &ByteBudget,
    ) -> StdResult<Option<Self>> {
        let mut backing = ByteLease::new(original.clone());
        let value = receive_scalar(decoder, original, &mut backing)?;
        Ok(value.map(|value| Self::Received(BackingOwner::new(value, backing))))
    }

    /// Borrow the original exact value without another data conversion or copy.
    pub(super) fn value(&self) -> &NGValue {
        match self {
            Self::Incoming(value) => value,
            Self::Received(value) => value,
        }
    }
    /// Keep the actual source of the wire alias through its native driver handoff.
    pub(super) fn into_backing(self, receiving: &Shared<DataLease>) -> PointBacking {
        match self {
            Self::Incoming(_) => PointBacking::Incoming(receiving.clone()),
            Self::Received(value) => PointBacking::Received(value),
        }
    }
}

/// Concrete point ownership never invents a zero-credit receipt for an unknown alias.
pub(super) enum PointBacking {
    /// This is the real ingress token which already owns the typed input.
    Incoming(Shared<DataLease>),
    /// This value owns the new JSON-to-native payload shared by the wire value.
    Received(BackingOwner<NGValue, ByteLease>),
}
impl PointBacking {
    /// Transfer only into the existing native driver's actual receiving context.
    pub(super) fn transfer(self, receiving: &Shared<DataLease>) -> DriverResult<()> {
        match self {
            Self::Incoming(original) if Shared::ptr_eq(&original, receiving) => Ok(()),
            Self::Incoming(_) => Err(DriverError::DataAdmission),
            Self::Received(value) => {
                let logical = value
                    .transfer(receiving)
                    .map_err(|_| DriverError::DataAdmission)?;
                // The wire value still owns the same complete payload allocation.
                drop(logical);
                Ok(())
            }
        }
    }
}

/// One mutable, fully received target snapshot; metadata edits preserve the large native graph.
pub(super) struct TargetSnapshot {
    /// Actual JSON always retires before both of its original-domain reservations.
    value: Value,
    /// Native parsed payload and newly constructed metadata backing.
    backing: ByteLease,
    /// Bounded capacity for edits to the fixed point/action root object, not private byte precision.
    root_capacity: ByteLease,
}
impl Deref for TargetSnapshot {
    type Target = Value;
    fn deref(&self) -> &Self::Target {
        &self.value
    }
}
impl TargetSnapshot {
    /// Preserve original to_writer/from_slice behavior under the actual byte and parser owners.
    pub(super) fn receive(
        source: ControlJson<'_>,
        maximum: u64,
        receiving: &Shared<DataLease>,
    ) -> NGResult<Self> {
        if matches!(source, ControlJson::Client(_)) {
            return Err(NGError::DataAdmission);
        }
        let mut backing = ByteLease::new(receiving.budget().clone());
        let bytes = ControlJsonBytes::new(receiving.budget(), usize::try_from(maximum)?)?;
        let value = bytes.decode(source, receiving, &mut backing)?;
        Ok(Self {
            value,
            backing,
            root_capacity: ByteLease::new(receiving.budget().clone()),
        })
    }

    /// Add exactly the five original metadata fields without cloning the existing snapshot graph.
    pub(super) fn enrich(
        mut self,
        source: Source<'_>,
        receiving: &Shared<DataLease>,
    ) -> NGResult<Self> {
        if !self.backing.is_admitted_by(receiving.budget())
            || !matches!(source, Source::ResolutionMetadata { .. })
        {
            return Err(NGError::DataAdmission);
        }
        let original = self.value.as_object().ok_or(NGError::DataAdmission)?;
        // Point has nine root fields and action has five; no arbitrary object edit is admitted.
        if original.len() > 9 {
            return Err(NGError::DataAdmission);
        }
        let bound = map_bound(
            original
                .len()
                .checked_add(5)
                .ok_or(NGError::DataAdmission)?,
        )
        .map_err(|_| NGError::DataAdmission)?;
        if !self.root_capacity.grow(bound.peak) {
            return Err(NGError::DataAdmission);
        }
        let metadata =
            json_copy::to_value_into(receiving, source, &mut self.backing).map_err(|error| {
                match error {
                    CopyError::Capacity => NGError::DataAdmission,
                    CopyError::Json(error) => NGError::Json(error),
                }
            })?;
        let Value::Object(metadata) = metadata else {
            return Err(NGError::DataAdmission);
        };
        if metadata.len() != 5 {
            return Err(NGError::DataAdmission);
        }
        let target = self.value.as_object_mut().ok_or(NGError::DataAdmission)?;
        for (key, value) in metadata {
            // Only deviceName can replace a native point field. The BTreeMap retains its old key.
            let duplicate_key = if target.contains_key(&key) {
                key.capacity()
            } else {
                0
            };
            let replaced = target.insert(key, value);
            let replaced_bytes = match &replaced {
                Some(Value::String(text)) => text.capacity(),
                _ => 0,
            };
            drop(replaced);
            let retired = duplicate_key
                .checked_add(replaced_bytes)
                .ok_or(NGError::DataAdmission)?;
            let live = self
                .backing
                .bytes()
                .checked_sub(retired)
                .ok_or(NGError::DataAdmission)?;
            if !self.backing.shrink_to(live) {
                return Err(NGError::DataAdmission);
            }
        }
        Ok(self)
    }

    /// Move the actual graph and bounded root capacity into ControlLaunch's original token once.
    pub(super) fn transfer(self, receiving: &DataLease) -> NGResult<Value> {
        let Self {
            value,
            mut backing,
            mut root_capacity,
        } = self;
        if !backing.merge(&mut root_capacity) {
            drop(value);
            return Err(NGError::DataAdmission);
        }
        BackingOwner::new(value, backing)
            .transfer(receiving)
            .map_err(|_| NGError::DataAdmission)
    }
}
