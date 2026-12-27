//! API client bound to a single owned, freshly initialized verification installation.

use super::{client, local, local_port, LOGIN, MAX_RESPONSE};
use anyhow::{ensure, Context as _, Result as AnyhowResult};
use reqwest::{Client, RequestBuilder, Response};
use serde_json::{json, Value};
use std::{
    fs::OpenOptions,
    io::Write,
    os::unix::fs::OpenOptionsExt,
    str,
    time::{Duration, Instant},
};
use tokio::time::sleep;
use uuid::Uuid;

const SESSION: &str = ".native-password";
pub(super) const INFO: &str = "/api/user/userinfo";

pub(super) async fn response(mut answer: Response) -> AnyhowResult<(u16, Vec<u8>)> {
    let status = answer.status().as_u16();
    let mut bytes = Vec::new();
    while let Some(chunk) = answer.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= MAX_RESPONSE,
            "Oversized native API response"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok((status, bytes))
}

pub(super) async fn json_response(answer: Response) -> AnyhowResult<(u16, Value)> {
    let json = answer
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .is_some_and(|h| h.as_bytes().starts_with(b"application/json"));
    let encoded = answer
        .headers()
        .contains_key(reqwest::header::CONTENT_ENCODING);
    let (status, bytes) = response(answer).await?;
    let data = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).with_context(||format!("Invalid gateway response: HTTP {status}, {} bytes, JSON header {json}, coded {encoded}",bytes.len()))?
    };
    Ok((status, data))
}

pub(super) async fn api(request: RequestBuilder) -> AnyhowResult<Value> {
    let answer = request.send().await.map_err(|e| e.without_url())?;
    let (status, mut envelope) = json_response(answer).await?;
    ensure!(
        status == 200 && envelope["code"] == 0,
        "Native API status {status}, code {}",
        envelope["code"]
    );
    Ok(envelope["data"].take())
}

pub(super) struct Host {
    pub(super) web: Client,
    pub(super) origin: String,
    token: String,
}

impl Host {
    async fn login(&mut self, secret: &str) -> AnyhowResult<()> {
        let reply = api(self
            .web
            .post(format!("{}{LOGIN}", self.origin))
            .header("Origin", &self.origin)
            .header("X-Gateway-Contract", "boot")
            .json(
                &json!({"username":"system_admin","password":secret,"request_id":Uuid::new_v4()}),
            ))
        .await?;
        self.token = reply["token"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() < 16384)
            .context("No native session")?
            .to_owned();
        Ok(())
    }

    pub(super) async fn connect(first: bool) -> AnyhowResult<Self> {
        let origin = format!("http://127.0.0.1:{}", local_port()?);
        let web = client(20)?;
        let start = Instant::now();
        loop {
            ensure!(
                start.elapsed() < Duration::from_secs(40),
                "Disposable user endpoint was not ready"
            );
            match web
                .get(format!("{origin}{INFO}"))
                .header("X-Gateway-Contract", "boot")
                .header("Origin", &origin)
                .send()
                .await
            {
                Ok(reply) if reply.status().as_u16() == 401 => break,
                Ok(reply) if reply.status().as_u16() == 503 => {}
                Err(e) if e.is_connect() => {}
                _ => anyhow::bail!("Unexpected unauthenticated user response"),
            }
            sleep(Duration::from_millis(30)).await;
        }
        let mut host = Self {
            web,
            origin,
            token: String::new(),
        };
        if first {
            let file: Value = serde_json::from_slice(&local(
                "data/ng-gateway.db.identity/bootstrap-admin.json",
                16384,
            )?)?;
            let previous = file["password"]
                .as_str()
                .context("Missing disposable seed")?;
            host.login(previous).await?;
            let secret = format!("Disposable Gateway test {}", Uuid::new_v4());
            api(host
                .auth(host.web.put(format!("{}/api/auth/password", host.origin)))
                .json(&json!({"old_password":previous,"new_password":secret})))
            .await?;
            let mut owned = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(SESSION)?;
            owned.write_all(secret.as_bytes())?;
            owned.sync_all()?;
        }
        host.login(str::from_utf8(&local(SESSION, 256)?)?).await?;
        Ok(host)
    }

    pub(super) fn auth(&self, request: RequestBuilder) -> RequestBuilder {
        request
            .header("X-Gateway-Contract", "boot")
            .header("Origin", &self.origin)
            .bearer_auth(&self.token)
    }

    pub(super) fn get(&self, path: &str) -> RequestBuilder {
        self.auth(self.web.get(format!("{}{path}", self.origin)))
    }
}
