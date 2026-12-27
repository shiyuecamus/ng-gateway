//! Independent SCL, mapping and device coordinates for an unbuffered report station.

use super::{identity, json_response, multipart, post, Host, Staged, DRAFTS};
use anyhow::{ensure, Result as AnyhowResult};
use reqwest::header::CONTENT_TYPE;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fmt::Write;
use uuid::Uuid;

pub(super) const MEMBERS: usize = 250;

struct Project {
    scl: String,
    mapping: Value,
}

impl Project {
    /// The identifiers are generated solely from the fixed lane and slot numbers.
    /// The independent IED builds its own data model without reading this XML.
    fn assemble(lane: usize, width: usize, domain: &str) -> AnyhowResult<Self> {
        let mut objects = String::new();
        for k in 1..=width / 4 {
            write!(objects, r#"<DO name="Block{k}" type="Box"/>"#)?;
        }
        let mut directions = Vec::with_capacity(width);
        let mut reports = Vec::with_capacity(width / MEMBERS);
        let mut sets = String::new();
        let mut declarations = String::new();
        for group in 1..=width / MEMBERS {
            write!(sets, r#"<DataSet name="Signals{group}">"#)?;
            let mut points = Vec::with_capacity(MEMBERS);
            for member in 0..MEMBERS {
                let index = (group - 1) * MEMBERS + member;
                let block = format!("Block{}", index / 4 + 1);
                let signal = format!("s{}", index % 4 + 1);
                write!(
                    sets,
                    r#"<FCDA ldInst="LD0" prefix="" lnClass="GGIO" lnInst="1" doName="{block}" daName="{signal}" fc="MX"/>"#
                )?;
                let target = |leaf: &str| {
                    json!({
                        "domain":domain, "logical_node":"GGIO1",
                        "path":[
                            {"name":block,"indices":[]},
                            {"name":signal,"indices":[]},
                            {"name":leaf,"indices":[]}
                        ]
                    })
                };
                directions.push(json!({
                    "name":format!("Measurement_{lane}_{index}"),
                    "key":format!("p_{lane}_{index}"), "type":1, "unit":null,
                    "purpose":{"kind":"read","value":target("v"),"quality":target("q"),"source_time":target("t")}
                }));
                points.push(json!({
                    "point_index":index, "value_member":member,
                    "quality_member":member, "time_member":member
                }));
            }
            sets.push_str("</DataSet>");
            reports.push(json!({
                "domain":domain,"logical_node":"LLN0","report_name":format!("Events{group}"),
                "report_id":format!("Report{group}"),"reservation":{"kind":"ur_unreserved"},"points":points
            }));
            write!(
                declarations,
                concat!(
                    r#"<ReportControl name="Events{0}" indexed="false" datSet="Signals{0}" rptID="Report{0}" confRev="1" bufTime="0" intgPd="0">"#,
                    r#"<TrgOps dchg="true" qchg="true" gi="true"/>"#,
                    r#"<OptFields seqNum="true" timeStamp="true" reasonCode="true" dataSet="true" dataRef="true" configRef="true"/>"#,
                    r#"<RptEnabled max="1"/></ReportControl>"#
                ),
                group
            )?;
        }
        let scl = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<SCL xmlns="http://www.iec.ch/61850/2003/SCL" version="2007" revision="B" release="4">
<Header id="urcb-bench-{lane}" nameStructure="IEDName"/>
<Communication><SubNetwork name="Station" type="8-MMS">
<ConnectedAP iedName="Bench{lane}" apName="Main"><Address><P type="IP">127.0.0.1</P></Address></ConnectedAP>
</SubNetwork></Communication>
<IED name="Bench{lane}" manufacturer="Lab" configVersion="1"><AccessPoint name="Main"><Server><Authentication/>
<LDevice inst="LD0" ldName="{domain}"><LN0 lnClass="LLN0" inst="" lnType="ZeroType">{sets}{declarations}</LN0>
<LN lnClass="GGIO" inst="1" lnType="Objects"/></LDevice></Server></AccessPoint></IED>
<DataTypeTemplates><LNodeType id="ZeroType" lnClass="LLN0"><DO name="Mod" type="ModeType"/></LNodeType>
<LNodeType id="Objects" lnClass="GGIO">{objects}</LNodeType>
<DOType id="ModeType" cdc="ENS"><DA name="stVal" fc="ST" bType="Enum" type="ModeValues"><Val>on</Val></DA></DOType>
<DOType id="Box" cdc="MV">
<DA name="s1" fc="MX" bType="Struct" type="Reading" dchg="true"/>
<DA name="s2" fc="MX" bType="Struct" type="Reading" dchg="true"/>
<DA name="s3" fc="MX" bType="Struct" type="Reading" dchg="true"/>
<DA name="s4" fc="MX" bType="Struct" type="Reading" dchg="true"/>
</DOType>
<DAType id="Reading"><BDA name="v" bType="INT32"/><BDA name="q" bType="Quality"/><BDA name="t" bType="Timestamp"/></DAType>
<EnumType id="ModeValues"><EnumVal ord="1">on</EnumVal><EnumVal ord="2">blocked</EnumVal></EnumType>
</DataTypeTemplates></SCL>"#
        );
        let mapping =
            json!({"server":0,"access_point":"Main","points":directions,"reports":reports});
        Ok(Self { scl, mapping })
    }
}

pub(super) async fn stage(
    host: &Host,
    driver: i32,
    lane: usize,
    width: usize,
    port: u16,
) -> AnyhowResult<Staged> {
    let domain = format!("Bench{lane}LD0");
    let project = Project::assemble(lane, width, &domain)?;
    let digest = hex::encode(Sha256::digest(project.scl.as_bytes()));
    let (kind, body) = multipart("events.scd", project.scl.as_bytes());
    let request = host
        .auth(
            host.web
                .post(format!("{}/api/engineering/iec61850/assets", host.origin)),
        )
        .header(CONTENT_TYPE, kind)
        .body(body);
    let (status, upload) =
        json_response(request.send().await.map_err(|e| e.without_url())?).await?;
    ensure!(
        matches!(status, 200 | 201) && upload["code"] == 0 && upload["data"]["digest"] == digest,
        "SCL source identity refused on lane {lane}, HTTP {status}"
    );
    let opened = post(
        host,
        DRAFTS,
        json!({"protocol":"iec61850","request_id":Uuid::new_v4(),"devices":[]}),
    )
    .await?;
    let draft = identity(&opened, "draft_id")?;
    let input = json!({
        "acquisition":{
            "protocol":"mms",
            "contract":{"substitution":[],"manufacturer":null,"model":null,"firmware":null,"domains":[domain],"documents":[],"parts":[]},
            "mapping":project.mapping
        },
        "target":{"kind":"create"},
        "channel":{
            "name":format!("MMS_{lane}"),"driver_id":driver,"status":0,"period":null,"report_type":0,
            "connection_policy":{"connect_timeout_ms":"10000","read_timeout_ms":"5000","write_timeout_ms":"5000"},
            "connection_config":{
                "protocol":"mms","transport":{"kind":"tcp","host":"127.0.0.1","port":port},
                "association":{"callingTransport":"0001","calledTransport":"0001","callingSession":"0001",
                    "calledSession":"0001","callingPresentation":"00000001","calledPresentation":"00000001"}
            }
        }
    });
    let mapped = post(
        host,
        &format!("/api/engineering/iec61850/assets/{digest}/drafts/{draft}/revisions/1"),
        input,
    )
    .await?;
    ensure!(
        mapped["mapping"]["acquisition"]["reports"]
            .as_array()
            .is_some_and(|r| r.len() == width / MEMBERS),
        "Wrong RCB membership"
    );
    Ok(Staged {
        root: format!("{DRAFTS}/{draft}"),
        revision: 2,
        devices: 1,
        origin: json!({"asset":digest,"scl_bytes":project.scl.len(),"report_sources":width/MEMBERS}),
    })
}
