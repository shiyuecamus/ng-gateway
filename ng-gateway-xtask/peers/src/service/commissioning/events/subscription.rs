//! Real subscription enrollment through the public point table, with explicit timing requests.
use super::{api, identity, post, Host, Staged, DRAFTS};
use anyhow::{ensure, Result as AnyhowResult};
use serde_json::json;
use uuid::Uuid;

pub(super) async fn stage(
    host: &Host,
    driver: i32,
    lane: usize,
    width: usize,
    port: u16,
) -> AnyhowResult<Staged> {
    let devices = width / 1000;
    let stations = (0..devices)
        .map(|unit| {
            json!({
                "local_ref":format!("unit_{unit}"),"name":format!("Source_{lane}_{unit}"),
                "device_type":"Monitored","driver_config":{}
            })
        })
        .collect::<Vec<_>>();
    let proposal = json!({
        "request_id":Uuid::new_v4(), "protocol":"opcua", "devices":stations,
        "channel":{
            "name":format!("UA_{lane}"),"driver_id":driver,"status":0,
            "collection_type":0,"period":null,"report_type":1,
            "connection_policy":{"connect_timeout_ms":"12000","read_timeout_ms":"5000","write_timeout_ms":"3000"},
            "driver_config":{
                "applicationName":"Controlled measurement","applicationUri":format!("urn:ng:local:trial:{lane}"),
                "url":format!("opc.tcp://127.0.0.1:{port}/"),"auth":{"kind":"anonymous"},
                "securityPolicy":0,"securityMode":1,"subscribeBatchSize":250,
                "samplingIntervalMs":75,"publishingIntervalMs":100,
                "monitoredQueueSize":4,"discardOldest":true,"sessionTimeout":60000,"keepAliveInterval":30000
            }
        }
    });
    let draft = post(host, DRAFTS, proposal).await?;
    let root = format!("{DRAFTS}/{}", identity(&draft, "draft_id")?);
    let points = (0..width)
        .map(|n| {
            json!({
                "name":format!("Signal_{lane}_{n}"),"key":format!("p_{lane}_{n}"),
                "device":format!("D{}",n/1000),"data_type":5,
                "driver_config":{"nodeId":format!("nsu=urn:ng:changes;i={}",1001+n)}
            })
        })
        .collect::<Vec<_>>();
    let table = json!({"protocol":"opcua","points":points}).to_string();
    let uploaded = post(
        host,
        &format!("{root}/sources"),
        json!({
            "expected_draft_rev":"1","label":"Monitored values","project":table
        }),
    )
    .await?;
    ensure!(uploaded["draft_rev"] == "2", "OPC UA upload revision drift");
    let view = api(host.get(&root)).await?;
    ensure!(
        view["sources"]
            .as_array()
            .is_some_and(|rows| rows.len() == 1)
            && view["sources"][0]["entries"] == width,
        "Incomplete OPC UA source"
    );
    let source = identity(&view["sources"][0], "source_id")?;
    for unit in 0..devices {
        let choice = json!({
            "source_id":source,"expected_draft_rev":(2+unit).to_string(),
            "filter":{"purpose":"point","parent":format!("D{unit}")},
            "choice":{"device_ref":format!("unit_{unit}")},"intent":"add"
        });
        let applied = post(host, &format!("{root}/selections"), choice).await?;
        let expected = (3 + unit).to_string();
        ensure!(
            applied["draft_rev"].as_str() == Some(expected.as_str()),
            "OPC UA selection revision drift"
        );
    }
    Ok(Staged {
        root,
        devices,
        revision: 2 + devices,
        origin: json!({"entries":width,"element_type":"Int32","namespace_uri":"urn:ng:changes"}),
    })
}
