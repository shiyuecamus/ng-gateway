//! Check effective deployment settings before the Gateway startup parser consumes them.
use crate::workspace_root;
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Read},
};
use toml_edit::DocumentMut;

#[derive(Deserialize)]
#[serde(tag = "source", rename_all = "snake_case", deny_unknown_fields)]
enum Deployment {
    Compose { document: Value },
    Helm { config: Value, deployment: Value },
}

fn settings(environment: &Value) -> AnyhowResult<BTreeMap<String, String>> {
    environment
        .as_object()
        .context("Expected an environment map")?
        .iter()
        .filter(|(key, _)| key.starts_with("NG__"))
        .map(|(key, value)| {
            Ok((
                key.clone(),
                value
                    .as_str()
                    .context("Expected a string gateway setting")?
                    .to_owned(),
            ))
        })
        .collect()
}

fn port(number: &Value) -> AnyhowResult<u16> {
    if let Some(value) = number.as_str() {
        return Ok(value.parse()?);
    }
    Ok(number.as_u64().context("Invalid port number")?.try_into()?)
}

fn inspect(input: Deployment, default_port: u16) -> AnyhowResult<Value> {
    match input {
        Deployment::Compose { document } => {
            let service = &document["services"]["gateway"];
            let ports = service["ports"]
                .as_array()
                .context("Gateway lacks Compose ports")?
                .iter()
                .map(|row| Ok((port(&row["target"])?, port(&row["published"])?)))
                .collect::<AnyhowResult<BTreeSet<_>>>()?;
            ensure!(
                ports.contains(&(default_port, 8978)),
                "Compose HTTP port differs from the Docker template"
            );
            let env = match service.get("environment") {
                Some(values) => settings(values)?,
                None => BTreeMap::new(),
            };
            Ok(json!({"settings":env,"ports":ports}))
        }
        Deployment::Helm { config, deployment } => {
            ensure!(
                config["kind"] == "ConfigMap" && deployment["kind"] == "Deployment",
                "Missing Helm resources"
            );
            let name = config["metadata"]["name"]
                .as_str()
                .filter(|s| !s.is_empty())
                .context("Unnamed ConfigMap")?;
            let mut gateways = deployment["spec"]["template"]["spec"]["containers"]
                .as_array()
                .context("Missing pod containers")?
                .iter()
                .filter(|row| row["name"] == "gateway");
            let gateway = gateways.next().context("No Gateway container")?;
            ensure!(gateways.next().is_none(), "Multiple Gateway containers");
            ensure!(
                gateway["envFrom"]
                    .as_array()
                    .is_some_and(|refs| refs.iter().any(|row| row["configMapRef"]["name"] == name)),
                "Helm uses a different ConfigMap"
            );
            let env = settings(&config["data"])?;
            ensure!(!env.is_empty(), "No explicit Helm settings");
            for entry in gateway["ports"].as_array().context("Missing ports")? {
                let key = match entry["name"].as_str() {
                    Some("http") => "NG__WEB__PORT",
                    Some("https") => "NG__WEB__TLS__PORT",
                    _ => continue,
                };
                if let Some(configured) = env.get(key) {
                    ensure!(
                        configured.parse::<u16>()? == port(&entry["containerPort"])?,
                        "Inconsistent Helm listener"
                    );
                }
            }
            Ok(json!({"settings":env,"configmap":name}))
        }
    }
}

pub(super) fn check() -> AnyhowResult<()> {
    let path = workspace_root()?.join("deploy/docker/resources/gateway.toml");
    let template = fs::read_to_string(path)?.parse::<DocumentMut>()?;
    let default_port = template
        .get("web")
        .and_then(|web| web.get("port"))
        .and_then(|v| v.as_integer())
        .context("Missing default web port")?
        .try_into()?;
    println!(
        "{}",
        inspect(
            serde_json::from_reader(io::stdin().lock().take(8 * 1024 * 1024))?,
            default_port
        )?
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{inspect, Deployment};
    use serde_json::json;

    #[test]
    fn compose_checks_the_published_mapping() {
        let compose = |published| Deployment::Compose {
            document: json!({"services":{"gateway":{"ports":[{"target":8080,"published":published}]}}}),
        };
        assert!(inspect(compose("8978"), 8080).is_ok());
        assert!(inspect(compose("8979"), 8080).is_err());
    }

    #[test]
    fn helm_checks_reference_and_effective_port() {
        let helm = |name, port| Deployment::Helm {
            config: json!({"kind":"ConfigMap","metadata":{"name":"gateway"},"data":{"NG__WEB__PORT":"8988"}}),
            deployment: json!({"kind":"Deployment","spec":{"template":{"spec":{"containers":[{"name":"gateway",
            "envFrom":[{"configMapRef":{"name":name}}],"ports":[{"name":"http","containerPort":port}]}]}}}}),
        };
        assert!(inspect(helm("gateway", 8988), 8978).is_ok());
        assert!(inspect(helm("other", 8988), 8978).is_err());
        assert!(inspect(helm("gateway", 8978), 8978).is_err());
    }
}
