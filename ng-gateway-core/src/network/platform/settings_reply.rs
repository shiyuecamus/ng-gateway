//! Original-domain receiving for NetworkManager wire replies and pending settings recovery.

use ng_gateway_domain::error::NGError;
use ng_gateway_runtime::{
    admission::{ByteBudget, ByteLease, DataLease},
    allocation::{BackingOwner, Shared},
};
use serde::{
    de::{self, DeserializeOwned, DeserializeSeed, MapAccess, SeqAccess, Visitor},
    Deserializer,
};
use std::{collections::HashMap, fmt, io, mem, ops::Deref};
use zbus::{
    wire::{serialized::Data, DynamicDeserialize},
    DynamicType, OwnedVariant, Signature, Type, Variant,
};

#[derive(Debug)]
pub(super) enum DecodeFailure {
    Capacity,
    Native(zbus::Error),
}

/// A complete typed native result keeps all receiving data credit independently of wire storage.
pub(super) struct NativeReply<T> {
    /// Native text/records are admitted before the official owned decoder can allocate them.
    data: BackingOwner<T, ByteLease>,
    /// Wire size supports the existing pending-profile receiving reservation.
    wire_len: usize,
}

impl<T: Type + DeserializeOwned> NativeReply<T> {
    /// Preserve ordinary native absence while returning original-domain capacity refusal.
    pub(super) fn receive(
        original: &ByteBudget,
        body: &zbus::message::Body,
    ) -> ng_gateway_domain::error::NGResult<Option<Self>> {
        match Self::decode(original, body.data(), body.signature()) {
            Ok(value) => Ok(Some(value)),
            Err(DecodeFailure::Native(_)) => Ok(None),
            Err(DecodeFailure::Capacity) => Err(NGError::network_admission(
                io::ErrorKind::OutOfMemory.into(),
            )),
        }
    }

    /// Validate the exact native type, count through the official seed without a DOM, then decode.
    pub(super) fn decode(
        original: &ByteBudget,
        data: &Data<'_, '_>,
        signature: &Signature,
    ) -> Result<Self, DecodeFailure> {
        let mut minimum = original
            .reserve(mem::size_of::<T>())
            .ok_or(DecodeFailure::Capacity)?;
        // Retain a conservative public wire/decode work reservation with the owned result.
        // Native transport queues and aliases still use the library's public capacity limits.
        if !minimum.grow(data.len()) {
            return Err(DecodeFailure::Capacity);
        }
        T::deserializer_for_signature(signature).map_err(DecodeFailure::Native)?;
        let mut scope = Scope {
            credit: minimum,
            receiving: None,
            used: 0,
            refused: false,
        };
        if let Err(error) = data.deserialize_with_seed(ReplyCount {
            scope: &mut scope,
            signature,
        }) {
            return Err(if scope.refused {
                DecodeFailure::Capacity
            } else {
                DecodeFailure::Native(error)
            });
        }
        let (value, _) = data
            .deserialize_for_dynamic_signature::<_, T>(signature)
            .map_err(DecodeFailure::Native)?;
        Ok(Self {
            data: BackingOwner::new(value, scope.credit),
            wire_len: data.len(),
        })
    }
}

impl<T> Deref for NativeReply<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.data
    }
}

/// Actual native settings retain the exact original receiving capacity until retirement.
pub(super) struct SettingsReply {
    data: BackingOwner<HashMap<String, HashMap<String, OwnedVariant>>, ByteLease>,
    wire_len: usize,
}

/// A fresh native result borrows the pending profile's already reserved receiving capacity.
pub(super) struct ReservedSettings {
    values: HashMap<String, HashMap<String, OwnedVariant>>,
    _receiving: Shared<DataLease>,
}

struct Scope<'a> {
    credit: ByteLease,
    receiving: Option<&'a DataLease>,
    used: usize,
    refused: bool,
}

impl Scope<'_> {
    fn reserve<E: de::Error>(&mut self, bytes: usize) -> Result<(), E> {
        let next = self.used.checked_add(bytes).ok_or_else(|| {
            self.refused = true;
            E::custom("GetSettings capacity overflow")
        })?;
        let admitted = match self.receiving {
            Some(receiving) => {
                let capacity = receiving.bytes();
                next <= capacity || receiving.grow(next - capacity).is_ok()
            }
            None => self.credit.grow(bytes),
        };
        if !admitted {
            self.refused = true;
            return Err(E::custom("original GetSettings data admission refused"));
        }
        self.used = next;
        Ok(())
    }
    fn text<E: de::Error>(&mut self, bytes: usize) -> Result<(), E> {
        let bytes = bytes.checked_mul(2).ok_or_else(|| {
            self.refused = true;
            E::custom("GetSettings text capacity overflow")
        })?;
        self.reserve(bytes)
    }
    fn record<E: de::Error>(&mut self, bytes: usize) -> Result<(), E> {
        let bytes = bytes.checked_mul(2).ok_or_else(|| {
            self.refused = true;
            E::custom("GetSettings record capacity overflow")
        })?;
        self.reserve(bytes)
    }
}

struct Count<'a, 'b>(&'a mut Scope<'b>);

/// Select the actual checked reply schema while sharing the existing recursive record counter.
struct ReplyCount<'a, 'b, 's> {
    /// One original-domain admission includes every nested scalar/record/text allocation.
    scope: &'a mut Scope<'b>,
    /// Borrowed native signature; the owned target type was independently validated first.
    signature: &'s Signature,
}

impl DynamicType for ReplyCount<'_, '_, '_> {
    fn signature(&self) -> Signature {
        self.signature.clone()
    }
}

impl<'de> DeserializeSeed<'de> for ReplyCount<'_, '_, '_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        Count(self.scope).deserialize(deserializer)
    }
}

impl DynamicType for Count<'_, '_> {
    fn signature(&self) -> Signature {
        <HashMap<String, HashMap<String, OwnedVariant>> as Type>::SIGNATURE.clone()
    }
}

impl<'de> DeserializeSeed<'de> for Count<'_, '_> {
    type Value = ();
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

macro_rules! scalar {
    ($method:ident, $kind:ty) => {
        fn $method<E: de::Error>(self, _: $kind) -> Result<(), E> {
            self.0.record(mem::size_of::<Variant<'static>>())
        }
    };
}

impl<'de> Visitor<'de> for Count<'_, '_> {
    type Value = ();
    fn expecting(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output.write_str("native GetSettings data")
    }
    scalar!(visit_bool, bool);
    scalar!(visit_u8, u8);
    scalar!(visit_u16, u16);
    scalar!(visit_u32, u32);
    scalar!(visit_u64, u64);
    scalar!(visit_i8, i8);
    scalar!(visit_i16, i16);
    scalar!(visit_i32, i32);
    scalar!(visit_i64, i64);
    scalar!(visit_f32, f32);
    scalar!(visit_f64, f64);

    fn visit_str<E: de::Error>(self, value: &str) -> Result<(), E> {
        self.0.text(value.len())
    }
    fn visit_borrowed_str<E: de::Error>(self, value: &'de str) -> Result<(), E> {
        self.visit_str(value)
    }
    fn visit_string<E: de::Error>(self, value: String) -> Result<(), E> {
        self.visit_str(&value)
    }
    fn visit_bytes<E: de::Error>(self, value: &[u8]) -> Result<(), E> {
        self.0.text(value.len())?;
        let bytes = value
            .len()
            .checked_mul(mem::size_of::<Variant<'static>>())
            .ok_or_else(|| {
                self.0.refused = true;
                E::custom("GetSettings byte records overflow")
            })?;
        self.0.record(bytes)
    }
    fn visit_borrowed_bytes<E: de::Error>(self, value: &'de [u8]) -> Result<(), E> {
        self.visit_bytes(value)
    }
    fn visit_byte_buf<E: de::Error>(self, value: Vec<u8>) -> Result<(), E> {
        self.visit_bytes(&value)
    }
    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        self.0.record(mem::size_of::<Variant<'static>>())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut values: A) -> Result<(), A::Error> {
        while values.next_element_seed(Count(self.0))?.is_some() {
            self.0.record(mem::size_of::<Variant<'static>>())?;
        }
        Ok(())
    }
    fn visit_map<A: MapAccess<'de>>(self, mut values: A) -> Result<(), A::Error> {
        let record = mem::size_of::<(String, OwnedVariant)>()
            .max(mem::size_of::<(String, HashMap<String, OwnedVariant>)>())
            .max(mem::size_of::<(Variant<'static>, Variant<'static>)>());
        while values.next_key_seed(Count(self.0))?.is_some() {
            self.0.record(record)?;
            values.next_value_seed(Count(self.0))?;
        }
        Ok(())
    }
}

impl SettingsReply {
    /// Keep native optional reads separate from original-domain capacity refusal.
    pub(super) fn receive(
        original: &ByteBudget,
        body: &zbus::message::Body,
    ) -> ng_gateway_domain::error::NGResult<Option<Self>> {
        match Self::decode(original, body.data(), body.signature()) {
            Ok(settings) => Ok(Some(settings)),
            Err(DecodeFailure::Native(error)) => {
                drop(error);
                Ok(None)
            }
            Err(DecodeFailure::Capacity) => Err(NGError::network_admission(
                io::ErrorKind::OutOfMemory.into(),
            )),
        }
    }

    /// Admit visible native data records/text using the official seed without a DOM.
    /// The retained capacity covers borrowed/native-owned overlap; no private map node is measured.
    pub(super) fn decode(
        original: &ByteBudget,
        data: &Data<'_, '_>,
        signature: &Signature,
    ) -> Result<Self, DecodeFailure> {
        let received = NativeReply::<HashMap<String, HashMap<String, OwnedVariant>>>::decode(
            original, data, signature,
        )?;
        Ok(Self {
            data: received.data,
            wire_len: received.wire_len,
        })
    }

    /// Retire the observed map while keeping capacity for a fresh read and one boolean update.
    /// Eligible Wi-Fi profiles already contain the connection/type records; a second public-data
    /// capacity admits the missing autoconnect key/value and overlap before any native mutation.
    pub(super) fn prepare_autoconnect_cleanup(self) -> io::Result<DataLease> {
        let original = self.data.retained().budget().clone();
        let receiving = DataLease::from(ByteLease::new(original));
        let values = self.data.transfer(&receiving)?;
        drop(values);
        let extra = receiving
            .bytes()
            .checked_add(self.wire_len)
            .ok_or(io::ErrorKind::OutOfMemory)?;
        receiving.grow(extra)?;
        Ok(receiving)
    }

    /// Fresh decoding consumes reserved capacity first; larger native results may grow it only
    /// in the same original domain. Refusal never discards the caller's pending recovery record.
    pub(super) fn receive_reserved(
        receiving: Shared<DataLease>,
        body: &zbus::message::Body,
    ) -> ng_gateway_domain::error::NGResult<Option<ReservedSettings>> {
        let mut scope = Scope {
            credit: ByteLease::new(receiving.budget().clone()),
            receiving: Some(&receiving),
            used: 0,
            refused: false,
        };
        let prepare = (|| -> Result<(), zbus::Error> {
            scope.reserve::<zbus::Error>(mem::size_of::<
                HashMap<String, HashMap<String, OwnedVariant>>,
            >())?;
            scope.reserve::<zbus::Error>(body.len())?;
            <HashMap<String, HashMap<String, OwnedVariant>> as DynamicDeserialize>::deserializer_for_signature(body.signature())?;
            body.data().deserialize_with_seed(Count(&mut scope))?;
            Ok(())
        })();
        if let Err(error) = prepare {
            return if scope.refused {
                Err(NGError::network_admission(
                    io::ErrorKind::OutOfMemory.into(),
                ))
            } else {
                drop(error);
                Ok(None)
            };
        }
        drop(scope);
        match body.deserialize::<HashMap<String, HashMap<String, OwnedVariant>>>() {
            Ok(values) => Ok(Some(ReservedSettings {
                values,
                _receiving: receiving,
            })),
            Err(_) => Ok(None),
        }
    }

    pub(super) fn modify(
        self,
        change: impl FnOnce(&mut HashMap<String, HashMap<String, OwnedVariant>>) -> io::Result<()>,
    ) -> io::Result<Self> {
        let mut result = Ok(());
        let wire_len = self.wire_len;
        let data = self.data.map(|mut values| {
            result = change(&mut values);
            values
        });
        result?;
        Ok(Self { data, wire_len })
    }
}

impl Deref for SettingsReply {
    type Target = HashMap<String, HashMap<String, OwnedVariant>>;
    fn deref(&self) -> &Self::Target {
        &self.data
    }
}

impl ReservedSettings {
    pub(super) fn set_autoconnect(&mut self, value: bool) -> io::Result<()> {
        let section = self
            .values
            .get_mut("connection")
            .ok_or(io::ErrorKind::InvalidData)?;
        if let Some(current) = section.get_mut("autoconnect") {
            *current = OwnedVariant::from(value);
        } else {
            let mut key = String::new();
            key.try_reserve_exact("autoconnect".len())
                .map_err(|_| io::ErrorKind::OutOfMemory)?;
            if key.capacity() != "autoconnect".len() {
                return Err(io::ErrorKind::OutOfMemory.into());
            }
            key.push_str("autoconnect");
            section
                .try_reserve(1)
                .map_err(|_| io::ErrorKind::OutOfMemory)?;
            section.insert(key, OwnedVariant::from(value));
        }
        Ok(())
    }
}

impl Deref for ReservedSettings {
    type Target = HashMap<String, HashMap<String, OwnedVariant>>;
    fn deref(&self) -> &Self::Target {
        &self.values
    }
}

#[cfg(test)]
mod native_input_tests {
    use super::*;
    use zbus::wire::{serialized::Context, to_bytes, LE};

    /// All three actual capability schemas preserve complete owned values and reject partial quota.
    fn capability_roundtrip<T>(expected: T) -> Result<(), Box<dyn std::error::Error>>
    where
        T: Type + serde::Serialize + DeserializeOwned + fmt::Debug + PartialEq,
    {
        let original = ByteBudget::try_new(1024 * 1024)?;
        let baseline = original.used_bytes();
        let data = to_bytes(Context::new(LE, 0), &expected)?;
        let decoded = NativeReply::<T>::decode(&original, &data, T::SIGNATURE)
            .map_err(|error| io::Error::other(format!("native receive: {error:?}")))?;
        assert_eq!(&*decoded, &expected);
        let retained = original.used_bytes() - baseline;
        assert!(retained > data.len());
        drop(decoded);
        assert_eq!(original.used_bytes(), baseline);
        for spare in [0, retained - 1] {
            let pressure = original
                .reserve(original.limit() - baseline - spare)
                .ok_or("native quota fixture")?;
            let pressured = original.used_bytes();
            assert!(matches!(
                NativeReply::<T>::decode(&original, &data, T::SIGNATURE),
                Err(DecodeFailure::Capacity)
            ));
            assert_eq!(original.used_bytes(), pressured);
            drop(pressure);
        }
        let decoded = NativeReply::<T>::decode(&original, &data, T::SIGNATURE)
            .map_err(|error| io::Error::other(format!("native retry: {error:?}")))?;
        drop(data);
        assert_eq!(&*decoded, &expected);
        drop(decoded);
        assert_eq!(original.used_bytes(), baseline);
        Ok(())
    }

    /// Properties.Get returns the original variant string, including full Unicode text.
    #[test]
    fn capability_version_variant_receives_before_owned_decode_and_recovers(
    ) -> Result<(), Box<dyn std::error::Error>> {
        capability_roundtrip(OwnedVariant::try_from(Variant::from("1.46.0-本地"))?)
    }

    /// GetDevices keeps every validated object path, without truncating the native device array.
    #[test]
    fn capability_device_paths_receive_complete_array_and_recover_same_domain(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let paths = (0..31)
            .map(|index| {
                zbus::OwnedObjectPath::try_from(format!(
                    "/org/freedesktop/NetworkManager/Devices/{index}"
                ))
            })
            .collect::<Result<Vec<_>, _>>()?;
        capability_roundtrip(paths)?;
        capability_roundtrip(Vec::<zbus::OwnedObjectPath>::new())
    }

    /// GetAll retains unknown/nested property values as well as actual DeviceType/Interface fields.
    #[test]
    fn capability_properties_preserve_complete_native_map_and_refusal_is_not_absence(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let nested = HashMap::from([("vendor".to_owned(), OwnedVariant::from(17u64))]);
        capability_roundtrip(HashMap::from([
            ("DeviceType".to_owned(), OwnedVariant::from(2u32)),
            (
                "Interface".to_owned(),
                OwnedVariant::try_from(Variant::from("wlan20"))?,
            ),
            ("Nested".to_owned(), OwnedVariant::from(nested)),
            (
                "Rates".to_owned(),
                OwnedVariant::try_from(Variant::from(vec![1.25f64, 6.0]))?,
            ),
        ]))?;
        let original = ByteBudget::try_new(8192)?;
        let message = zbus::Message::signal("/nm", "org.ng_gateway.Native", "Reply")
            .build(&OwnedVariant::try_from(Variant::from("1.46.0"))?)?;
        let pressure = original
            .reserve(original.limit() - original.used_bytes())
            .ok_or("reply pressure")?;
        assert!(matches!(
            NativeReply::<OwnedVariant>::receive(&original, &message.body()),
            Err(ng_gateway_domain::error::NGError::NetworkAdmission(
                ng_gateway_domain::error::network::NetworkAdmissionError::Capacity(_)
            ))
        ));
        drop(pressure);
        assert!(
            NativeReply::<Vec<zbus::OwnedObjectPath>>::receive(&original, &message.body())?
                .is_none()
        );
        assert!(NativeReply::<OwnedVariant>::receive(&original, &message.body())?.is_some());
        Ok(())
    }

    fn settings() -> Result<HashMap<String, HashMap<String, OwnedVariant>>, zbus::Error> {
        Ok(HashMap::from([
            (
                "connection".into(),
                HashMap::from([
                    (
                        "id".into(),
                        OwnedVariant::try_from(Variant::from("office 字"))?,
                    ),
                    ("autoconnect".into(), OwnedVariant::from(true)),
                    ("timestamp".into(), OwnedVariant::from(42u64)),
                ]),
            ),
            (
                "ipv4".into(),
                HashMap::from([
                    (
                        "method".into(),
                        OwnedVariant::try_from(Variant::from("auto"))?,
                    ),
                    (
                        "dns".into(),
                        OwnedVariant::try_from(Variant::from(vec![0x08080808u32, 0x01010101]))?,
                    ),
                    (
                        "dns-search".into(),
                        OwnedVariant::try_from(Variant::from(vec!["corp.local", "办公室"]))?,
                    ),
                ]),
            ),
        ]))
    }

    #[test]
    fn official_wire_result_keeps_all_native_values_and_actual_retained_credit(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = ByteBudget::try_new(1024 * 1024)?;
        let before = original.used_bytes();
        let expected = settings()?;
        let data = to_bytes(Context::new(LE, 0), &expected)?;
        let decoded = SettingsReply::decode(
            &original,
            &data,
            <HashMap<String, HashMap<String, OwnedVariant>> as Type>::SIGNATURE,
        )
        .map_err(|error| io::Error::other(format!("settings receive: {error:?}")))?;
        assert_eq!(&*decoded, &expected);
        assert!(original.used_bytes() > before);
        drop(data);
        assert_eq!(
            decoded
                .get("connection")
                .and_then(|value| value.get("timestamp")),
            expected
                .get("connection")
                .and_then(|value| value.get("timestamp"))
        );
        drop(decoded);
        assert_eq!(original.used_bytes(), before);
        Ok(())
    }

    #[test]
    fn zero_and_partial_quota_refuse_without_publishing_then_recover_same_domain(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = ByteBudget::try_new(1024 * 1024)?;
        let before = original.used_bytes();
        let data = to_bytes(Context::new(LE, 0), &settings()?)?;
        let signature = <HashMap<String, HashMap<String, OwnedVariant>> as Type>::SIGNATURE;
        let full = SettingsReply::decode(&original, &data, signature)
            .map_err(|error| io::Error::other(format!("{error:?}")))?;
        let retained = original.used_bytes() - before;
        drop(full);
        assert_eq!(original.used_bytes(), before);
        for spare in [0, retained - 1] {
            let pressure = original
                .reserve(original.limit() - before - spare)
                .ok_or("settings quota fixture")?;
            let pressured = original.used_bytes();
            assert!(matches!(
                SettingsReply::decode(&original, &data, signature),
                Err(DecodeFailure::Capacity)
            ));
            assert_eq!(original.used_bytes(), pressured);
            drop(pressure);
        }
        let received = SettingsReply::decode(&original, &data, signature)
            .map_err(|error| io::Error::other(format!("{error:?}")))?;
        drop(received);
        assert_eq!(original.used_bytes(), before);
        Ok(())
    }

    #[test]
    fn official_nested_variants_and_empty_containers_preserve_native_result(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = ByteBudget::try_new(1024 * 1024)?;
        let nested = HashMap::from([("field".to_string(), OwnedVariant::from(17u32))]);
        let expected = HashMap::from([(
            "section".to_string(),
            HashMap::from([
                ("nested".to_string(), OwnedVariant::from(nested)),
                (
                    "empty".to_string(),
                    OwnedVariant::try_from(Variant::from(Vec::<String>::new()))?,
                ),
                (
                    "bytes".to_string(),
                    OwnedVariant::try_from(Variant::from(vec![0u8, 255, 17]))?,
                ),
            ]),
        )]);
        let data = to_bytes(Context::new(LE, 0), &expected)?;
        let received = SettingsReply::decode(
            &original,
            &data,
            <HashMap<String, HashMap<String, OwnedVariant>> as Type>::SIGNATURE,
        )
        .map_err(|error| io::Error::other(format!("{error:?}")))?;
        assert_eq!(&*received, &expected);
        let received = received.modify(|values| {
            values.remove("section");
            Ok(())
        })?;
        assert!(received.is_empty());
        Ok(())
    }

    #[test]
    fn malformed_and_signature_errors_remain_native_not_quota_absence(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = ByteBudget::try_new(1024 * 1024)?;
        let before = original.used_bytes();
        let encoded = to_bytes(Context::new(LE, 0), &settings()?)?;
        // The final byte can be ignored padding; use the native codec as the oracle
        // for every prefix instead of assuming that a particular cut is invalid.
        let signature = <HashMap<String, HashMap<String, OwnedVariant>> as Type>::SIGNATURE;
        let mut failures = 0;
        for end in 0..encoded.len() {
            let data = Data::new(encoded.bytes()[..end].to_vec(), Context::new(LE, 0));
            let native = data.deserialize::<HashMap<String, HashMap<String, OwnedVariant>>>();
            let received = SettingsReply::decode(&original, &data, signature);
            match (native, received) {
                (Ok((expected, _)), Ok(actual)) => assert_eq!(&*actual, &expected),
                (Err(_), Err(DecodeFailure::Native(error))) => {
                    assert!(!error.to_string().is_empty());
                    failures += 1;
                }
                _ => return Err(io::Error::other("settings prefix changed native result").into()),
            }
            assert_eq!(original.used_bytes(), before);
        }
        assert!(failures > 0);
        assert!(matches!(
            SettingsReply::decode(&original, &encoded, <u32 as Type>::SIGNATURE),
            Err(DecodeFailure::Native(_))
        ));
        assert_eq!(original.used_bytes(), before);
        Ok(())
    }

    #[test]
    fn actual_body_optional_receiver_distinguishes_native_absence_from_capacity(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = ByteBudget::try_new(1024 * 1024)?;
        let before = original.used_bytes();
        let expected = settings()?;
        let message = zbus::Message::signal("/settings", "org.ng_gateway.Settings", "Changed")
            .build(&expected)?;
        let body = message.body();
        let received = SettingsReply::receive(&original, &body)?.ok_or("valid settings absent")?;
        assert_eq!(&*received, &expected);
        assert!(original.used_bytes() > before);
        drop(received);
        assert_eq!(original.used_bytes(), before);
        let pressure = original
            .reserve(original.limit() - before)
            .ok_or("body pressure fixture")?;
        assert!(matches!(
            SettingsReply::receive(&original, &body),
            Err(ng_gateway_domain::error::NGError::NetworkAdmission(
                ng_gateway_domain::error::network::NetworkAdmissionError::Capacity(_)
            ))
        ));
        drop(pressure);
        let wrong = zbus::Message::signal("/settings", "org.ng_gateway.Settings", "Changed")
            .build(&42u32)?;
        assert!(SettingsReply::receive(&original, &wrong.body())?.is_none());
        let recovered =
            SettingsReply::receive(&original, &body)?.ok_or("settings did not recover")?;
        drop(recovered);
        assert_eq!(original.used_bytes(), before);
        Ok(())
    }
}
