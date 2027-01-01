//! Authenticated host control measurements; admission is never a service-success sample.

use anyhow::{anyhow, Context, Error as AnyhowError, Result as AnyhowResult};
use ng_gateway_models::control::state::ControlOperationState;
use ng_gateway_sdk::sdk::SDK_BOOT_CONTRACT;
use reqwest::{redirect::Policy, Client, Response, Url};
use serde::{de::DeserializeOwned, Deserialize};
use serde_json::Value;
use std::{
    str::FromStr,
    time::{Duration, Instant},
};
use tokio::time;
use uuid::Uuid;

/// Fixed response memory ceiling for the sequential benchmark caller, not a server limit.
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

/// Reviewed persisted point, device, channel and activation revision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target {
    channel: i32,
    device: i32,
    /// The exact target on the indicated device.
    pub point: i32,
    revision: i64,
}

impl FromStr for Target {
    type Err = AnyhowError;
    fn from_str(text: &str) -> AnyhowResult<Self> {
        let malformed =
            || anyhow!("expected channel/device/point@revision with canonical positive IDs");
        let (ids, version) = text.split_once('@').ok_or_else(malformed)?;
        let (channel, ids) = ids.split_once('/').ok_or_else(malformed)?;
        let (device, point) = ids.split_once('/').ok_or_else(malformed)?;
        if [channel, device, point, version]
            .iter()
            .any(|v| v.is_empty() || v.starts_with('0') || !v.bytes().all(|b| b.is_ascii_digit()))
        {
            return Err(malformed());
        }
        Ok(Self {
            channel: channel.parse()?,
            device: device.parse()?,
            point: point.parse()?,
            revision: version.parse()?,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Snapshot {
    format: String,
    resolution: Resolution,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Resolution {
    channel_id: i32,
    device_id: i32,
    target: ResolvedPoint,
}
#[derive(Deserialize)]
#[serde(
    tag = "kind",
    content = "input",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum ResolvedPoint {
    Point { point_id: i32 },
}

/// Exact committed identity and state fields needed by a read-only operation observer.
#[derive(Deserialize)]
struct Operation {
    operation_id: Uuid,
    state: ControlOperationState,
    idempotency_key: Uuid,
    channel_id: i32,
    device_id: i32,
    configuration_revision: String,
    target_snapshot: Snapshot,
}

impl Operation {
    fn matches(&self, key: Uuid, target: Target) -> bool {
        !self.operation_id.is_nil()
            && self.idempotency_key == key
            && self.channel_id == target.channel
            && self.device_id == target.device
            && self.target_snapshot.format == "resolved-control.1"
            && self.target_snapshot.resolution.channel_id == target.channel
            && self.target_snapshot.resolution.device_id == target.device
            && matches!(self.target_snapshot.resolution.target,ResolvedPoint::Point{point_id} if point_id == target.point)
            && self.configuration_revision == target.revision.to_string()
    }
}

#[derive(Deserialize)]
struct Details {
    operation: Operation,
}

#[derive(Deserialize)]
struct ApiResponse<T> {
    code: u16,
    message: String,
    data: Option<T>,
}

#[derive(Deserialize)]
struct Login {
    token: String,
}

/// A measurement distinguishes request failure from an unobserved or durable outcome.
#[derive(Debug)]
pub struct Observation {
    pub operation_id: Option<Uuid>,
    pub idempotency_key: Uuid,
    pub state: Option<ControlOperationState>,
    pub admission: Option<Duration>,
    pub elapsed: Duration,
    pub error: Option<String>,
    pub observed_outcome: bool,
}

/// One authenticated HTTP client reused across a finite sequential workload.
pub struct ControlApi {
    client: Client,
    base: String,
    token: String,
}

impl ControlApi {
    /// Authenticate only against an explicitly supplied gateway URL.
    pub async fn login(base: &str, username: &str, password: &str) -> AnyhowResult<Self> {
        let url = Url::parse(base).context("invalid gateway API URL")?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(anyhow!(
                "API URL must be HTTP(S), without credentials, query or fragment"
            ));
        }
        let base = base.trim_end_matches('/').to_string();
        let client = Client::builder()
            .timeout(Duration::from_secs(30))
            .redirect(Policy::none())
            .build()?;
        let response = client
            .post(format!("{base}/api/auth/login"))
            .header("X-Gateway-Contract", SDK_BOOT_CONTRACT)
            .json(&serde_json::json!({"username":username,"password":password,"request_id":Uuid::new_v4()}))
            .send()
            .await?;
        let login: Login = decode(response).await?;
        if login.token.is_empty() {
            return Err(anyhow!("gateway returned an empty access token"));
        }
        Ok(Self {
            client,
            base,
            token: login.token,
        })
    }

    /// Submit one explicitly named point and observe its durable outcome under a separate finite budget.
    /// A lost submission response is not retried with a new idempotency key or counted as rejection.
    pub async fn measure(
        &self,
        target: Target,
        value: &Value,
        control_timeout: Duration,
        observe_timeout: Duration,
        poll_interval: Duration,
    ) -> Observation {
        let started = Instant::now();
        let key = Uuid::new_v4();
        let mut observation = Observation {
            operation_id: None,
            idempotency_key: key,
            state: None,
            admission: None,
            elapsed: Duration::ZERO,
            error: None,
            observed_outcome: false,
        };
        let operation = async {
            let response = self.client.post(format!("{}/api/control/operations",self.base))
                .bearer_auth(&self.token).header("X-Gateway-Contract",SDK_BOOT_CONTRACT)
                .json(&serde_json::json!({"operation":"point_write","target_id":target.point,
                    "expected_channel_id":target.channel,"expected_device_id":target.device,
                    "expected_configuration_revision":target.revision.to_string(),"input":value,
                    "idempotency_key":key,"timeout_ms":u32::try_from(control_timeout.as_millis())?}))
                .send().await?;
            let registered: Operation = decode(response).await?;
            if !registered.matches(key, target) {
                return Err(anyhow!(
                    "gateway returned a different control target or intent"
                ));
            }
            observation.operation_id = Some(registered.operation_id);
            observation.state = Some(registered.state);
            observation.admission = Some(started.elapsed());
            loop {
                let response = self
                    .client
                    .get(format!(
                        "{}/api/control/operations/{}",
                        self.base, registered.operation_id
                    ))
                    .bearer_auth(&self.token)
                    .header("X-Gateway-Contract", SDK_BOOT_CONTRACT)
                    .send()
                    .await?;
                let details: Details = decode(response).await?;
                if details.operation.operation_id != registered.operation_id
                    || !details.operation.matches(key, target)
                {
                    return Err(anyhow!("gateway returned a different operation identity"));
                }
                let state = details.operation.state;
                observation.state = Some(state);
                if state.is_terminal() || state == ControlOperationState::Indeterminate {
                    observation.observed_outcome = true;
                    return Ok::<(), AnyhowError>(());
                }
                time::sleep(poll_interval).await;
            }
        };
        observation.error = match time::timeout(observe_timeout, operation).await {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error.to_string()),
            Err(_) => {
                Some("Observation deadline elapsed; admission is not a completed outcome".into())
            }
        };
        observation.elapsed = started.elapsed();
        observation
    }
}

/// Bound the body before JSON allocation; never include returned credentials in an error.
async fn decode<T: DeserializeOwned>(mut response: Response) -> AnyhowResult<T> {
    let status = response.status();
    if response
        .content_length()
        .is_some_and(|length| length > MAX_RESPONSE_BYTES as u64)
    {
        return Err(anyhow!(
            "gateway response exceeds the benchmark response budget"
        ));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if bytes
            .len()
            .checked_add(chunk.len())
            .is_none_or(|size| size > MAX_RESPONSE_BYTES)
        {
            return Err(anyhow!(
                "gateway response exceeds the benchmark response budget"
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    let body: ApiResponse<T> =
        serde_json::from_slice(&bytes).context("invalid gateway API response")?;
    if !status.is_success() || body.code != 0 {
        return Err(anyhow!(
            "gateway API rejected HTTP {status}, code {}: {}",
            body.code,
            body.message
        ));
    }
    body.data
        .ok_or_else(|| anyhow!("successful API response omitted its data"))
}

#[cfg(test)]
#[path = "../../tests/unit/control_api.rs"]
mod tests;
