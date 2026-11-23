use crate::comms::message_chunk::MessageChunkType;

use super::{Message, OutboundMessage};
use opcua_types::*;
use std::io::{Read, Write};

/// A typed or decoded response supplies immutable wire content and scalar diagnostic facts.
/// Server producers encode this before handing work to an asynchronous queue.
pub trait ServiceResponse: OutboundMessage {
    /// Operation-independent service result carried by the actual response header.
    fn service_result(&self) -> StatusCode;
    /// Stable response kind for diagnostics without formatting its payload.
    fn response_name(&self) -> &'static str;
}

macro_rules! response_kind {
    (OpenSecureChannel) => {
        MessageChunkType::OpenSecureChannel
    };
    (CloseSecureChannel) => {
        MessageChunkType::CloseSecureChannel
    };
    ($other:ident) => {
        MessageChunkType::Message
    };
}

macro_rules! validate_response_domain {
    (CreateSession, $value:ident, $context:ident) => {
        if !$value
            .authentication_token
            .is_admitted_by($context.allocation_budget())
        {
            return Err(Error::new(
                StatusCode::BadInvalidArgument,
                "Outgoing session credential belongs to another aggregate domain",
            ));
        }
    };
    ($other:ident, $value:ident, $context:ident) => {};
}

macro_rules! response_enum {
    ($($name:ident: $value:ident; $enc:ident),*,) => {
        #[derive(Debug, PartialEq, Clone)]
        /// Enum of all possible _response_ service messages.
        pub enum ResponseMessage {
            $(
                #[doc = stringify!($name)]
                $name(Box<$value>),
            )*
        }
        $(
            impl From<$value> for ResponseMessage {
                fn from(value: $value) -> Self {
                    Self::$name(Box::new(value))
                }
            }
        )*
        $(
            impl OutboundMessage for $value {
                fn request_handle(&self) -> u32 { self.response_header.request_handle }
                fn type_id(&self) -> NodeId { ObjectId::$enc.into() }
                fn message_type(&self) -> MessageChunkType { response_kind!($name) }
                fn validate_for(&self, context: &ContextOwned) -> EncodingResult<()> {
                    // The context is intentionally available even for fixed-size response kinds.
                    let _ = context;
                    validate_response_domain!($name, self, context);
                    Ok(())
                }
            }
            impl ServiceResponse for $value {
                fn service_result(&self) -> StatusCode { self.response_header.service_result }
                fn response_name(&self) -> &'static str { stringify!($name) }
            }
        )*

        impl ServiceResponse for ResponseMessage {
            fn service_result(&self) -> StatusCode { self.response_header().service_result }
            fn response_name(&self) -> &'static str { self.type_name() }
        }

        impl BinaryEncodable for ResponseMessage {
            fn byte_len(&self, ctx: &opcua_types::Context<'_>) -> usize {
                match self {
                    $( Self::$name(value) => value.byte_len(ctx), )*
                }
            }

            fn encode<S: Write + ?Sized>(&self, stream: &mut S, ctx: &opcua_types::Context<'_>) -> EncodingResult<()> {
                match self {
                    $( Self::$name(value) => value.encode(stream, ctx), )*
                }
            }
        }

        impl ResponseMessage {
            /// Get the response header.
            pub fn response_header(&self) -> &ResponseHeader {
                match self {
                    $( Self::$name(value) => &value.response_header, )*
                }
            }

            /// Get the name of the request variant, for debugging and logging.
            pub fn type_name(&self) -> &'static str {
                match self {
                    $( Self::$name(_) => stringify!($name), )*
                }
            }
        }

        impl OutboundMessage for ResponseMessage {
            fn request_handle(&self) -> u32 {
                self.response_header().request_handle
            }
            fn type_id(&self) -> NodeId {
                match self {
                    $( Self::$name(_) => ObjectId::$enc.into(), )*
                }
            }
            fn message_type(&self) -> MessageChunkType {
                match self {
                    Self::OpenSecureChannel(_) => MessageChunkType::OpenSecureChannel,
                    Self::CloseSecureChannel(_) => MessageChunkType::CloseSecureChannel,
                    _ => MessageChunkType::Message,
                }
            }
            fn validate_for(&self, context: &ContextOwned) -> EncodingResult<()> {
                if let Self::CreateSession(value) = self {
                    if !value.authentication_token.is_admitted_by(context.allocation_budget()) {
                        return Err(Error::new(StatusCode::BadInvalidArgument, "outgoing session credential belongs to another aggregate domain"));
                    }
                }
                Ok(())
            }
        }

        impl Message for ResponseMessage {
            fn decode_by_object_id<S: Read>(
                stream: &mut S,
                object_id: ObjectId,
                ctx: &opcua_types::Context<'_>
            ) -> EncodingResult<Self> {
                match object_id {
                    $( ObjectId::$enc => {
                        ctx.options().admit_array::<$value>(1)?;
                        Ok($value::decode(stream, ctx)?.into())
                    }, )*
                    _ => {
                        Err(Error::decoding(format!("decoding unsupported for object id {:?}", object_id)))
                    }
                }
            }
        }
    };
}

response_enum! {
    OpenSecureChannel: OpenSecureChannelResponse; OpenSecureChannelResponseEncodingDefaultBinary,
    CloseSecureChannel: CloseSecureChannelResponse; CloseSecureChannelResponseEncodingDefaultBinary,
    GetEndpoints: GetEndpointsResponse; GetEndpointsResponseEncodingDefaultBinary,
    FindServers: FindServersResponse; FindServersResponseEncodingDefaultBinary,
    FindServersOnNetwork: FindServersOnNetworkResponse; FindServersOnNetworkResponseEncodingDefaultBinary,
    RegisterServer: RegisterServerResponse; RegisterServerResponseEncodingDefaultBinary,
    RegisterServer2: RegisterServer2Response; RegisterServer2ResponseEncodingDefaultBinary,
    CreateSession: CreateSessionResponse; CreateSessionResponseEncodingDefaultBinary,
    CloseSession: CloseSessionResponse; CloseSessionResponseEncodingDefaultBinary,
    Cancel: CancelResponse; CancelResponseEncodingDefaultBinary,
    ActivateSession: ActivateSessionResponse; ActivateSessionResponseEncodingDefaultBinary,
    AddNodes: AddNodesResponse; AddNodesResponseEncodingDefaultBinary,
    AddReferences: AddReferencesResponse; AddReferencesResponseEncodingDefaultBinary,
    DeleteNodes: DeleteNodesResponse; DeleteNodesResponseEncodingDefaultBinary,
    DeleteReferences: DeleteReferencesResponse; DeleteReferencesResponseEncodingDefaultBinary,
    CreateMonitoredItems: CreateMonitoredItemsResponse; CreateMonitoredItemsResponseEncodingDefaultBinary,
    ModifyMonitoredItems: ModifyMonitoredItemsResponse; ModifyMonitoredItemsResponseEncodingDefaultBinary,
    DeleteMonitoredItems: DeleteMonitoredItemsResponse; DeleteMonitoredItemsResponseEncodingDefaultBinary,
    SetMonitoringMode: SetMonitoringModeResponse; SetMonitoringModeResponseEncodingDefaultBinary,
    SetTriggering: SetTriggeringResponse; SetTriggeringResponseEncodingDefaultBinary,
    CreateSubscription: CreateSubscriptionResponse; CreateSubscriptionResponseEncodingDefaultBinary,
    ModifySubscription: ModifySubscriptionResponse; ModifySubscriptionResponseEncodingDefaultBinary,
    DeleteSubscriptions: DeleteSubscriptionsResponse; DeleteSubscriptionsResponseEncodingDefaultBinary,
    TransferSubscriptions: TransferSubscriptionsResponse; TransferSubscriptionsResponseEncodingDefaultBinary,
    SetPublishingMode: SetPublishingModeResponse; SetPublishingModeResponseEncodingDefaultBinary,
    QueryFirst: QueryFirstResponse; QueryFirstResponseEncodingDefaultBinary,
    QueryNext: QueryNextResponse; QueryNextResponseEncodingDefaultBinary,
    Browse: BrowseResponse; BrowseResponseEncodingDefaultBinary,
    BrowseNext: BrowseNextResponse; BrowseNextResponseEncodingDefaultBinary,
    Publish: PublishResponse; PublishResponseEncodingDefaultBinary,
    Republish: RepublishResponse; RepublishResponseEncodingDefaultBinary,
    TranslateBrowsePathsToNodeIds: TranslateBrowsePathsToNodeIdsResponse; TranslateBrowsePathsToNodeIdsResponseEncodingDefaultBinary,
    RegisterNodes: RegisterNodesResponse; RegisterNodesResponseEncodingDefaultBinary,
    UnregisterNodes: UnregisterNodesResponse; UnregisterNodesResponseEncodingDefaultBinary,
    Read: ReadResponse; ReadResponseEncodingDefaultBinary,
    HistoryRead: HistoryReadResponse; HistoryReadResponseEncodingDefaultBinary,
    Write: WriteResponse; WriteResponseEncodingDefaultBinary,
    HistoryUpdate: HistoryUpdateResponse; HistoryUpdateResponseEncodingDefaultBinary,
    Call: CallResponse; CallResponseEncodingDefaultBinary,
    ServiceFault: ServiceFault; ServiceFaultEncodingDefaultBinary,
}
