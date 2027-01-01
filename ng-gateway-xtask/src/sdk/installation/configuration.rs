//! Strict expected transitions of the disposable SDK installation.
//! The public HTTP flow is observed at proposal, confirmation and durable readback.

use super::api::{one, Api};
use crate::verify::{
    evidence::{decode, valid_hash},
    system::Revision,
};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use uuid::{NonNilUuid, Uuid};

#[derive(Clone, Copy)]
pub(super) enum Setup {
    Channel,
    Device(i64),
    Point(i64),
    Enable(i64),
    Disable(i64),
}

impl Setup {
    fn route(self) -> (&'static str, &'static str, Option<i64>) {
        match self {
            Self::Channel => ("POST", "/channel", None),
            Self::Device(id) => ("POST", "/device", Some(id)),
            Self::Point(id) => ("POST", "/point", Some(id)),
            Self::Enable(id) | Self::Disable(id) => ("PUT", "/channel/change-status", Some(id)),
        }
    }
}

struct Form {
    method: &'static str,
    path: String,
    channel: Option<(i64, Revision)>,
}

#[derive(Deserialize)]
struct Planned {
    channel_id: i64,
    expected: Option<Revision>,
    target: Revision,
    activation: String,
}

#[derive(Deserialize)]
struct Applied {
    channel_id: i64,
    target_revision: Revision,
    desired: Revision,
}

impl Api<'_> {
    fn open_form(&self, step: Setup) -> AnyhowResult<Form> {
        let (method, route, id) = step.route();
        let (channel, expected) = if let Some(id) = id {
            let current = self.get(&format!("/channel/detail/{id}"))?;
            let revision = &current["configuration"]["desired_revision"];
            let opened = Revision::deserialize(revision)?;
            ensure!(
                current["id"] == id && current["configuration"]["channel_id"] == id,
                "SDK form opened a different channel"
            );
            (
                Some((id, opened)),
                format!(
                    "{id}@{}",
                    revision.as_str().context("missing installed revision")?
                ),
            )
        } else {
            (None, String::from("new"))
        };
        let path = format!("{route}?request_id={}&expected={expected}", Uuid::new_v4());
        Ok(Form {
            method,
            path,
            channel,
        })
    }

    pub(super) fn reject_point(
        &self,
        channel: i64,
        invalid: Value,
        expected: u16,
    ) -> AnyhowResult<()> {
        let form = self.open_form(Setup::Point(channel))?;
        let (status, bytes) = self.http(form.method, &format!("/api{}", form.path), invalid)?;
        ensure!(
            status == expected,
            "Expected point rejection {expected}, received HTTP {status}"
        );
        if status == 422 {
            let rejected: Value = decode(bytes.as_slice())?;
            ensure!(
                rejected["message"].as_str().is_some_and(|message| {
                    message.contains("invalid logical point range: invalid numeric bound")
                }),
                "Point rejection did not identify the invalid logical range"
            );
        }
        ensure!(
            self.get("/point/list")? == json!([])
                && self.open_form(Setup::Point(channel))?.channel == form.channel,
            "Rejected point changed the installed points or channel revision"
        );
        Ok(())
    }

    pub(super) fn publish(&self, step: Setup, body: Value) -> AnyhowResult<i64> {
        let form = self.open_form(step)?;
        let proposal = self.call(form.method, &form.path, body)?;
        let target = Planned::deserialize(one(&proposal["channels"])?)?;
        let id = target.channel_id;
        let expected = match form.channel {
            None => {
                id > 0 && target.expected.is_none() && target.target == Revision::try_from("1")?
            }
            Some((channel, head)) => {
                channel == id
                    && Some(head) == target.expected
                    && head.immediately_precedes(target.target)
            }
        };
        let reconnect = match step {
            Setup::Disable(_) => vec![id],
            _ => Vec::new(),
        };
        let strategy = match step {
            Setup::Enable(_) => "start",
            _ => "disabled",
        };
        for field in ["draft_id", "preview_id"] {
            NonNilUuid::deserialize(&proposal[field])?;
        }
        ensure!(
            expected
                && target.activation == strategy
                && proposal["reconnect_channels"] == json!(reconnect)
                && valid_hash(&proposal["preview_digest"])
                && proposal["retired_grants"] == 0
                && proposal["stale_feedback"] == 0,
            "SDK review crossed an unexpected channel, activation or authority boundary"
        );
        let change = Uuid::new_v4();
        let receipt=self.call("POST","/commissioning/changes",json!({
            "change_id":change,"draft_id":proposal["draft_id"],"draft_rev":proposal["draft_rev"],
            "preview_id":proposal["preview_id"],"preview_digest":proposal["preview_digest"],
            "confirmed_reconnect_channels":reconnect
        }))?;
        let persisted = self.get(&format!("/commissioning/changes/{change}"))?;
        for result in [receipt, persisted] {
            let item = Applied::deserialize(one(&result["channels"])?)?;
            ensure!(
                result["change_id"] == json!(change)
                    && result["draft_id"] == proposal["draft_id"]
                    && result["draft_rev"] == proposal["draft_rev"]
                    && item.channel_id == id
                    && item.target_revision == target.target
                    && item.desired == target.target,
                "SDK publication did not match its original acknowledgement"
            );
        }
        Ok(id)
    }
}
