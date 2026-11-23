use opcua_types::session::SessionAuthenticationToken;
use opcua_types::Error;
use opcua_types::{
    admission::{cloning::AdmittedClone, DecodeScope, Decoded},
    array::values::Values,
};
use std::time::Duration;

use crate::{
    session::{
        process_unexpected_response,
        request_builder::{builder_base, builder_debug, builder_error, RequestHeaderBuilder},
        session_error,
    },
    AsyncSecureChannel, Session, UARequest,
};
use opcua_core::ResponseMessage;
use opcua_types::{
    CallMethodRequest, CallMethodResult, CallRequest, CallResponse, IntegerId, MethodId, NodeId,
    ObjectId, StatusCode, Variant,
};

#[derive(Debug, Clone)]
/// Calls a list of methods on the server by sending a [`CallRequest`] to the server.
///
/// See OPC UA Part 4 - Services 5.11.2 for complete description of the service and error responses.
pub struct Call {
    methods: Vec<CallMethodRequest>,

    header: RequestHeaderBuilder,
}

builder_base!(Call);

impl Call {
    /// Create a new call to the `Call` service.
    pub fn new(session: &Session) -> Self {
        Self {
            methods: Vec::new(),
            header: RequestHeaderBuilder::new_from_session(session),
        }
    }

    /// Construct a new call to the `Call` service, setting header parameters manually.
    pub fn new_manual(
        session_id: u32,
        timeout: Duration,
        auth_token: SessionAuthenticationToken,
        request_handle: IntegerId,
    ) -> Self {
        Self {
            methods: Vec::new(),
            header: RequestHeaderBuilder::new(session_id, timeout, auth_token, request_handle),
        }
    }

    /// Set the list of methods to call.
    pub fn methods_to_call(mut self, methods: Vec<CallMethodRequest>) -> Self {
        self.methods = methods;
        self
    }

    /// Add a method to call.
    pub fn method(mut self, method: impl Into<CallMethodRequest>) -> Self {
        self.methods.push(method.into());
        self
    }
}

impl UARequest for Call {
    type Out = CallResponse;

    async fn send<'a>(self, channel: &'a AsyncSecureChannel) -> Result<Decoded<Self::Out>, Error>
    where
        Self: 'a,
    {
        let request_handle = self.header.header.request_handle;
        async move {
        if self.methods.is_empty() {
            builder_error!(self, "call(), was not supplied with any methods to call");
            return Err(StatusCode::BadNothingToDo.into());
        }

        builder_debug!(self, "call()");
        let cnt = self.methods.len();
        let request = CallRequest {
            request_header: self.header.header,
            methods_to_call: Some(self.methods),
        };
        let response = channel.send(request, self.header.timeout).await?;
        response.try_map(|response| {
        if let ResponseMessage::Call(response) = response {
            if let Some(results) = &response.results {
                if results.len() != cnt {
                    builder_error!(
                        self,
                        "call(), expecting {cnt} results from the call to the server, got {} results",
                        results.len()
                    );
                    Err(StatusCode::BadUnexpectedError)
                } else {
                    Ok(*response)
                }
            } else {
                builder_error!(
                    self,
                    "call(), expecting a result from the call to the server, got nothing"
                );
                Err(StatusCode::BadUnexpectedError)
            }
        } else {
            Err(process_unexpected_response(&response))
        }
        }).map_err(Error::from)

        }.await.map_err(|error: opcua_types::Error| error.with_request_handle(request_handle))
    }
}

impl Session {
    /// Calls a list of methods on the server by sending a [`CallRequest`] to the server.
    ///
    /// See OPC UA Part 4 - Services 5.11.2 for complete description of the service and error responses.
    ///
    /// # Arguments
    ///
    /// * `methods` - The method to call.
    ///
    /// # Returns
    ///
    /// * `Ok(Vec<CallMethodResult>)` - A [`CallMethodResult`] for the Method call.
    /// * `Err(Error)` - Request failed, [Status code](StatusCode) is the reason for failure.
    ///
    pub async fn call(
        &self,
        methods: Vec<CallMethodRequest>,
    ) -> Result<Decoded<Vec<CallMethodResult>>, Error> {
        Ok(Call::new(self)
            .methods_to_call(methods)
            .send(&self.channel)
            .await?
            .map(|response| response.results.unwrap_or_default()))
    }

    /// Calls a single method on an object on the server by sending a [`CallRequest`] to the server.
    ///
    /// See OPC UA Part 4 - Services 5.11.2 for complete description of the service and error responses.
    ///
    /// # Arguments
    ///
    /// * `method` - The method to call. Note this function takes anything that can be turned into
    ///   a [`CallMethodRequest`] which includes a ([`NodeId`], [`NodeId`], `Option<Vec<Variant>>`) tuple
    ///   which refers to the object id, method id, and input arguments respectively.
    ///
    /// # Returns
    ///
    /// * `Ok(CallMethodResult)` - A [`CallMethodResult`] for the Method call.
    /// * `Err(Error)` - Request failed, [Status code](StatusCode) is the reason for failure.
    ///
    pub async fn call_one(
        &self,
        method: impl Into<CallMethodRequest>,
    ) -> Result<Decoded<CallMethodResult>, Error> {
        self.call(vec![method.into()])
            .await?
            .try_map(|results| {
                results
                    .into_iter()
                    .next()
                    .ok_or(StatusCode::BadUnexpectedError)
            })
            .map_err(Error::from)
    }

    /// Calls GetMonitoredItems via call_method(), putting a sane interface on the input / output.
    ///
    /// # Arguments
    ///
    /// * `subscription_id` - Server allocated identifier for the subscription to return monitored items for.
    ///
    /// # Returns
    ///
    /// * `Ok((Vec<u32>, Vec<u32>))` - Result for call, consisting a list of (monitored_item_id, client_handle)
    /// * `Err(Error)` - Request failed, [Status code](StatusCode) is the reason for failure.
    ///
    pub async fn call_get_monitored_items(
        &self,
        subscription_id: u32,
    ) -> Result<Decoded<(Vec<u32>, Vec<u32>)>, Error> {
        let args = Some(vec![Variant::from(subscription_id)]);
        let object_id: NodeId = ObjectId::Server.into();
        let method_id: NodeId = MethodId::ServerGetMonitoredItems.into();
        let request: CallMethodRequest = (object_id, method_id, args).into();
        let response = self.call_one(request).await?;
        if response.status_code.is_bad() {
            return Err(response.status_code.into());
        }
        let Some(arguments) = response.output_arguments.as_deref() else {
            session_error!(
                self,
                "Expected GetMonitoredItems output arguments but got null"
            );
            return Err(StatusCode::BadUnexpectedError.into());
        };
        let [Variant::Array(server), Variant::Array(client)] = arguments else {
            session_error!(self, "Expected two native GetMonitoredItems output arrays");
            return Err(StatusCode::BadUnexpectedError.into());
        };
        if server.dimensions().is_some() || client.dimensions().is_some() {
            return Err(StatusCode::BadUnexpectedError.into());
        }
        let (Values::UInt32(server), Values::UInt32(client)) = (server.values(), client.values())
        else {
            return Err(StatusCode::BadUnexpectedError.into());
        };
        if server.len() != client.len() {
            return Err(StatusCode::BadUnexpectedError.into());
        }
        // The actual reply remains live through both new allocations and their admission peak.
        let scope = DecodeScope::new(response.allocation_budget());
        let server = server.try_clone(&scope).map_err(|error| error.status())?;
        let client = client.try_clone(&scope).map_err(|error| error.status())?;
        Ok(scope.finish((server, client)))
    }
}
