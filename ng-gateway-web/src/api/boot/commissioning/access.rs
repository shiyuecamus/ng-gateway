//! Application downlink access requires an independent operator grant for each target.

use super::{operator, projection::decimal};
use crate::{
    ingress::RequestJson,
    middleware::RequestContext,
    response::{error::WebError, WebResponse, WebResult},
    ManagementServices,
};
use actix_web::web::{Data, Query};
use ng_gateway_contracts::management::{
    commissioning::{AccessView, ConsumerView, ControlAddress, GrantChange},
    control::ControlKind,
};
use ng_gateway_domain::{
    domain::control::access::{Access, Address, SetAccess, Subject},
    web::input::RequestInput,
};

fn address(value: ControlAddress) -> Address {
    Address {
        channel_id: value.channel_id,
        device_id: value.device_id,
        target_id: value.target_id,
        subject: match value.operation {
            ControlKind::Action => Subject::Action,
            ControlKind::PointWrite => Subject::Point,
        },
    }
}

fn project(access: Access) -> WebResult<WebResponse<AccessView>> {
    let target = access.address;
    Ok(WebResponse::ok(AccessView {
        channel_id: target.channel_id,
        device_id: target.device_id,
        operation: match target.subject {
            Subject::Point => "point_write",
            Subject::Action => "action",
        }
        .into(),
        target_id: target.target_id,
        name: access.name,
        revision: decimal(access.revision)?,
        digest: hex::encode(access.digest),
        feedback: access
            .feedback
            .into_iter()
            .map(serde_json::to_value)
            .collect::<Result<_, _>>()
            .map_err(|_| WebError::ServiceUnavailable)?,
        feedback_stale: access.feedback_stale,
        applications: access
            .applications
            .into_iter()
            .map(|application| {
                Ok(ConsumerView {
                    id: application.id,
                    name: application.name,
                    revision: decimal(application.revision)?,
                    granted: application.granted,
                })
            })
            .collect::<WebResult<_>>()?,
    }))
}

pub(super) async fn read(
    state: Data<ManagementServices>,
    context: RequestContext,
    target: Query<ControlAddress>,
) -> WebResult<WebResponse<AccessView>> {
    project(
        state
            .commissioning
            .control_access(operator(context)?, address(target.into_inner()))
            .await?,
    )
}

pub(super) async fn write(
    state: Data<ManagementServices>,
    context: RequestContext,
    body: RequestJson<GrantChange>,
) -> RequestInput<WebResult<WebResponse<AccessView>>> {
    let input = body.into_inner();
    let actor = match operator(context) {
        Ok(actor) => actor,
        Err(error) => return input.map(|_| Err(error)),
    };
    let changed = input.map(|payload| {
        let address = address(ControlAddress {
            channel_id: payload.channel_id,
            device_id: payload.device_id,
            operation: payload.operation,
            target_id: payload.target_id,
        });
        let mut expected = [0u8; 32];
        hex::decode_to_slice(payload.expected_digest, &mut expected)
            .map_err(|_| WebError::BadRequest("invalid grant proof".into()))?;
        let feedback = payload
            .feedback
            .map(|rules| {
                rules
                    .into_iter()
                    .map(serde_json::from_value)
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()
            .map_err(|_| WebError::BadRequest("invalid feedback conditions".into()))?;
        Ok::<_, WebError>(SetAccess {
            address,
            expected,
            applications: payload.applications,
            feedback,
            reason: payload.reason,
        })
    });
    match changed.transpose() {
        Ok(change) => state
            .commissioning
            .update_access(actor, change)
            .await
            .map(|result| project(result?)),
        Err(error) => error.map(Err),
    }
}
