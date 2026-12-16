//! Bind named-type lookups to closed MMS associations, preserving concurrent ordering.
use crate::verify::evidence::{decode, records};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeSet, path::Path};

#[derive(Deserialize, Serialize, Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
#[serde(rename_all = "lowercase")]
enum Scope {
    Vmd,
    Domain,
    Association,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    scope: Scope,
    item: String,
    invoke: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Closed {
    alias_peer: String,
    variables: u16,
    named_queries: Vec<Query>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Lookup {
    scope: Scope,
    variable: u16,
    invoke: u32,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Association {
    variables: u16,
    queries: Vec<Lookup>,
}

pub(super) fn capture(path: &Path) -> AnyhowResult<Value> {
    let mut sessions = Vec::new();
    records(path, |line, text| {
        if line == 1 {
            ensure!(text == "READY", "MMS service did not start");
            return Ok(());
        }
        let closed = decode::<Closed>(text.as_bytes())?;
        ensure!(
            closed.alias_peer == "association_closed",
            "Incomplete MMS association"
        );
        let mut queries = Vec::new();
        for query in closed.named_queries {
            let item = if query.scope == Scope::Domain {
                query
                    .item
                    .strip_prefix("DomainName:\n domain=PlantDomain\n item=")
                    .and_then(|s| s.strip_suffix('\n'))
                    .context("Wrong named-type domain")?
            } else {
                &query.item
            };
            let variable = item
                .strip_prefix("Native")
                .filter(|s| !s.starts_with(['0', '+']))
                .context("Foreign named-type query")?
                .parse()?;
            queries.push(Lookup {
                scope: query.scope,
                variable,
                invoke: query.invoke,
            });
        }
        sessions.push(Association {
            variables: closed.variables,
            queries,
        });
        Ok(())
    })?;
    ensure!(!sessions.is_empty(), "Missing MMS association result");
    Ok(serde_json::to_value(sessions)?)
}

pub(super) fn verify(payload: &Value) -> AnyhowResult<()> {
    let sessions = Vec::<Association>::deserialize(payload)?;
    ensure!(!sessions.is_empty(), "Missing closed MMS association");
    for session in sessions {
        // The pinned proxy bounds each association separately and serves three linked names.
        ensure!(
            (1..=128).contains(&session.variables) && (1..=1024).contains(&session.queries.len()),
            "Invalid MMS catalogue or query budget"
        );
        let mut observed = BTreeSet::new();
        let mut invoked = BTreeSet::new();
        for query in session.queries {
            ensure!(
                (1..=session.variables).contains(&query.variable) && invoked.insert(query.invoke),
                "Foreign MMS definition or reused request identity"
            );
            observed.insert((query.variable, query.scope));
        }
        for variable in 1..=session.variables {
            ensure!(
                [Scope::Vmd, Scope::Domain, Scope::Association]
                    .iter()
                    .all(|&scope| observed.contains(&(variable, scope))),
                "Incomplete MMS named-type resolution"
            );
        }
    }
    Ok(())
}
