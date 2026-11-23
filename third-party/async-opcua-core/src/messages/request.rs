use crate::comms::message_chunk::MessageChunkType;

use super::{Message, OutboundMessage};
use opcua_types::*;
use std::io::{Read, Write};

macro_rules! request_enum {
    ($($name:ident: $value:ident; $enc:ident),*,) => {
        #[derive(Debug, PartialEq, Clone)]
        /// Enum of all possible _request_ service messages.
        pub enum RequestMessage {
            $(
                #[doc = stringify!($name)]
                $name(Box<$value>),
            )*
        }
        $(
            impl From<$value> for RequestMessage {
                fn from(value: $value) -> Self {
                    Self::$name(Box::new(value))
                }
            }
        )*
        impl BinaryEncodable for RequestMessage {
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

        impl RequestMessage {
            /// Get the request header.
            pub fn request_header(&self) -> &RequestHeader {
                match self {
                    $( Self::$name(value) => &value.request_header, )*
                }
            }

            /// Get the name of the request variant, for debugging and logging.
            pub fn type_name(&self) -> &'static str {
                match self {
                    $( Self::$name(_) => stringify!($name), )*
                }
            }
        }

        impl OutboundMessage for RequestMessage {
            fn request_handle(&self) -> u32 {
                self.request_header().request_handle
            }
            fn type_id(&self) -> NodeId {
                match self {
                    $( Self::$name(v) => v.type_id().into(), )*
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
                if !self.request_header().authentication_token.is_admitted_by(context.allocation_budget()) {
                    return Err(Error::new(StatusCode::BadInvalidArgument, "outgoing request credential belongs to another aggregate domain"));
                }
                Ok(())
            }
        }

        impl Message for RequestMessage {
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

request_enum! {
    OpenSecureChannel: OpenSecureChannelRequest; OpenSecureChannelRequestEncodingDefaultBinary,
    CloseSecureChannel: CloseSecureChannelRequest; CloseSecureChannelRequestEncodingDefaultBinary,
    GetEndpoints: GetEndpointsRequest; GetEndpointsRequestEncodingDefaultBinary,
    FindServers: FindServersRequest; FindServersRequestEncodingDefaultBinary,
    FindServersOnNetwork: FindServersOnNetworkRequest; FindServersOnNetworkRequestEncodingDefaultBinary,
    RegisterServer: RegisterServerRequest; RegisterServerRequestEncodingDefaultBinary,
    RegisterServer2: RegisterServer2Request; RegisterServer2RequestEncodingDefaultBinary,
    CreateSession: CreateSessionRequest; CreateSessionRequestEncodingDefaultBinary,
    CloseSession: CloseSessionRequest; CloseSessionRequestEncodingDefaultBinary,
    Cancel: CancelRequest; CancelRequestEncodingDefaultBinary,
    ActivateSession: ActivateSessionRequest; ActivateSessionRequestEncodingDefaultBinary,
    AddNodes: AddNodesRequest; AddNodesRequestEncodingDefaultBinary,
    AddReferences: AddReferencesRequest; AddReferencesRequestEncodingDefaultBinary,
    DeleteNodes: DeleteNodesRequest; DeleteNodesRequestEncodingDefaultBinary,
    DeleteReferences: DeleteReferencesRequest; DeleteReferencesRequestEncodingDefaultBinary,
    CreateMonitoredItems: CreateMonitoredItemsRequest; CreateMonitoredItemsRequestEncodingDefaultBinary,
    ModifyMonitoredItems: ModifyMonitoredItemsRequest; ModifyMonitoredItemsRequestEncodingDefaultBinary,
    DeleteMonitoredItems: DeleteMonitoredItemsRequest; DeleteMonitoredItemsRequestEncodingDefaultBinary,
    SetMonitoringMode: SetMonitoringModeRequest; SetMonitoringModeRequestEncodingDefaultBinary,
    SetTriggering: SetTriggeringRequest; SetTriggeringRequestEncodingDefaultBinary,
    CreateSubscription: CreateSubscriptionRequest; CreateSubscriptionRequestEncodingDefaultBinary,
    ModifySubscription: ModifySubscriptionRequest; ModifySubscriptionRequestEncodingDefaultBinary,
    DeleteSubscriptions: DeleteSubscriptionsRequest; DeleteSubscriptionsRequestEncodingDefaultBinary,
    TransferSubscriptions: TransferSubscriptionsRequest; TransferSubscriptionsRequestEncodingDefaultBinary,
    SetPublishingMode: SetPublishingModeRequest; SetPublishingModeRequestEncodingDefaultBinary,
    QueryFirst: QueryFirstRequest; QueryFirstRequestEncodingDefaultBinary,
    QueryNext: QueryNextRequest; QueryNextRequestEncodingDefaultBinary,
    Browse: BrowseRequest; BrowseRequestEncodingDefaultBinary,
    BrowseNext: BrowseNextRequest; BrowseNextRequestEncodingDefaultBinary,
    Publish: PublishRequest; PublishRequestEncodingDefaultBinary,
    Republish: RepublishRequest; RepublishRequestEncodingDefaultBinary,
    TranslateBrowsePathsToNodeIds: TranslateBrowsePathsToNodeIdsRequest; TranslateBrowsePathsToNodeIdsRequestEncodingDefaultBinary,
    RegisterNodes: RegisterNodesRequest; RegisterNodesRequestEncodingDefaultBinary,
    UnregisterNodes: UnregisterNodesRequest; UnregisterNodesRequestEncodingDefaultBinary,
    Read: ReadRequest; ReadRequestEncodingDefaultBinary,
    HistoryRead: HistoryReadRequest; HistoryReadRequestEncodingDefaultBinary,
    Write: WriteRequest; WriteRequestEncodingDefaultBinary,
    HistoryUpdate: HistoryUpdateRequest; HistoryUpdateRequestEncodingDefaultBinary,
    Call: CallRequest; CallRequestEncodingDefaultBinary,
}
