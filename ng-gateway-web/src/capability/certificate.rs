//! Original-domain typed certificate JSON, DER and publication ownership.

use super::ObservationBody;
use base64::Engine as _;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use ng_gateway_domain::{
    error::{NGError, NGResult},
    ports::capability::{CapabilityResult, ObservationPublication},
};
use ng_gateway_runtime::admission::ByteLease;
use ng_gateway_sdk::{
    northward::opcua_server::{OpcuaServerCertSummary, PublicCertificate},
    southward::opcua_client::ClientIdentity,
};
use serde::{
    de::{DeserializeSeed, Error as _, MapAccess, SeqAccess, Visitor},
    Deserialize, Deserializer,
};
use sha2::{Digest, Sha256};
use std::{fmt, marker::PhantomData, mem::size_of, sync::Arc};

/// Owned DTO fields retire before their actual original credit and publication owner.
pub(crate) struct Owned<T> {
    value: T,
    _credit: ByteLease,
    publication: Arc<dyn ObservationPublication>,
}
impl<T> AsRef<T> for Owned<T> {
    fn as_ref(&self) -> &T {
        &self.value
    }
}
impl<T> Owned<T> {
    /// Borrow the original publication authority without constructing another domain.
    pub(crate) fn publication(&self) -> &Arc<dyn ObservationPublication> {
        &self.publication
    }
}
impl Owned<ClientIdentity> {
    /// Decode the exact client identity using pre-admitted strings and arrays.
    pub(crate) async fn decode(result: CapabilityResult) -> NGResult<Self> {
        decode(result).await
    }
    /// Decode and verify public DER while retaining the same original host domain.
    pub(crate) fn der(&self) -> NGResult<Option<Der>> {
        match &self.value {
            ClientIdentity::None => Ok(None),
            ClientIdentity::Secure {
                der_base64,
                sha256_hex,
            } => decode_der(der_base64, sha256_hex, &self.publication).map(Some),
        }
    }
}
impl Owned<PublicCertificate> {
    /// Decode the server identity and all summary metadata under the original host grant.
    pub(crate) async fn decode(result: CapabilityResult) -> NGResult<Self> {
        decode(result).await
    }
    /// Decode and verify the public bytes once; metadata and download share this exact identity.
    pub(crate) fn der(&self) -> NGResult<Der> {
        decode_der(
            &self.value.der_base64,
            &self.value.sha256_hex,
            &self.publication,
        )
    }
}

/// Binary backing keeps both actual byte credit and publication authority through every slice.
pub(crate) struct Der {
    bytes: Vec<u8>,
    _credit: ByteLease,
    publication: Arc<dyn ObservationPublication>,
}
impl AsRef<[u8]> for Der {
    fn as_ref(&self) -> &[u8] {
        &self.bytes
    }
}
impl From<Der> for ObservationBody {
    /// Transfer admitted data and its original publication without copying the payload.
    fn from(der: Der) -> Self {
        let size = der.bytes.len() as u64;
        let publication = Arc::clone(&der.publication);
        Self {
            bytes: Bytes::from_owner(der),
            publication,
            size,
            failed: false,
        }
    }
}

fn exhausted() -> NGError {
    NGError::ResourceExhausted("original host certificate work".into())
}
fn invalid() -> NGError {
    NGError::ConfigurationError("invalid native public certificate response".into())
}

fn decode_der(
    encoded: &str,
    digest: &str,
    publication: &Arc<dyn ObservationPublication>,
) -> NGResult<Der> {
    publication.check()?;
    if encoded.is_empty() || encoded.len() > 90_000 || digest.len() != 64 {
        return Err(invalid());
    }
    let capacity = base64::decoded_len_estimate(encoded.len());
    if capacity > 64 * 1024 + 2 {
        return Err(invalid());
    }
    let credit = publication
        .host_budget()
        .reserve(capacity)
        .ok_or_else(exhausted)?;
    let mut result = Der {
        bytes: Vec::new(),
        _credit: credit,
        publication: Arc::clone(publication),
    };
    result
        .bytes
        .try_reserve_exact(capacity)
        .map_err(|_| exhausted())?;
    if result.bytes.capacity() != capacity {
        return Err(exhausted());
    }
    result.bytes.resize(capacity, 0);
    let written = base64::engine::general_purpose::STANDARD
        .decode_slice(encoded, &mut result.bytes)
        .map_err(|_| invalid())?;
    if written == 0 || written > 64 * 1024 {
        return Err(invalid());
    }
    result.bytes.truncate(written);
    let mut expected = [0u8; 32];
    hex::decode_to_slice(digest, &mut expected).map_err(|_| invalid())?;
    if <[u8; 32]>::from(Sha256::digest(&result.bytes)) != expected {
        return Err(invalid());
    }
    publication.check()?;
    Ok(result)
}

/// One accumulating owner; it uses the host's existing budget and never allocates a pool.
struct Scope {
    credit: ByteLease,
    exhausted: bool,
}
impl Scope {
    /// Retire an admitted temporary string before returning its exact credit.
    fn release_text<E: serde::de::Error>(&mut self, value: String) -> Result<(), E> {
        let capacity = value.capacity();
        drop(value);
        let remaining = self
            .credit
            .bytes()
            .checked_sub(capacity)
            .ok_or_else(|| E::custom("certificate temporary credit invariant"))?;
        if !self.credit.shrink_to(remaining) {
            return Err(E::custom("certificate temporary credit invariant"));
        }
        Ok(())
    }

    fn reserve<E: serde::de::Error>(&mut self, bytes: usize) -> Result<(), E> {
        if !self.credit.grow(bytes) {
            self.exhausted = true;
            return Err(E::custom(
                "original certificate allocation admission refused",
            ));
        }
        Ok(())
    }
    fn string<E: serde::de::Error>(&mut self, text: &str) -> Result<String, E> {
        self.reserve::<E>(text.len())?;
        let mut result = String::new();
        result.try_reserve_exact(text.len()).map_err(|_| {
            self.exhausted = true;
            E::custom("admitted certificate text allocation failed")
        })?;
        if result.capacity() != text.len() {
            self.exhausted = true;
            return Err(E::custom("certificate text backing differs from admission"));
        }
        result.push_str(text);
        Ok(result)
    }
    fn push<E: serde::de::Error>(
        &mut self,
        values: &mut Vec<String>,
        value: String,
    ) -> Result<(), E> {
        if values.len() == values.capacity() {
            let old = values
                .capacity()
                .checked_mul(size_of::<String>())
                .ok_or_else(|| E::custom("certificate vector layout overflow"))?;
            let next = values
                .capacity()
                .checked_mul(2)
                .map(|n| n.max(4))
                .ok_or_else(|| E::custom("certificate vector growth overflow"))?;
            let bytes = next
                .checked_mul(size_of::<String>())
                .ok_or_else(|| E::custom("certificate vector layout overflow"))?;
            // Both old and replacement backing may coexist during allocator growth.
            self.reserve::<E>(bytes)?;
            values.try_reserve_exact(next - values.len()).map_err(|_| {
                self.exhausted = true;
                E::custom("admitted certificate vector allocation failed")
            })?;
            if values.capacity() != next {
                self.exhausted = true;
                return Err(E::custom(
                    "certificate vector backing differs from admission",
                ));
            }
            let remaining = self
                .credit
                .bytes()
                .checked_sub(old)
                .ok_or_else(|| E::custom("certificate credit invariant"))?;
            if !self.credit.shrink_to(remaining) {
                return Err(E::custom("certificate credit invariant"));
            }
        }
        values.push(value);
        Ok(())
    }
}

trait Decode: Sized {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error>;
}
struct Seed<'a, T>(&'a mut Scope, PhantomData<T>);
impl<'de, T: Decode> DeserializeSeed<'de> for Seed<'_, T> {
    type Value = T;
    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<T, D::Error> {
        T::decode(self.0, deserializer)
    }
}

/// Borrow a complete lexical value before invoking any typed parser or diagnostic path.
fn raw_value<'de, D: Deserializer<'de>>(
    deserializer: D,
    first: u8,
) -> Result<&'de serde_json::value::RawValue, D::Error> {
    let raw = <&serde_json::value::RawValue>::deserialize(deserializer)?;
    if raw.get().as_bytes().first() != Some(&first) {
        return Err(D::Error::custom("unexpected certificate field type"));
    }
    Ok(raw)
}

impl Decode for String {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        struct Text<'a>(&'a mut Scope);
        impl<'de> Visitor<'de> for Text<'_> {
            type Value = String;
            fn expecting(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
                output.write_str("certificate text")
            }
            fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<String, E> {
                self.0.string(text)
            }
        }
        let raw = raw_value(deserializer, b'"')?;
        let mut parser = serde_json::Deserializer::from_str(raw.get());
        parser
            .deserialize_str(Text(scope))
            .map_err(|_| D::Error::custom("invalid certificate text"))
    }
}
impl Decode for Vec<String> {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        struct Strings<'a>(&'a mut Scope);
        impl<'de> Visitor<'de> for Strings<'_> {
            type Value = Vec<String>;
            fn expecting(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
                output.write_str("certificate names")
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut sequence: A,
            ) -> Result<Self::Value, A::Error> {
                let mut result = Vec::new();
                while let Some(value) =
                    sequence.next_element_seed(Seed::<String>(self.0, PhantomData))?
                {
                    self.0.push::<A::Error>(&mut result, value)?;
                }
                Ok(result)
            }
        }
        let raw = raw_value(deserializer, b'[')?;
        let mut parser = serde_json::Deserializer::from_str(raw.get());
        parser
            .deserialize_seq(Strings(scope))
            .map_err(|_| D::Error::custom("invalid certificate name array"))
    }
}
impl Decode for i64 {
    fn decode<'de, D: Deserializer<'de>>(_: &mut Scope, deserializer: D) -> Result<Self, D::Error> {
        let raw = <&serde_json::value::RawValue>::deserialize(deserializer)?;
        let text = raw.get();
        // i64 parsing is delegated to std; floating-point fallback is never entered.
        if text.len() > 20
            || !text
                .as_bytes()
                .first()
                .is_some_and(|byte| byte.is_ascii_digit() || *byte == b'-')
        {
            return Err(D::Error::custom("invalid certificate integer"));
        }
        text.parse()
            .map_err(|_| D::Error::custom("invalid certificate integer"))
    }
}
impl Decode for DateTime<Utc> {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let text = String::decode(scope, deserializer)?;
        let parsed = text
            .parse()
            .map_err(|_| D::Error::custom("invalid certificate timestamp"));
        scope.release_text::<D::Error>(text)?;
        parsed
    }
}

macro_rules! object {
    ($name:ident { $( $variant:ident / $field:ident : $wire:literal => $kind:ty ),+ $(,)? }) => {
        impl Decode for $name {
            fn decode<'de, D: Deserializer<'de>>(scope: &mut Scope, deserializer: D) -> Result<Self, D::Error> {
                enum Field { $( $variant ),+ }
                impl<'de> Deserialize<'de> for Field {
                    fn deserialize<F: Deserializer<'de>>(deserializer: F) -> Result<Self, F::Error> {
                        struct Fields;
                        impl<'de> Visitor<'de> for Fields {
                            type Value = Field;
                            fn expecting(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result { output.write_str("certificate field") }
                            fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<Field, E> {
                                match text { $( $wire => Ok(Field::$variant), )+
                                    _ => Err(E::custom("unknown certificate field")), }
                            }
                        }
                        deserializer.deserialize_identifier(Fields)
                    }
                }
                struct Object<'a>(&'a mut Scope);
                impl<'de> Visitor<'de> for Object<'_> {
                    type Value = $name;
                    fn expecting(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result { output.write_str(stringify!($name)) }
                    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                        $( let mut $field = None; )+
                        while let Some(field) = map.next_key::<Field>()? {
                            match field { $( Field::$variant => {
                                if $field.is_some() { return Err(A::Error::duplicate_field($wire)); }
                                $field = Some(map.next_value_seed(Seed::<$kind>(self.0, PhantomData))?);
                            } ),+ }
                        }
                        Ok($name { $( $field: $field.ok_or_else(|| A::Error::missing_field($wire))? ),+ })
                    }
                }
                let raw = raw_value(deserializer, b'{')?;
                let mut parser = serde_json::Deserializer::from_str(raw.get());
                parser.deserialize_map(Object(scope)).map_err(|_| D::Error::custom("invalid certificate object"))
            }
        }
    };
}
object!(OpcuaServerCertSummary {
    ThumbprintHex / thumbprint_hex: "thumbprint_hex" => String,
    CommonName / common_name: "common_name" => String,
    SanUri / san_uri: "san_uri" => String,
    SanHostnames / san_hostnames: "san_hostnames" => Vec<String>,
    SanIps / san_ips: "san_ips" => Vec<String>,
    NotBefore / not_before: "not_before" => DateTime<Utc>,
    NotAfter / not_after: "not_after" => DateTime<Utc>,
    DaysToExpiry / days_to_expiry: "days_to_expiry" => i64,
    Health / health: "health" => String,
});
object!(PublicCertificate {
    DerBase64 / der_base64: "der_base64" => String,
    Sha256Hex / sha256_hex: "sha256_hex" => String,
    Summary / summary: "summary" => OpcuaServerCertSummary,
});

impl Decode for ClientIdentity {
    fn decode<'de, D: Deserializer<'de>>(
        scope: &mut Scope,
        deserializer: D,
    ) -> Result<Self, D::Error> {
        enum Field {
            Mode,
            DerBase64,
            Sha256Hex,
        }
        impl<'de> Deserialize<'de> for Field {
            fn deserialize<F: Deserializer<'de>>(deserializer: F) -> Result<Self, F::Error> {
                struct Fields;
                impl<'de> Visitor<'de> for Fields {
                    type Value = Field;
                    fn expecting(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
                        output.write_str("client identity field")
                    }
                    fn visit_str<E: serde::de::Error>(self, text: &str) -> Result<Field, E> {
                        match text {
                            "mode" => Ok(Field::Mode),
                            "der_base64" => Ok(Field::DerBase64),
                            "sha256_hex" => Ok(Field::Sha256Hex),
                            _ => Err(E::custom("unknown client identity field")),
                        }
                    }
                }
                deserializer.deserialize_identifier(Fields)
            }
        }
        enum Mode {
            None,
            Secure,
        }
        impl Decode for Mode {
            fn decode<'de, F: Deserializer<'de>>(
                scope: &mut Scope,
                deserializer: F,
            ) -> Result<Self, F::Error> {
                let text = String::decode(scope, deserializer)?;
                let mode = match text.as_str() {
                    "none" => Ok(Self::None),
                    "secure" => Ok(Self::Secure),
                    _ => Err(F::Error::custom("invalid client identity mode")),
                };
                scope.release_text::<F::Error>(text)?;
                mode
            }
        }
        struct Identity<'a>(&'a mut Scope);
        impl<'de> Visitor<'de> for Identity<'_> {
            type Value = ClientIdentity;
            fn expecting(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
                output.write_str("client public identity")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let (mut mode, mut der, mut digest) = (None, None, None);
                while let Some(field) = map.next_key::<Field>()? {
                    match field {
                        Field::Mode => {
                            if mode.is_some() {
                                return Err(A::Error::duplicate_field("mode"));
                            }
                            mode = Some(map.next_value_seed(Seed::<Mode>(self.0, PhantomData))?);
                        }
                        Field::DerBase64 => {
                            if der.is_some() {
                                return Err(A::Error::duplicate_field("der_base64"));
                            }
                            der = Some(map.next_value_seed(Seed::<String>(self.0, PhantomData))?);
                        }
                        Field::Sha256Hex => {
                            if digest.is_some() {
                                return Err(A::Error::duplicate_field("sha256_hex"));
                            }
                            digest =
                                Some(map.next_value_seed(Seed::<String>(self.0, PhantomData))?);
                        }
                    }
                }
                match mode.ok_or_else(|| A::Error::missing_field("mode"))? {
                    Mode::None if der.is_none() && digest.is_none() => Ok(ClientIdentity::None),
                    Mode::None => Err(A::Error::custom(
                        "none identity contains certificate material",
                    )),
                    Mode::Secure => Ok(ClientIdentity::Secure {
                        der_base64: der.ok_or_else(|| A::Error::missing_field("der_base64"))?,
                        sha256_hex: digest.ok_or_else(|| A::Error::missing_field("sha256_hex"))?,
                    }),
                }
            }
        }
        let raw = raw_value(deserializer, b'{')?;
        let mut parser = serde_json::Deserializer::from_str(raw.get());
        parser
            .deserialize_map(Identity(scope))
            .map_err(|_| D::Error::custom("invalid client identity object"))
    }
}

async fn decode<T: Decode>(result: CapabilityResult) -> NGResult<Owned<T>> {
    let publication = Arc::clone(result.publication());
    publication.verify().await?;
    let budget = publication.host_budget();
    // The longest fixed certificate schema path has five active slice/raw parsers:
    // input, certificate object, summary object, name array and escaped name text.
    // Numeric conversion uses borrowed lexical values and std integer parsing only.
    // Admit each parser's geometrical scratch growth plus its minimum capacity.
    let scratch_bytes = result
        .as_ref()
        .len()
        .checked_mul(2)
        .and_then(|n| n.checked_mul(5))
        .and_then(|n| n.checked_add(5 * 8))
        .ok_or_else(exhausted)?;
    let scratch = budget.reserve(scratch_bytes).ok_or_else(exhausted)?;
    let mut scope = Scope {
        credit: ByteLease::new(budget.clone()),
        exhausted: false,
    };
    let mut parser = serde_json::Deserializer::from_slice(result.as_ref());
    let value = T::decode(&mut scope, &mut parser).and_then(|value| {
        parser.end()?;
        Ok(value)
    });
    drop(parser);
    drop(scratch);
    let value = value.map_err(|_error| {
        if scope.exhausted {
            exhausted()
        } else {
            NGError::ConfigurationError("invalid certificate response".into())
        }
    })?;
    publication.check()?;
    Ok(Owned {
        value,
        _credit: scope.credit,
        publication,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::body::MessageBody;
    use ng_gateway_domain::ports::capability::CapabilityPublication;
    use ng_gateway_error::capability::CapabilityError;
    use ng_gateway_native::budget::HostBudgetProvider;
    use ng_gateway_runtime::admission::ByteBudget;
    use ng_gateway_sdk::{
        admission::{ByteBudget as SdkBudget, ByteLease as SdkLease},
        cancellation::Authority,
        capability::{Context, ResponseReservation},
    };
    use serde::Serialize;
    use std::{
        future::poll_fn,
        pin::Pin,
        time::{Duration, Instant},
    };
    use tokio::sync::{OwnedSemaphorePermit, Semaphore};

    struct Reservation {
        budget: SdkBudget,
        _count: OwnedSemaphorePermit,
    }
    impl ResponseReservation for Reservation {
        fn response_limit(&self) -> usize {
            512 * 1024
        }
        fn allocation_budget(&self) -> &SdkBudget {
            &self.budget
        }
        fn reserve_response(&self, size: usize) -> Result<SdkLease, CapabilityError> {
            self.budget
                .reserve(size)
                .ok_or(CapabilityError::ResourceExhausted {
                    resource: "certificate fixture response",
                })
        }
    }
    struct Publication(Context, ByteBudget);
    #[async_trait::async_trait]
    impl ObservationPublication for Publication {
        /// This parsing-only fixture has no host executor and refuses native submission.
        fn spawn_blocking(
            self: Arc<Self>,
            _work: ng_gateway_runtime::admission::blocking::BlockingWork,
        ) -> ng_gateway_domain::error::NGResult<
            ng_gateway_runtime::admission::future::AdmittedFuture<
                'static,
                ng_gateway_domain::error::NGResult<()>,
            >,
        > {
            Err(ng_gateway_domain::error::NGError::ServiceUnavailable)
        }

        fn context(&self) -> &Context {
            &self.0
        }
        fn host_budget(&self) -> &ByteBudget {
            &self.1
        }
        fn check(&self) -> NGResult<()> {
            self.0.check().map_err(Into::into)
        }
        async fn verify(&self) -> NGResult<()> {
            self.check()
        }
        fn revoked(
            self: Arc<Self>,
        ) -> ng_gateway_domain::error::NGResult<
            ng_gateway_runtime::admission::future::AdmittedFuture<'static, ()>,
        > {
            let budget = self.host_budget().clone();
            ng_gateway_runtime::admission::future::AdmittedFuture::new(
                &budget,
                move || async move {
                    self.context().cancellation().cancelled().await;
                },
            )
            .ok_or_else(|| {
                ng_gateway_domain::error::NGError::ResourceExhausted(
                    "publication revocation future".into(),
                )
            })
        }
    }
    impl CapabilityPublication for Publication {
        fn configuration_revision(&self) -> u64 {
            1
        }
    }
    struct Fixture {
        result: CapabilityResult,
        budget: ByteBudget,
        count: Arc<Semaphore>,
        /// Context admission delta; this payload amount excludes the live domain root.
        context_bytes: usize,
    }
    impl Fixture {
        /// Encode an actual admitted native reply and preserve its original domain for assertions.
        fn new<T: Serialize + ?Sized>(value: &T) -> NGResult<Self> {
            Self::with_domain(
                value,
                {
                    let root = ByteBudget::control_bytes().expect("test root layout");
                    ByteBudget::try_new(
                        root.checked_add(2 * 1024 * 1024).expect("test quota total"),
                    )
                    .expect("test budget admission")
                },
                Arc::new(Semaphore::new(1)),
            )
        }
        /// Reuse the exact original aggregate and count admission after refusal.
        fn with_domain<T: Serialize + ?Sized>(
            value: &T,
            budget: ByteBudget,
            count: Arc<Semaphore>,
        ) -> NGResult<Self> {
            let permit = Arc::clone(&count)
                .try_acquire_owned()
                .map_err(|_| exhausted())?;
            let before_context = budget.used_bytes();
            let sdk_budget = HostBudgetProvider::retained_sdk(&budget)?;
            let context = Context::new(
                Instant::now() + Duration::from_secs(30),
                Authority::new(sdk_budget.clone()).map_err(|_| {
                    NGError::ResourceExhausted("capability cancellation storage".into())
                })?,
                Arc::new(Reservation {
                    budget: sdk_budget,
                    _count: permit,
                }),
            )?;
            let context_bytes = budget
                .used_bytes()
                .checked_sub(before_context)
                .ok_or_else(exhausted)?;
            let reply = context.respond(value)?;
            let result =
                CapabilityResult::new(reply, Arc::new(Publication(context, budget.clone())))?;
            Ok(Self {
                result,
                budget,
                count,
                context_bytes,
            })
        }
    }
    fn client() -> ClientIdentity {
        ClientIdentity::Secure {
            der_base64: base64::engine::general_purpose::STANDARD.encode([1, 2, 3]),
            sha256_hex: hex::encode(Sha256::digest([1, 2, 3])),
        }
    }

    /// Typed JSON, DER and yielded aliases retain actual credit until their final owner retires.
    #[tokio::test]
    async fn client_typed_fields_and_der_body_keep_original_credit_until_last_alias(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Fixture {
            result,
            budget,
            count,
            context_bytes,
        } = Fixture::new(&client())?;
        let owned = Owned::<ClientIdentity>::decode(result).await?;
        assert!(ng_gateway_runtime::admission::ByteBudget::is_same_domain(
            owned.publication().host_budget(),
            &budget
        ));
        assert!(budget.used_bytes() >= 68 + ByteBudget::control_bytes().expect("root layout"));
        let der = owned.der()?.ok_or("secure identity DER missing")?;
        assert_eq!(der.as_ref(), [1, 2, 3]);
        drop(owned);
        let retained = context_bytes + ByteBudget::control_bytes().expect("root layout") + 3;
        assert_eq!(budget.used_bytes(), retained);
        let mut body = ObservationBody::from(der);
        let bytes = poll_fn(|cx| Pin::new(&mut body).poll_next(cx))
            .await
            .ok_or("DER chunk missing")??;
        drop(body);
        assert_eq!(budget.used_bytes(), retained);
        assert_eq!(count.available_permits(), 0);
        drop(bytes);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        assert_eq!(count.available_permits(), 1);
        Ok(())
    }

    /// The original domain rejects parser work before allocation and supports a fresh healthy call.
    #[tokio::test]
    async fn original_domain_refusal_drops_every_partial_owner_and_recovers(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let Fixture {
            result,
            budget,
            count,
            ..
        } = Fixture::new(&client())?;
        let held = budget
            .reserve(budget.limit() - budget.used_bytes())
            .ok_or("exhaust fixture domain")?;
        assert!(matches!(
            Owned::<ClientIdentity>::decode(result).await,
            Err(NGError::ResourceExhausted(_))
        ));
        drop(held);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        assert_eq!(count.available_permits(), 1);
        let Fixture {
            result,
            budget,
            count,
            ..
        } = Fixture::with_domain(&client(), budget.clone(), Arc::clone(&count))?;
        let healthy = Owned::<ClientIdentity>::decode(result).await?;
        drop(healthy);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        assert_eq!(count.available_permits(), 1);
        Ok(())
    }

    /// Borrowed parser scratch handles escaped UTF-8 and vector replacement without losing credit.
    #[tokio::test]
    async fn server_escaped_metadata_and_growing_name_arrays_use_the_original_scope(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let value = PublicCertificate {
            der_base64: base64::engine::general_purpose::STANDARD.encode([1, 2, 3]),
            sha256_hex: hex::encode(Sha256::digest([1, 2, 3])),
            summary: OpcuaServerCertSummary {
                thumbprint_hex: "display".into(),
                common_name: "quoted \"line\"\n中文".into(),
                san_uri: "urn:ng:typed".into(),
                san_hostnames: (0..100).map(|n| format!("host-{n}")).collect(),
                san_ips: vec!["127.0.0.1".into()],
                not_before: Utc::now(),
                not_after: Utc::now(),
                days_to_expiry: 0,
                health: "healthy".into(),
            },
        };
        let Fixture {
            result,
            budget,
            count,
            ..
        } = Fixture::new(&value)?;
        let owned = Owned::<PublicCertificate>::decode(result).await?;
        assert_eq!(
            owned.as_ref().summary.common_name,
            value.summary.common_name
        );
        assert_eq!(
            owned.as_ref().summary.san_hostnames,
            value.summary.san_hostnames
        );
        let der = owned.der()?;
        drop(der);
        assert!(budget.used_bytes() > ByteBudget::control_bytes().expect("root layout"));
        drop(owned);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        assert_eq!(count.available_permits(), 1);
        Ok(())
    }

    /// Duplicate or unknown fields and wrong identity digests never return a successful prefix.
    #[tokio::test]
    async fn malformed_identity_and_digest_refusals_leave_no_retained_owner(
    ) -> Result<(), Box<dyn std::error::Error>> {
        for text in [
            r#"{"mode":"none","mode":"none"}"#,
            r#"{"mode":"none","extra":1}"#,
            r#"{"mode":"none","der_base64":"AQID"}"#,
        ] {
            let raw: &serde_json::value::RawValue = serde_json::from_str(text)?;
            let Fixture {
                result,
                budget,
                count,
                ..
            } = Fixture::new(raw)?;
            assert!(Owned::<ClientIdentity>::decode(result).await.is_err());
            assert_eq!(
                budget.used_bytes(),
                ByteBudget::control_bytes().expect("root layout")
            );
            assert_eq!(count.available_permits(), 1);
        }
        let wrong = ClientIdentity::Secure {
            der_base64: "AQID".into(),
            sha256_hex: "0".repeat(64),
        };
        let Fixture {
            result,
            budget,
            count,
            ..
        } = Fixture::new(&wrong)?;
        let owned = Owned::<ClientIdentity>::decode(result).await?;
        assert!(owned.der().is_err());
        drop(owned);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        assert_eq!(count.available_permits(), 1);
        Ok(())
    }
    /// The last successful allocation boundary recovers in the exact same original domain.
    #[tokio::test]
    async fn partial_typed_allocation_refusal_recovers_in_the_same_original_domain(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let original = Fixture::new(&client())?;
        let budget = original.budget.clone();
        let count = Arc::clone(&original.count);
        drop(original);
        let (mut low, mut high) = (0usize, budget.limit() / 2);
        while low < high {
            let available = low + (high - low) / 2;
            let fixture = Fixture::with_domain(&client(), budget.clone(), Arc::clone(&count))?;
            let reserve = budget
                .limit()
                .checked_sub(budget.used_bytes())
                .and_then(|n| n.checked_sub(available))
                .ok_or("fixture available-space arithmetic")?;
            let held = budget
                .reserve(reserve)
                .ok_or("fixture original-domain pressure")?;
            let result = Owned::<ClientIdentity>::decode(fixture.result).await;
            let success = result.is_ok();
            if let Err(error) = &result {
                assert!(matches!(error, NGError::ResourceExhausted(_)));
            }
            drop(result);
            drop(held);
            assert_eq!(
                budget.used_bytes(),
                ByteBudget::control_bytes().expect("root layout")
            );
            assert_eq!(count.available_permits(), 1);
            if success {
                high = available;
            } else {
                low = available + 1;
            }
        }
        assert!(low > 0);
        let fixture = Fixture::with_domain(&client(), budget.clone(), Arc::clone(&count))?;
        let held = budget
            .reserve(budget.limit() - budget.used_bytes() - (low - 1))
            .ok_or("last failure boundary")?;
        assert!(matches!(
            Owned::<ClientIdentity>::decode(fixture.result).await,
            Err(NGError::ResourceExhausted(_))
        ));
        drop(held);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        let fixture = Fixture::with_domain(&client(), budget.clone(), Arc::clone(&count))?;
        let recovered = Owned::<ClientIdentity>::decode(fixture.result).await?;
        drop(recovered);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        assert_eq!(count.available_permits(), 1);
        Ok(())
    }

    /// Unexpected long keys/modes/types are refused with fixed diagnostics, without echoing input.
    #[tokio::test]
    async fn unexpected_long_certificate_fields_have_bounded_diagnostics_and_no_retained_credit(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let long = "private-unexpected-material-".repeat(2048);
        let mut unknown = serde_json::Map::new();
        unknown.insert(long.clone(), serde_json::json!(0));
        unknown.insert("mode".into(), serde_json::json!("none"));
        for value in [
            serde_json::Value::Object(unknown),
            serde_json::json!({"mode": long}),
            serde_json::json!({"mode": {"unexpected": "value"}}),
        ] {
            let fixture = Fixture::new(&value)?;
            let result = Owned::<ClientIdentity>::decode(fixture.result).await;
            match result {
                Err(NGError::ConfigurationError(reason)) => {
                    assert!(reason.len() < 128);
                    assert!(!reason.contains("private-unexpected-material"));
                }
                _ => return Err("malformed certificate identity was not refused".into()),
            }
            assert_eq!(
                fixture.budget.used_bytes(),
                ByteBudget::control_bytes().expect("root layout")
            );
            assert_eq!(fixture.count.available_permits(), 1);
        }
        Ok(())
    }

    /// An integer field cannot enter serde floating-point fallback or retain its diagnostic input.
    #[tokio::test]
    async fn certificate_integer_and_time_reject_wrong_lexical_types_without_retaining_work(
    ) -> Result<(), Box<dyn std::error::Error>> {
        for (field, value) in [
            ("days_to_expiry", serde_json::json!(1e300)),
            ("not_before", serde_json::json!(1e300)),
            ("not_before", serde_json::json!("not-a-time".repeat(4096))),
        ] {
            let native = PublicCertificate {
                der_base64: "AQID".into(),
                sha256_hex: hex::encode(Sha256::digest([1, 2, 3])),
                summary: OpcuaServerCertSummary {
                    thumbprint_hex: "display".into(),
                    common_name: "name".into(),
                    san_uri: "urn:ng:test".into(),
                    san_hostnames: Vec::new(),
                    san_ips: Vec::new(),
                    not_before: Utc::now(),
                    not_after: Utc::now(),
                    days_to_expiry: 0,
                    health: "healthy".into(),
                },
            };
            let mut encoded = serde_json::to_value(native)?;
            encoded["summary"][field] = value;
            let fixture = Fixture::new(&encoded)?;
            assert!(matches!(
                Owned::<PublicCertificate>::decode(fixture.result).await,
                Err(NGError::ConfigurationError(_))
            ));
            assert_eq!(
                fixture.budget.used_bytes(),
                ByteBudget::control_bytes().expect("root layout")
            );
            assert_eq!(fixture.count.available_permits(), 1);
        }
        Ok(())
    }
}
