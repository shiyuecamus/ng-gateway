//! Obtain independent coordinates only from the stopped verification installation.
use super::{read_only, FileId, Installation};
use anyhow::{ensure, Context, Result as AnyhowResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{BufWriter, Write},
};

/// Closed family for the two independently generated event directories.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Protocol {
    Opcua,
    Iec61850,
}

impl Installation {
    /// Require the original name, protocol address, quality/time axes and actual
    /// endpoint, not just the count or order of spontaneously observed points.
    pub(crate) fn event_coordinates(
        &self,
        protocol: Protocol,
        channels: &[(i32, u16)],
        width: usize,
    ) -> AnyhowResult<()> {
        let db = read_only(
            &self.file,
            FileId {
                device: self.id.device,
                inode: self.id.inode,
            },
        )?;
        let integrity: String = db.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
        let orphans: i64 =
            db.query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |row| {
                row.get(0)
            })?;
        let controls: i64 = db.query_row("SELECT count(*) FROM control_operation", [], |row| {
            row.get(0)
        })?;
        ensure!(
            integrity == "ok" && orphans == 0 && controls == 0,
            "Invalid event installation"
        );
        let identity = channels
            .iter()
            .enumerate()
            .map(|(lane, &(channel, port))| (channel, (lane, port)))
            .collect::<HashMap<_, _>>();
        ensure!(
            identity.len() == channels.len(),
            "Duplicate installed station"
        );
        let mut file = BufWriter::new(File::create_new("event-points.tsv")?);
        let mut statement=db.prepare(r#"
            SELECT p.id,p.device_id,c.id,c.name,d.device_name,p.key,p.data_type,p.access_mode,
                   p.driver_config,c.driver_config ->> '$.transport.port',c.driver_config ->> '$.url'
              FROM point AS p
              JOIN device AS d ON d.id=p.device_id
              JOIN channel AS c ON c.id=d.channel_id
             WHERE c.status=0 AND d.status=0
             ORDER BY p.id LIMIT 100001
        "#)?;
        let mut rows = statement.query([])?;
        let total = channels.len() * width;
        let mut keys = HashSet::with_capacity(total);
        while let Some(row) = rows.next()? {
            let point: i32 = row.get(0)?;
            let device: i32 = row.get(1)?;
            let channel: i32 = row.get(2)?;
            let name: String = row.get(3)?;
            let station: String = row.get(4)?;
            let key: String = row.get(5)?;
            let &(lane, port) = identity.get(&channel).context("Foreign channel")?;
            let offset: usize = key
                .strip_prefix(&format!("p_{lane}_"))
                .context("Incorrect logical address")?
                .parse()?;
            ensure!(
                point > 0
                    && device > 0
                    && offset < width
                    && keys.insert((lane, offset))
                    && key == format!("p_{lane}_{offset}")
                    && row.get::<_, i32>(6)? == 5
                    && row.get::<_, i32>(7)? == 0,
                "Wrong event point identity"
            );
            let payload: String = row.get(8)?;
            let address: Value = serde_json::from_str(&payload)?;
            match protocol {
                Protocol::Opcua => {
                    let endpoint: String = row.get(10)?;
                    ensure!(
                        name == format!("UA_{lane}")
                            && station == format!("Source_{lane}_{}", offset / 1000)
                            && address["nodeId"]
                                == format!("nsu=urn:ng:changes;i={}", 1001 + offset)
                            && endpoint == format!("opc.tcp://127.0.0.1:{port}/"),
                        "Incorrect OPC UA node or endpoint"
                    );
                }
                Protocol::Iec61850 => {
                    let path = &address["configuration"];
                    let signal = format!("s{}", offset % 4 + 1);
                    ensure!(
                        name == format!("MMS_{lane}")
                            && station == format!("Bench{lane}LD0")
                            && row.get::<_, u16>(9)? == port
                            && address["kind"] == "read"
                            && path["objectReference"]
                                == format!("{station}/GGIO1.Block{}", offset / 4 + 1)
                            && path["functionalConstraint"] == "MX"
                            && path["valuePath"] == json!([signal, "v"])
                            && path["qualityPath"] == json!([signal, "q"])
                            && path["timePath"] == json!([signal, "t"]),
                        "Incorrect MMS projection or endpoint"
                    );
                }
            }
            writeln!(file, "{lane}\t{offset}\t{channel}\t{device}\t{point}")?;
        }
        ensure!(keys.len() == total, "Incomplete installed event grid");
        file.flush()?;
        Ok(())
    }
}
