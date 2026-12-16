//! Recheck the public JSON contract from a separate loopback transport.
use super::{guest::Instance, TOPIC};
use crate::verify::{evidence::decode, execution::RunContext, peer::Peer};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde_json::{json, Value};
use std::{
    cell::Cell,
    fs,
    net::Ipv4Addr,
    path::Path,
    str, thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

/// Require the exact object rather than trusting an arbitrary item in a successful response.
pub(super) fn one(data: &Value) -> AnyhowResult<&Value> {
    let [item] = data
        .as_array()
        .context("Expected collection response")?
        .as_slice()
    else {
        anyhow::bail!("Expected one installed object");
    };
    Ok(item)
}

pub(super) fn module(data: &Value, kind: &str, expected: &str) -> AnyhowResult<Value> {
    let mut matches = data
        .as_array()
        .context("Expected installed modules")?
        .iter()
        .filter(|row| row[kind] == expected);
    let value = matches.next().context("Missing installed SDK module")?;
    ensure!(
        matches.next().is_none() && !value["id"].is_null(),
        "Ambiguous installed SDK module"
    );
    Ok(value.clone())
}

pub(super) fn number(id: &Value) -> AnyhowResult<i64> {
    id.as_i64()
        .or_else(|| id.as_str().and_then(|n| n.parse().ok()))
        .filter(|v| *v > 0)
        .context("Expected a positive SDK host identifier")
}

/// The library format and the peer address belong to the Gateway process.
#[derive(Copy, Clone)]
pub(super) enum Destination<'a> {
    Host,
    Linux {
        proxy: Ipv4Addr,
        topic: &'a str,
        host: &'a Instance<'a>,
    },
}

impl<'a> Destination<'a> {
    pub(super) fn topic(self) -> &'a str {
        match self {
            Self::Host => TOPIC,
            Self::Linux { topic, .. } => topic,
        }
    }

    pub(super) fn proxy(self) -> Ipv4Addr {
        match self {
            Self::Host => Ipv4Addr::LOCALHOST,
            Self::Linux { proxy, .. } => proxy,
        }
    }

    pub(super) fn key(self) -> &'static str {
        match self {
            Self::Host => "sdk-reference-register",
            Self::Linux { .. } => "sdk-linux-register",
        }
    }

    pub(super) fn upload(self) -> Value {
        json!(match self {
            Self::Host => "host",
            Self::Linux { .. } => "linux",
        })
    }
}

/// One command sequence per disposable Gateway, continuing across the restart.
pub(super) struct Api<'a> {
    pub(super) destination: Destination<'a>,
    pub(super) work: &'a Path,
    pub(super) endpoint: &'a Peer,
    pub(super) next: &'a Cell<u32>,
    pub(super) run: &'a RunContext,
}

impl Api<'_> {
    pub(super) fn http(
        &self,
        method: &str,
        path: &str,
        body: Value,
    ) -> AnyhowResult<(u16, Vec<u8>)> {
        let message = json!({"method":method,"path":path,"body":body});
        let mut command = self.endpoint.command(self.work, Duration::from_secs(16))?;
        command.command().arg("gateway-http");
        command.limit_output(4 * 1024 * 1024 + 64)?;
        let sequence = self.next.get();
        ensure!(sequence < 1024, "SDK installation request budget exhausted");
        self.next.set(sequence + 1);
        let result = command.run(
            self.run,
            &self.work.join(format!("response-{sequence}")),
            &serde_json::to_vec(&message)?,
        )?;
        result
            .require_success()
            .with_context(|| format!("{method} {path}"))?;
        let bytes = fs::read(result.log.context("No raw HTTP response")?.path)?;
        let split = bytes
            .iter()
            .position(|b| *b == b'\n')
            .context("No HTTP status")?;
        let status = str::from_utf8(&bytes[..split])?.parse::<u16>()?;
        Ok((status, bytes[split + 1..].to_vec()))
    }

    pub(super) fn ready(&self) -> AnyhowResult<()> {
        let start = Instant::now();
        loop {
            let (status, body) = self.http("GET", "/health/ready", Value::Null)?;
            if status == 200 {
                ensure!(body == b"OK", "Unexpected SDK readiness payload");
                return Ok(());
            }
            ensure!(
                matches!(status, 0 | 503) && start.elapsed() < Duration::from_secs(25),
                "Gateway readiness returned {status}"
            );
            thread::sleep(Duration::from_millis(120));
        }
    }

    pub(super) fn call(&self, method: &str, route: &str, body: Value) -> AnyhowResult<Value> {
        let (status, bytes) = self.http(method, &format!("/api{route}"), body)?;
        ensure!(status == 200, "{method} {route} returned HTTP {status}");
        let response: Value = decode(bytes.as_slice())?;
        response
            .get("data")
            .cloned()
            .with_context(|| format!("Missing data from {method} {route}"))
    }

    pub(super) fn get(&self, route: &str) -> AnyhowResult<Value> {
        self.call("GET", route, Value::Null)
    }

    pub(super) fn login(&self, password: &str) -> AnyhowResult<()> {
        let active = self.call(
            "POST",
            "/auth/login",
            json!({"username":"system_admin","password":password,"request_id":Uuid::new_v4()}),
        )?;
        ensure!(active == true, "Session was not established");
        Ok(())
    }

    pub(super) fn point(&self, input: &Value) -> AnyhowResult<Value> {
        let mut expected = input.clone();
        let items = self.get("/point/list")?;
        let point = one(&items)?;
        let id = number(&point["id"])?;
        expected["id"] = point["id"].clone();
        ensure!(
            *point == expected && self.get(&format!("/point/detail/{id}"))? == expected,
            "Point list or detail differs from its installation"
        );
        let device = number(&input["device_id"])?;
        let key = self.destination.key();
        ensure!(input["key"] == key, "Unexpected SDK register");
        let page = self.get(&format!("/point/page?device_id={device}&key={key}"))?;
        ensure!(
            page["total"] == "1" && page["records"] == json!([expected]),
            "Unexpected point page"
        );
        Ok(expected)
    }
}
