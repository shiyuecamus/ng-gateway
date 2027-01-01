//! Fixed-size, direction-specific ingress completion for ABI v5.

use crate::ffi::abi::{
    NgIngressReceipt, NG_INGRESS_INVALID_PAYLOAD, NG_INGRESS_QUEUED, NG_INGRESS_RECEIPT_SIZE,
    NG_INGRESS_REGISTERED, NG_INGRESS_REJECTED, NG_INGRESS_UNAVAILABLE, NG_INGRESS_UNKNOWN,
    NG_STATUS_INVALID_BUFFER,
};
use ng_gateway_models::{
    broker::{IngressReceipt, RejectionId},
    identity::OperationId,
};
use uuid::Uuid;

impl From<IngressReceipt> for NgIngressReceipt {
    fn from(value: IngressReceipt) -> Self {
        let (kind, id) = match value {
            IngressReceipt::Queued => (NG_INGRESS_QUEUED, Uuid::nil()),
            IngressReceipt::Registered(id) => (NG_INGRESS_REGISTERED, Uuid::from(id)),
            IngressReceipt::Rejected(id) => (NG_INGRESS_REJECTED, Uuid::from(id)),
            IngressReceipt::InvalidPayload(id) => (NG_INGRESS_INVALID_PAYLOAD, Uuid::from(id)),
            IngressReceipt::Unknown => (NG_INGRESS_UNKNOWN, Uuid::nil()),
            IngressReceipt::Unavailable => (NG_INGRESS_UNAVAILABLE, Uuid::nil()),
        };
        Self {
            kind,
            identity: id.into_bytes(),
        }
    }
}

impl From<NgIngressReceipt> for [u8; NG_INGRESS_RECEIPT_SIZE] {
    fn from(value: NgIngressReceipt) -> Self {
        let mut bytes = [value.kind; NG_INGRESS_RECEIPT_SIZE];
        bytes[1..].copy_from_slice(&value.identity);
        bytes
    }
}

impl TryFrom<&[u8]> for NgIngressReceipt {
    type Error = u32;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        let [kind, identity @ ..] = <[u8; NG_INGRESS_RECEIPT_SIZE]>::try_from(bytes)
            .map_err(|_| NG_STATUS_INVALID_BUFFER)?;
        Ok(Self { kind, identity })
    }
}

impl TryFrom<NgIngressReceipt> for IngressReceipt {
    type Error = u32;

    fn try_from(wire: NgIngressReceipt) -> Result<Self, Self::Error> {
        let id = Uuid::from_bytes(wire.identity);
        match wire.kind {
            NG_INGRESS_QUEUED if id.is_nil() => Ok(Self::Queued),
            NG_INGRESS_REGISTERED => OperationId::try_from(id)
                .map(Self::Registered)
                .map_err(|_| NG_STATUS_INVALID_BUFFER),
            NG_INGRESS_REJECTED => RejectionId::try_from(id)
                .map(Self::Rejected)
                .map_err(|_| NG_STATUS_INVALID_BUFFER),
            NG_INGRESS_INVALID_PAYLOAD => RejectionId::try_from(id)
                .map(Self::InvalidPayload)
                .map_err(|_| NG_STATUS_INVALID_BUFFER),
            NG_INGRESS_UNKNOWN if id.is_nil() => Ok(Self::Unknown),
            NG_INGRESS_UNAVAILABLE if id.is_nil() => Ok(Self::Unavailable),
            _ => Err(NG_STATUS_INVALID_BUFFER),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Error as UuidError;

    #[test]
    fn ingress_receipts_require_the_exact_tag_and_identity_pair() -> Result<(), UuidError> {
        let id = Uuid::from_u128(42);
        for (kind, outcome) in [
            (1, IngressReceipt::Queued),
            (2, IngressReceipt::Registered(id.try_into()?)),
            (3, IngressReceipt::Rejected(id.try_into()?)),
            (4, IngressReceipt::InvalidPayload(id.try_into()?)),
            (5, IngressReceipt::Unknown),
            (6, IngressReceipt::Unavailable),
        ] {
            let mut expected = [0u8; 17];
            expected[0] = kind;
            if matches!(kind, 2..=4) {
                expected[16] = 42;
            }
            assert_eq!(<[u8; 17]>::from(NgIngressReceipt::from(outcome)), expected);
            let decode =
                |bytes: &[u8]| NgIngressReceipt::try_from(bytes).and_then(IngressReceipt::try_from);
            assert_eq!(decode(&expected), Ok(outcome));
            expected[16] ^= 42;
            assert_eq!(decode(&expected), Err(NG_STATUS_INVALID_BUFFER));
            expected[0] = 7;
            assert_eq!(decode(&expected), Err(NG_STATUS_INVALID_BUFFER));
            assert_eq!(decode(id.as_bytes()), Err(NG_STATUS_INVALID_BUFFER));
            assert_eq!(decode(&[0; 18]), Err(NG_STATUS_INVALID_BUFFER));
        }
        Ok(())
    }
}
