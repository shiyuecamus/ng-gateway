//! Immutable, admitted binary content retained across outgoing async boundaries.

use std::{
    alloc::Layout,
    fmt,
    io::{Cursor, Write},
};

use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use opcua_types::{
    BinaryEncodable, Context, ContextOwned, EncodingResult, Error, NodeId, ObjectId, StatusCode,
};
use zeroize::Zeroizing;

use crate::{comms::message_chunk::MessageChunkType, messages::OutboundMessage};

/// A compact payload replaces the caller's arbitrary typed allocation graph before queueing.
/// Security headers, request identifiers and sequence numbers are assigned by the actual writer.
pub struct MessageBody {
    data: Zeroizing<Vec<u8>>,
    object_id: ObjectId,
    message_type: MessageChunkType,
    request_handle: u32,
    // Payload backing retires before its original aggregate credit.
    lease: ByteLease,
}

impl fmt::Debug for MessageBody {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MessageBody")
            .field("object_id", &self.object_id)
            .field("bytes", &self.data.len())
            .finish_non_exhaustive()
    }
}

impl AsRef<[u8]> for MessageBody {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

impl MessageBody {
    /// Borrow the aggregate domain retained by this actual encoded allocation.
    pub fn allocation_budget(&self) -> &ByteBudget {
        self.lease.budget()
    }

    /// Validate and admit exact binary backing before allocating or retaining an outbound payload.
    pub fn new(message: &impl OutboundMessage, context: &ContextOwned) -> EncodingResult<Self> {
        message.validate_for(context)?;
        let object_id = message.type_id().as_object_id().map_err(|_| {
            Error::new(
                StatusCode::BadEncodingError,
                "unsupported outbound service encoding identifier",
            )
        })?;
        let ctx = context.context();
        let size = message.byte_len(&ctx);
        let layout = Layout::array::<u8>(size).map_err(|_| {
            Error::new(
                StatusCode::BadEncodingLimitsExceeded,
                "outbound payload layout overflow",
            )
        })?;
        let lease = context
            .allocation_budget()
            .reserve(layout.size())
            .ok_or_else(|| {
                Error::new(
                    StatusCode::BadEncodingLimitsExceeded,
                    "aggregate outgoing payload bytes exhausted",
                )
            })?;
        let mut data = Zeroizing::new(Vec::new());
        data.try_reserve_exact(size).map_err(|_| {
            Error::new(
                StatusCode::BadOutOfMemory,
                "outbound payload allocation failed",
            )
        })?;
        if data.capacity() != size {
            return Err(Error::new(
                StatusCode::BadInternalError,
                "outbound payload allocation differs from its admitted layout",
            ));
        }
        data.resize(size, 0);
        let mut output = Cursor::new(data.as_mut_slice());
        message.encode(&mut output, &ctx)?;
        if output.position() != size as u64 {
            return Err(Error::new(
                StatusCode::BadEncodingError,
                "outbound payload differs from its checked encoding plan",
            ));
        }
        Ok(Self {
            data,
            object_id,
            message_type: message.message_type(),
            request_handle: message.request_handle(),
            lease,
        })
    }
}

impl BinaryEncodable for MessageBody {
    fn byte_len(&self, _context: &Context<'_>) -> usize {
        self.data.len()
    }

    fn encode<W: Write + ?Sized>(
        &self,
        output: &mut W,
        _context: &Context<'_>,
    ) -> EncodingResult<()> {
        output.write_all(&self.data).map_err(Error::encoding)
    }
}

impl OutboundMessage for MessageBody {
    fn message_type(&self) -> MessageChunkType {
        self.message_type
    }

    fn request_handle(&self) -> u32 {
        self.request_handle
    }

    fn type_id(&self) -> NodeId {
        self.object_id.into()
    }

    fn validate_for(&self, context: &ContextOwned) -> EncodingResult<()> {
        if !self.lease.is_admitted_by(context.allocation_budget()) {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "outbound payload belongs to another aggregate domain",
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RequestMessage;
    use ng_gateway_runtime::admission::ByteBudget;
    use opcua_types::{ByteString, Variant, WriteRequest, WriteValue};

    #[test]
    fn native_request_payload_body_keeps_exact_wire_bytes_and_discards_spare_dto_capacity(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let context = ContextOwned::new_default(
            opcua_types::namespaces::NamespaceMap::new(budget.clone()),
            Default::default(),
        );
        let mut bytes = Vec::with_capacity(1024 * 1024);
        bytes.resize(17, 0xa5);
        let request: RequestMessage = WriteRequest {
            request_header: Default::default(),
            nodes_to_write: Some(vec![WriteValue::value_attr(
                NodeId::new(2, 1u32),
                Variant::ByteString(ByteString::from(bytes)),
            )]),
        }
        .into();
        let mut expected = Vec::new();
        request.encode(&mut expected, &context.context())?;
        let body = MessageBody::new(&request, &context)?;
        assert_eq!(body.as_ref(), expected);
        assert_eq!(
            budget.used_bytes(),
            expected.len() + ByteBudget::control_bytes().expect("root layout")
        );
        assert!(budget.used_bytes() < 1024 + ByteBudget::control_bytes().expect("root layout"));
        let object_id = body.type_id();
        let handle = body.request_handle();
        drop(request);
        assert_eq!(body.type_id(), object_id);
        assert_eq!(body.request_handle(), handle);
        assert_eq!(body.as_ref(), expected);
        assert_eq!(
            budget.used_bytes(),
            expected.len() + ByteBudget::control_bytes().expect("root layout")
        );
        let full = budget
            .reserve(budget.limit() - budget.used_bytes())
            .ok_or("fill budget")?;
        let request: RequestMessage = opcua_types::ReadRequest::default().into();
        assert_eq!(
            MessageBody::new(&request, &context)
                .expect_err("full domain refuses payload")
                .status(),
            StatusCode::BadEncodingLimitsExceeded
        );
        drop(full);
        let recovered = MessageBody::new(&request, &context)?;
        assert!(
            budget.used_bytes()
                > expected.len() + ByteBudget::control_bytes().expect("root layout")
        );
        drop(recovered);
        drop(body);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }

    #[test]
    fn native_request_payload_body_short_destination_reports_encoding_failure(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let context = ContextOwned::new_default(
            opcua_types::namespaces::NamespaceMap::try_default()
                .expect("test namespace root admission"),
            opcua_types::DecodingOptions::default(),
        );
        let request: RequestMessage = opcua_types::ReadRequest::default().into();
        let body = MessageBody::new(&request, &context)?;
        let mut bytes = [];
        let mut output = Cursor::new(bytes.as_mut_slice());
        let error = body
            .encode(&mut output, &context.context())
            .expect_err("short encoding destination must fail");
        assert_eq!(error.status(), StatusCode::BadEncodingError,
            "outgoing payload encoding failure was incorrectly classified as an incoming decode failure");
        Ok(())
    }

    /// The encoder must not grow beyond a checked plan or accept an underfilled plan.
    struct InvalidLength<'a> {
        declared: usize,
        bytes: &'a [u8],
    }
    impl BinaryEncodable for InvalidLength<'_> {
        fn byte_len(&self, _context: &Context<'_>) -> usize {
            self.declared
        }
        fn encode<W: Write + ?Sized>(
            &self,
            output: &mut W,
            _context: &Context<'_>,
        ) -> EncodingResult<()> {
            output.write_all(self.bytes).map_err(Error::encoding)
        }
    }
    impl OutboundMessage for InvalidLength<'_> {
        fn type_id(&self) -> NodeId {
            ObjectId::ReadRequestEncodingDefaultBinary.into()
        }
        fn request_handle(&self) -> u32 {
            0
        }
        fn message_type(&self) -> MessageChunkType {
            MessageChunkType::Message
        }
        fn validate_for(&self, _context: &ContextOwned) -> EncodingResult<()> {
            Ok(())
        }
    }

    #[test]
    fn native_request_payload_body_invalid_length_never_grows_or_leaks_credit(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let context = ContextOwned::new_default(
            opcua_types::namespaces::NamespaceMap::new(budget.clone()),
            Default::default(),
        );
        for (declared, bytes) in [
            (1, &[1u8, 2][..]),
            (3, &[1u8, 2][..]),
            (usize::MAX, &[][..]),
        ] {
            assert!(MessageBody::new(&InvalidLength { declared, bytes }, &context).is_err());
            assert_eq!(
                budget.used_bytes(),
                ByteBudget::control_bytes().expect("root layout")
            );
        }
        Ok(())
    }

    #[test]
    fn native_request_payload_body_refuses_foreign_domain_before_reencoding(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let budget = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let context = ContextOwned::new_default(
            opcua_types::namespaces::NamespaceMap::new(budget.clone()),
            Default::default(),
        );
        let request: RequestMessage = opcua_types::ReadRequest::default().into();
        let body = MessageBody::new(&request, &context)?;
        let retained = budget.used_bytes();
        let foreign = {
            let root = ByteBudget::control_bytes().expect("test root layout");
            ByteBudget::try_new(root.checked_add(65536).expect("test quota total"))
                .expect("test budget admission")
        };
        let other = ContextOwned::new_default(
            opcua_types::namespaces::NamespaceMap::new(foreign.clone()),
            Default::default(),
        );
        assert_eq!(
            MessageBody::new(&body, &other)
                .expect_err("foreign domain must refuse")
                .status(),
            StatusCode::BadInvalidArgument
        );
        assert_eq!(budget.used_bytes(), retained);
        assert_eq!(
            foreign.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        drop(body);
        assert_eq!(
            budget.used_bytes(),
            ByteBudget::control_bytes().expect("root layout")
        );
        Ok(())
    }
}
