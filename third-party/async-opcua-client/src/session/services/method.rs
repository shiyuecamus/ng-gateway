use crate::{services::method::PreparedCall, session::session_error, Session};
use opcua_types::{
    admission::{cloning::AdmittedClone, DecodeScope, Decoded},
    array::values::Values,
    CallMethodRequest, CallMethodResult, Error, MethodId, NodeId, ObjectId, StatusCode, Variant,
};
use std::time::Instant;

impl Session {
    /// Calls a list of methods on the server by sending a [`CallRequest`] to the server.
    ///
    /// See OPC UA Part 4 - Services 5.12.2 for complete description of the service and error responses.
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
        let identity = self
            .server_session()
            .ok_or(StatusCode::BadSessionIdInvalid)?;
        let deadline = Instant::now()
            .checked_add(self.request_timeout)
            .ok_or(StatusCode::BadTimeout)?;
        PreparedCall::prepare(self, &identity, methods, deadline)
            .await?
            .send()
            .await?
            .try_map(|response| response.results.ok_or(StatusCode::BadUnexpectedError))
            .map_err(Error::from)
    }

    /// Calls a single method on an object on the server by sending a [`CallRequest`] to the server.
    ///
    /// See OPC UA Part 4 - Services 5.12.2 for complete description of the service and error responses.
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
