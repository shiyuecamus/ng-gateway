//! The authenticated resource endpoints only create proposals. Publication uses the
//! same confirmation and receipt resources as the device workspace.

use super::{
    operator,
    projection::{decimal, storage},
};
use crate::{
    extractors::ValidatedQuery,
    ingress::input_error,
    middleware::RequestContext,
    response::{error::WebError, WebResponse, WebResult},
    ManagementServices,
};
use actix_web::{
    dev::Payload,
    web::{Data, Path, Query},
    Error, FromRequest, HttpRequest,
};
use ng_gateway_contracts::management::{
    commissioning::{EditActivation, EditCounts, EditQuery, EditReviewView, EditedChannel},
    connection::DecimalU64,
};
use ng_gateway_domain::{
    domain::commissioning::limits::Assessed,
    domain::configuration::{
        edit::{Activation, Basis, Changes, Discard, Review},
        ConfigurationChange, ConfigurationRevision,
    },
    json_bound,
    ports::commissioning::Operator,
    web::input::RequestInput,
};
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    future::{ready, Ready},
    mem::size_of,
};
use uuid::{NonNilUuid, Uuid};

#[derive(Deserialize)]
pub(super) struct Address {
    draft_id: NonNilUuid,
    preview_id: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Origin {
    request_id: NonNilUuid,
}

pub(super) async fn discard(
    state: Data<ManagementServices>,
    context: RequestContext,
    path: Path<Address>,
    query: Query<Origin>,
) -> WebResult<WebResponse<bool>> {
    let review = Discard {
        draft_id: path.draft_id,
        preview_id: path.preview_id.try_into()?,
        request_id: query.request_id,
    };
    state
        .commissioning
        .discard(operator(context)?, review)
        .await?;
    Ok(WebResponse::ok(true))
}

fn basis(query: EditQuery) -> WebResult<Basis> {
    let invalid = || {
        WebError::BadRequest(
            "expected the original channel revisions in ascending channel@revision order".into(),
        )
    };
    if query.request_id.is_nil() || query.expected.len() > 4096 {
        return Err(invalid());
    }
    let mut channels = BTreeMap::new();
    if query.expected != "new" {
        for item in query.expected.split(',') {
            let (id, head) = item.split_once('@').ok_or_else(invalid)?;
            let channel = id.parse::<i32>().map_err(|_| invalid())?;
            let revision = head
                .parse::<ConfigurationRevision>()
                .map_err(|_| invalid())?;
            if channel <= 0
                || channel.to_string() != id
                || channels.len() >= 128
                || channels
                    .last_key_value()
                    .is_some_and(|(key, _)| *key >= channel)
            {
                return Err(invalid());
            }
            channels.insert(channel, revision);
        }
    }
    Ok(Basis {
        request_id: query.request_id,
        channels,
    })
}

fn counts(c: Changes) -> EditCounts {
    EditCounts {
        added: c.added,
        changed: c.changed,
        removed: c.removed,
        retained: c.retained,
    }
}

fn view(assessed: Assessed<Review>) -> WebResult<EditReviewView> {
    let result = assessed.review;
    let impact = result.impact;
    let channels = impact
        .channels
        .into_iter()
        .map(|c| EditedChannel {
            channel_id: c.channel_id,
            name: c.name,
            expected: c.expected.map(|n| DecimalU64(n.into())),
            applied: c.applied.map(|n| DecimalU64(n.into())),
            target: DecimalU64(c.target.into()),
            activation: match c.activation {
                Activation::Disabled => EditActivation::Disabled,
                Activation::Start => EditActivation::Start,
                Activation::InSession => EditActivation::InSession,
                Activation::Reconnect => EditActivation::Reconnect,
                Activation::Removed => EditActivation::Removed,
            },
            verification_points: c.verification_points,
            devices: counts(c.devices),
            points: counts(c.points),
            actions: counts(c.actions),
        })
        .collect();
    Ok(EditReviewView {
        storage: storage(assessed.storage),
        draft_id: result.version.draft_id,
        draft_rev: decimal(result.version.revision)?,
        preview_id: result.preview_id.into(),
        preview_digest: result.digest.to_string(),
        expires_ms: decimal(result.expires_ms)?,
        channels,
        control_targets: impact.controls,
        retired_grants: impact.retired_grants,
        stale_feedback: impact.stale_feedback,
        applications: impact.applications,
        reconnect_channels: impact.reconnect_channels,
    })
}

/// Bind the original principal and revisions before reading a workbook or preparing any mutation.
pub(in crate::api::boot) struct Editor {
    actor: Operator,
    original: RequestInput<Basis>,
}

impl FromRequest for Editor {
    type Error = Error;
    type Future = Ready<Result<Self, Error>>;

    fn from_request(request: &HttpRequest, payload: &mut Payload) -> Self::Future {
        ready((|| {
            let actor = operator(RequestContext::from_request(request, payload).into_inner()?)?;
            let query = ValidatedQuery::<EditQuery>::from_request(request, payload)
                .into_inner()?
                .into_inner();
            // The admitted native JSON map has the same B-tree shape with larger slots.
            let entries = if query.expected == "new" {
                0
            } else {
                query.expected.split(',').take(129).count()
            };
            if entries > 128 || query.expected.len() > 4096 {
                return Err(WebError::BadRequest("too many original revisions".into()).into());
            }
            const {
                assert!(
                    size_of::<(i32, ConfigurationRevision)>()
                        <= size_of::<(String, serde_json::Value)>()
                );
            }
            let cost = json_bound::map_bound(entries).map_err(|_| WebError::TooManyRequests)?;
            query.reserve(cost.peak).map_err(input_error)?;
            let original = query
                .map(basis)
                .transpose()
                .map_err(|error| error.into_parts().value)?;
            Ok(Self { actor, original })
        })())
    }
}

impl Editor {
    pub(in crate::api::boot) async fn propose(
        self,
        state: &ManagementServices,
        input: RequestInput<ConfigurationChange>,
    ) -> RequestInput<WebResult<WebResponse<EditReviewView>>> {
        let original = self.original.into_parts();
        let result = state
            .commissioning
            .propose(self.actor, original.value, input)
            .await;
        drop(original.retention);
        result.map(|item| Ok(WebResponse::ok(view(item?)?)))
    }
}
