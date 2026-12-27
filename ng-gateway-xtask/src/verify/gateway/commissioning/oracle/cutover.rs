//! Bind one observed switch to the request written before the POST, the public
//! receipt and original rows on the same installation, independently of timing.
use super::{Directory, Mode, MS};
use crate::verify::evidence::bounded_bytes;
use anyhow::{ensure, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::Value;
use std::path::Path;
use uuid::Uuid;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Confirmation {
    recorded_ns: u64,
    source: Uuid,
    channel: i32,
    device: i32,
    request: Request,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    change_id: Uuid,
    draft_id: Uuid,
    draft_rev: String,
    preview_id: Uuid,
    preview_digest: String,
    confirmed_reconnect_channels: Vec<i32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Interaction {
    start_ns: u64,
    imported_ns: u64,
    confirmation_ns: u64,
    end_ns: u64,
    installed: Installed,
    result: Receipt,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Installed {
    change_id: Uuid,
    draft_id: Uuid,
    draft_rev: u64,
    preview_id: Uuid,
    preview_digest: String,
    committed_ms: u64,
    source: Uuid,
    boot_id: Uuid,
    run_id: Uuid,
    strategy: Strategy,
    channel: i32,
    device: i32,
    point: i32,
    station: u16,
    ioa: u32,
    key: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Strategy {
    InSession,
}

#[derive(Deserialize)]
struct Receipt {
    change_id: Uuid,
    draft_id: Uuid,
    draft_rev: String,
    committed_ms: String,
    channels: [Channel; 1],
}

#[derive(Deserialize)]
struct Channel {
    channel_id: i32,
    target_revision: String,
    desired: String,
    applied: String,
    state: Active,
    verification: Verification,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Active {
    Active,
}

#[derive(Deserialize)]
struct Verification {
    activated: bool,
    change_id: Uuid,
    channel_id: i32,
    revision: String,
    attempt: String,
    boot_id: Uuid,
    run_id: Uuid,
    expected: u32,
    observed: u32,
    qualified: u32,
    gaps: String,
}

impl Confirmation {
    fn check(&self, installed: &Installed, receipt: &Receipt) -> AnyhowResult<()> {
        let requested = &self.request;
        let mut digest = [0; 32];
        hex::decode_to_slice(&requested.preview_digest, &mut digest)?;
        ensure!(
            !requested.change_id.is_nil()
                && !requested.draft_id.is_nil()
                && !requested.preview_id.is_nil()
                && !self.source.is_nil()
                && requested.confirmed_reconnect_channels.is_empty()
                && requested.draft_rev == "3"
                && requested.preview_digest == hex::encode(digest),
            "Invalid original publication request"
        );
        ensure!(
            receipt.change_id == requested.change_id
                && receipt.draft_id == requested.draft_id
                && receipt.draft_rev == requested.draft_rev
                && installed.change_id == requested.change_id
                && installed.draft_id == requested.draft_id
                && installed.draft_rev.to_string() == requested.draft_rev
                && installed.preview_id == requested.preview_id
                && installed.preview_digest == requested.preview_digest
                && installed.source == self.source
                && installed.committed_ms > 0
                && receipt.committed_ms == installed.committed_ms.to_string(),
            "Publication request, receipt and installed preview disagree"
        );
        let [channel] = &receipt.channels;
        ensure!(
            matches!(installed.strategy, Strategy::InSession)
                && matches!(channel.state, Active::Active)
                && self.channel == installed.channel
                && self.device == installed.device
                && channel.channel_id == self.channel
                && channel.target_revision == "2"
                && channel.desired == "2"
                && channel.applied == "2",
            "Wrong activation or affected channel"
        );
        let proof = &channel.verification;
        ensure!(
            proof.activated
                && proof.attempt == "1"
                && proof.channel_id == self.channel
                && proof.revision == channel.applied
                && proof.change_id == requested.change_id
                && !proof.boot_id.is_nil()
                && proof.boot_id == installed.boot_id
                && !proof.run_id.is_nil()
                && proof.run_id == installed.run_id
                && proof.expected == 1
                && proof.observed == 0
                && proof.qualified == 0
                && proof.gaps == "0",
            "Wrong window for the newly added silent point"
        );
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) struct Extension {
    pub(super) channel: i32,
    pub(super) device: i32,
    pub(super) point: i32,
    pub(super) opening: u64,
    pub(super) completed: u64,
}

impl Extension {
    pub(super) fn read(
        dir: &Path,
        mode: Mode,
        client: &Value,
        origin: u64,
        directory: &Directory,
    ) -> AnyhowResult<Option<Self>> {
        let path = dir.join("requested-change.json");
        if mode != Mode::Publish {
            ensure!(
                !path.try_exists()? && client["interaction"]["installed"].is_null(),
                "Unexpected topology change"
            );
            return Ok(None);
        }
        let intent: Confirmation = serde_json::from_slice(&bounded_bytes(&path, 4096)?)?;
        let activity: Interaction = serde_json::from_value(client["interaction"].clone())?;
        let installed = &activity.installed;
        intent.check(installed, &activity.result)?;
        ensure!(
            activity.start_ns >= origin + 5_000 * MS
                && activity.start_ns <= activity.imported_ns
                && activity.imported_ns <= activity.confirmation_ns
                && activity.confirmation_ns <= intent.recorded_ns
                && intent.recorded_ns < activity.end_ns
                && activity.end_ns < origin + 25_000 * MS,
            "Publication outside the recorded confirmation interval"
        );
        ensure!(
            installed.point > 0
                && installed.station == 100
                && installed.ioa == 1001
                && installed.key == "p_0_0_1001"
                && !directory
                    .positions
                    .keys()
                    .any(|(_, _, p)| *p == installed.point)
                && directory
                    .positions
                    .iter()
                    .any(|((c, d, _), pos)| *c == installed.channel
                        && *d == installed.device
                        && pos.lane == 0
                        && pos.station == 0),
            "Read addition does not extend the confirmed station"
        );
        Ok(Some(Self {
            channel: installed.channel,
            device: installed.device,
            point: installed.point,
            opening: intent.recorded_ns,
            completed: activity.end_ns,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::{AnyhowResult, Directory, Extension, Mode, Uuid, MS};
    use crate::verify::gateway::commissioning::oracle::Position;
    use serde_json::{json, Value};
    use std::{collections::HashMap, fs};

    #[test]
    fn a_consistent_but_unrequested_change_or_wrong_window_cannot_certify_a_switch(
    ) -> AnyhowResult<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("requested-change.json");
        let before = Directory {
            positions: HashMap::from([(
                (8, 42, 13),
                Position {
                    lane: 0,
                    station: 0,
                    offset: 0,
                },
            )]),
        };
        let change = Uuid::from_u128(101);
        let draft = Uuid::from_u128(102);
        let preview = Uuid::from_u128(103);
        let source = Uuid::from_u128(104);
        let boot = Uuid::from_u128(105);
        let run = Uuid::from_u128(106);
        let digest = "b2".repeat(32);
        let at = 6_000 * MS;
        let requested = json!({
            "channel":8, "device":42, "source":source, "recorded_ns":at,
            "request":{"change_id":change,"draft_id":draft,"draft_rev":"3",
                "preview_id":preview,"preview_digest":digest,"confirmed_reconnect_channels":[]}
        });
        let proof = json!({
            "activated":true, "change_id":change,"channel_id":8,"revision":"2",
            "attempt":"1","boot_id":boot,"run_id":run,"expected":1,"observed":0,"qualified":0,"gaps":"0"
        });
        let stored = json!({
            "change_id":change,"draft_id":draft,"draft_rev":3,"preview_id":preview,
            "preview_digest":digest,"source":source,"boot_id":boot,"run_id":run,
            "committed_ms":99,"strategy":"in_session","channel":8,"device":42,
            "point":101,"station":100,"ioa":1001,"key":"p_0_0_1001"
        });
        let activity = json!({
            "start_ns":at-3, "imported_ns":at-2, "confirmation_ns":at-1, "end_ns":at+1,
            "installed":stored, "result":{"change_id":change,"draft_id":draft,"draft_rev":"3",
             "committed_ms":"99","channels":[{"channel_id":8,"state":"active","desired":"2",
             "applied":"2","target_revision":"2","verification":proof}]}
        });
        let verify = |value: &Value| {
            Extension::read(
                dir.path(),
                Mode::Publish,
                &json!({"interaction":value}),
                1,
                &before,
            )
        };
        assert!(verify(&activity).is_err());
        fs::write(&path, serde_json::to_vec(&requested)?)?;
        assert!(verify(&activity)?.is_some());
        assert!(Extension::read(dir.path(), Mode::Off, &Value::Null, 1, &before).is_err());
        let mut substituted = activity.clone();
        let foreign = json!(Uuid::from_u128(700));
        substituted["installed"]["change_id"] = foreign.clone();
        substituted["result"]["change_id"] = foreign.clone();
        substituted["result"]["channels"][0]["verification"]["change_id"] = foreign;
        assert!(verify(&substituted).is_err());
        for (path, wrong) in [
            ("/installed/preview_id", json!(draft)),
            ("/installed/draft_rev", json!(2)),
            ("/installed/source", json!(preview)),
            ("/installed/preview_digest", json!("a3".repeat(32))),
            ("/installed/station", json!(101)),
            ("/installed/strategy", json!("reconnect")),
            ("/installed/point", json!(13)),
            ("/result/committed_ms", json!("100")),
            ("/result/channels/0/state", json!("activating")),
            ("/result/channels/0/verification/boot_id", json!(run)),
            ("/result/channels/0/verification/run_id", json!(boot)),
            ("/result/channels/0/verification/attempt", json!("2")),
            ("/result/channels/0/verification/channel_id", json!(9)),
            ("/result/channels/0/verification/revision", json!("1")),
            ("/result/channels/0/verification/qualified", json!(1)),
            ("/confirmation_ns", json!(at + 1)),
            ("/end_ns", json!(at)),
        ] {
            let mut altered = activity.clone();
            *altered
                .pointer_mut(path)
                .ok_or_else(|| anyhow::anyhow!("Missing fixture field {path}"))? = wrong;
            assert!(verify(&altered).is_err(), "Admitted {path}");
        }
        dir.close()?;
        Ok(())
    }
}
