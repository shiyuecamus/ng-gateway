//! Anonymous SDK downloads. No request can select a server, upload content or use operator credentials.
use super::NAMES;
use anyhow::{ensure, Context, Result as AnyhowResult};
use reqwest::{
    header::{ACCEPT, LOCATION},
    redirect::Policy,
    Client, Response, StatusCode, Url,
};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    fs::OpenOptions,
    io::{self, Read, Write},
    os::unix::fs::OpenOptionsExt,
    time::Duration,
};
use tokio::runtime::Builder;

const REPOSITORY: &str = "shiyuecamus/ng-gateway";
const METADATA: u64 = 8 * 1024 * 1024;
const REGISTRY: &str = "https://registry-1.docker.io/v2";

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Object {
    Index { name: String },
    Crate { name: String, version: String },
    Manifest { reference: String },
    Blob { digest: String, size: u64 },
}

fn digest(s: &str) -> bool {
    s.strip_prefix("sha256:").is_some_and(|v| {
        v.len() == 64
            && v.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    })
}

fn version(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 120
        && s.starts_with(|c: char| c.is_ascii_digit())
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b".-+".contains(&c))
}

impl Object {
    fn url(&self) -> AnyhowResult<(String, u64)> {
        match self {
            Self::Index { name } if NAMES.contains(&name.as_str()) => {
                Ok((format!("https://index.crates.io/ng/-g/{name}"), METADATA))
            }
            Self::Crate { name, version: v } if NAMES.contains(&name.as_str()) && version(v) => {
                Ok((
                    format!("https://static.crates.io/crates/{name}/{name}-{v}.crate"),
                    64 * 1024 * 1024,
                ))
            }
            Self::Manifest { reference }
                if digest(reference) || reference.strip_prefix("sdk-").is_some_and(version) =>
            {
                Ok((
                    format!("{REGISTRY}/{REPOSITORY}/manifests/{reference}"),
                    METADATA,
                ))
            }
            Self::Blob { digest: id, size }
                if digest(id) && (1..=8 * 1024 * 1024 * 1024).contains(size) =>
            {
                Ok((format!("{REGISTRY}/{REPOSITORY}/blobs/{id}"), *size))
            }
            _ => anyhow::bail!("Unregistered release object"),
        }
    }
}

/// The signed CDN location is opaque and may contain a query. Never log or forward the bearer.
fn cdn(text: &str) -> AnyhowResult<Url> {
    let url = Url::parse(text).map_err(|_| anyhow::anyhow!("Invalid Docker CDN location"))?;
    ensure!(
        url.scheme() == "https"
            && url.host_str() == Some("production.cloudfront.docker.com")
            && url.port().is_none()
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none(),
        "Foreign Docker object redirect"
    );
    Ok(url)
}

fn client() -> AnyhowResult<Client> {
    Ok(Client::builder()
        .no_proxy()
        .https_only(true)
        .redirect(Policy::none())
        .retry(reqwest::retry::never())
        .user_agent("ng-gateway-sdk-verification")
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .timeout(Duration::from_secs(240))
        .build()?)
}

#[derive(Deserialize)]
struct Authorization {
    token: String,
}

async fn anonymous(client: &Client) -> AnyhowResult<Authorization> {
    let mut grant=client.get(format!("https://auth.docker.io/token?service=registry.docker.io&scope=repository%3A{REPOSITORY}%3Apull"))
        .send().await.map_err(reqwest::Error::without_url)?;
    ensure!(
        grant.status() == StatusCode::OK,
        "No anonymous Docker grant"
    );
    let mut raw = Vec::new();
    while let Some(chunk) = grant.chunk().await.map_err(reqwest::Error::without_url)? {
        ensure!(raw.len() + chunk.len() <= 65536, "Oversized registry grant");
        raw.extend_from_slice(&chunk);
    }
    let result: Authorization =
        serde_json::from_slice(&raw).map_err(|_| anyhow::anyhow!("Malformed Docker grant"))?;
    ensure!(
        !result.token.is_empty()
            && result.token.len() <= 16384
            && result.token.bytes().all(|c| c.is_ascii_graphic()),
        "Invalid anonymous Docker authorization"
    );
    Ok(result)
}

async fn get(object: &Object, url: &str) -> AnyhowResult<Response> {
    let client = client()?;
    let mut request = client.get(url);
    if matches!(object, Object::Blob { .. } | Object::Manifest { .. }) {
        request = request.bearer_auth(anonymous(&client).await?.token);
    }
    if matches!(object, Object::Manifest { .. }) {
        request = request.header(
            ACCEPT,
            "application/vnd.oci.image.index.v1+json, application/vnd.oci.image.manifest.v1+json",
        );
    }
    let response = request.send().await.map_err(reqwest::Error::without_url)?;
    if matches!(object, Object::Blob { .. }) && response.status() == StatusCode::TEMPORARY_REDIRECT
    {
        let location = response
            .headers()
            .get(LOCATION)
            .context("Missing anonymous blob redirect")?
            .to_str()?;
        return client
            .get(cdn(location)?)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .map_err(Into::into);
    }
    Ok(response)
}

async fn receive(object: Object) -> AnyhowResult<()> {
    let (url, limit) = object.url()?;
    let mut response = get(&object, &url).await?;
    let status = response.status();
    let limit = if status == StatusCode::OK {
        limit
    } else {
        8192
    };
    let expected = response.content_length();
    ensure!(
        expected.is_none_or(|n| n <= limit),
        "Public SDK response exceeds limit"
    );
    let mut headers = response.headers().get_all("docker-content-digest").iter();
    let claimed = headers
        .next()
        .map(|v| v.to_str())
        .transpose()?
        .map(str::to_owned);
    ensure!(
        headers.next().is_none() && claimed.as_deref().is_none_or(digest),
        "Ambiguous Docker digest"
    );
    let mut dest = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open("body")?;
    let mut seen = 0u64;
    let mut hash = Sha256::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        seen = seen
            .checked_add(chunk.len() as u64)
            .context("Download overflow")?;
        ensure!(seen <= limit, "Unbounded public SDK response");
        dest.write_all(&chunk)?;
        hash.update(&chunk);
    }
    ensure!(
        expected.is_none_or(|n| n == seen),
        "Truncated public SDK response"
    );
    dest.sync_all()?;
    println!(
        "{}",
        json!({"status":status.as_u16(),"bytes":seen,"sha256":hex::encode(hash.finalize()),"docker_digest":claimed})
    );
    Ok(())
}

/// Run one registered GET at a time in a private working directory.
pub(crate) fn fetch() -> AnyhowResult<()> {
    let mut request = Vec::new();
    io::stdin().take(8193).read_to_end(&mut request)?;
    ensure!(request.len() <= 8192, "Oversized release query");
    let object = serde_json::from_slice(&request)?;
    Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()?
        .block_on(receive(object))
}

#[cfg(test)]
mod tests {
    use super::{cdn, Object};
    use serde_json::json;

    #[test]
    fn only_the_sdk_objects_and_an_anonymous_cdn_redirect_are_routable() {
        for row in [
            json!({"kind":"manifest","reference":"sdk-0.5.0/../other"}),
            json!({"kind":"index","name":"unrelated"}),
            json!({"kind":"crate","name":"ng-gateway-error","version":"0.5.0?alt"}),
            json!({"kind":"blob","digest":format!("sha256:{}","a".repeat(64)),"size":0}),
            json!({"kind":"manifest","reference":"sdk-0.5.0","url":"https://example.invalid"}),
            json!({"kind":"upload","name":"ng-gateway-sdk"}),
        ] {
            assert!(!serde_json::from_value::<Object>(row).is_ok_and(|input| input.url().is_ok()));
        }
        assert!(cdn("https://production.cloudfront.docker.com/blob?sig=opaque").is_ok());
        for url in [
            "http://production.cloudfront.docker.com/blob",
            "https://production.cloudfront.docker.com.evil.invalid/",
            "https://example.invalid@production.cloudfront.docker.com/",
            "https://127.0.0.1/",
            "https://production.cloudfront.docker.com:8443/",
            "https://registry-1.docker.io/v2/",
        ] {
            assert!(cdn(url).is_err());
        }
    }
}
