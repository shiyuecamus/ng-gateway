//! Drive the independent relay over loopback without a gateway installation.
//! The real Core / Mosquitto pairing uses the same relay as a separate process.
#[path = "../../../src/mqtt/frame.rs"]
mod frame;

use self::frame::Packet;
use super::Relay;
use anyhow::{ensure, Context, Result as AnyhowResult};
use bytes::Bytes;
use mqtt_proto::{
    v3::{Connect, Packet as Message, Publish},
    Pid, QosPid,
};
use serde_json::{json, Value};
use std::{
    env,
    fs::{self, File},
    io::Write,
    net::Ipv4Addr,
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    net::{TcpListener, TcpStream},
    time::{sleep, timeout},
};

async fn receive(socket: &mut TcpStream) -> AnyhowResult<Packet> {
    Packet::read(socket).await?.context("Missing MQTT packet")
}

struct Session {
    client: TcpStream,
    broker: TcpStream,
}

impl Session {
    async fn open(listener: &TcpListener, port: u16, resumed: bool) -> AnyhowResult<Self> {
        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
        let mut connect = Connect::new("meter-session".into(), 30);
        connect.clean_session = false;
        client
            .write_all(Message::Connect(connect).encode()?.as_ref())
            .await?;
        let (mut broker, _) = listener.accept().await?;
        receive(&mut broker)
            .await?
            .require_client("meter-session")?;
        let connack = [0x20, 2, u8::from(resumed), 0];
        broker.write_all(&connack).await?;
        assert_eq!(receive(&mut client).await?.original, connack);
        Ok(Self { client, broker })
    }

    async fn publish(
        &mut self,
        id: u8,
        sample: Option<(u64, &str)>,
        dup: bool,
    ) -> AnyhowResult<()> {
        let (topic, body) = match sample {
            None => (
                "v1/gateway/connect",
                json!({"device":"v3-meter-01","type":"smart-meter"}),
            ),
            Some((ts, value)) => (
                "v1/gateway/telemetry",
                json!({"v3-meter-01":[{
                    "ts":ts,"values":{"active_power":{"pointId":501,"pointKey":"active_power",
                        "value":value,"valueType":7,"freshness":"current"}}
                }]}),
            ),
        };
        let mut publish = Publish::new(
            QosPid::Level1(Pid::try_from(u16::from(id))?),
            topic.try_into()?,
            Bytes::from(serde_json::to_vec(&body)?),
        );
        publish.dup = dup;
        let sent = Message::Publish(publish).encode()?;
        self.client.write_all(sent.as_ref()).await?;
        assert_eq!(
            receive(&mut self.broker).await?.original.as_slice(),
            sent.as_ref()
        );
        Ok(())
    }

    async fn acknowledge(&mut self, id: u8) -> AnyhowResult<()> {
        self.broker.write_all(&[0x40, 2, 0, id]).await?;
        Ok(())
    }

    async fn expect_ack(&mut self, id: u8) -> AnyhowResult<()> {
        assert_eq!(receive(&mut self.client).await?.ack()?, Some(u16::from(id)));
        Ok(())
    }

    // A separate publication must be processed before the last receipt can arrive.
    async fn cross(&mut self, listener: &TcpListener) -> AnyhowResult<()> {
        let (mut sender, _) = listener.accept().await?;
        assert_eq!(receive(&mut sender).await?.original[0], 0x10);
        sender.write_all(&[0x20, 2, 0, 0]).await?;
        let downlink = receive(&mut sender).await?;
        let (id, _) = downlink.publish()?.context("Missing downlink")?;
        let [high, low] = id.to_be_bytes();
        sender.write_all(&[0x40, 2, high, low]).await?;
        downlink.write(&mut self.broker).await?;
        assert_eq!(receive(&mut self.client).await?.original, downlink.original);
        self.client.write_all(&[0x40, 2, high, low]).await?;
        assert_eq!(receive(&mut self.broker).await?.ack()?, Some(id));
        Ok(())
    }
}

async fn release(dir: &Path, seen: &str, id: u8, signal: &str, data: &[u8]) -> AnyhowResult<()> {
    let marker = dir.join(seen);
    while !marker.try_exists()? {
        sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(fs::read(marker)?, [0, id]);
    fs::write(dir.join(signal), data)?;
    Ok(())
}

async fn exchange(replay_id: u8) -> AnyhowResult<()> {
    let tmp = tempfile::tempdir()?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    let port = listener.local_addr()?.port();
    let output = tmp.path().join("observer.log");
    let log = File::create_new(&output)?;
    let program = env::var_os("CARGO_BIN_EXE_ng-gateway-verification-peer").context("No relay")?;
    let mut relay = Relay(
        Command::new(program)
            .arg("replay-puback")
            .current_dir(tmp.path())
            .env_clear()
            .env("TMPDIR", tmp.path())
            .stdin(Stdio::piped())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()?,
    );
    relay
        .0
        .stdin
        .take()
        .context("No control pipe")?
        .write_all(&serde_json::to_vec(&json!({"broker_port":port}))?)?;
    let ready: Value = loop {
        let raw = fs::read_to_string(&output)?;
        if let Some((first, _)) = raw.split_once('\n') {
            break serde_json::from_str(first.strip_prefix("MQTT_READY\t").context("Not ready")?)?;
        }
        ensure!(
            relay.0.try_wait()?.is_none(),
            "Relay exited before announcing its port"
        );
        sleep(Duration::from_millis(5)).await;
    };
    let ingress = serde_json::from_value(ready["port"].clone())?;
    assert_eq!(ready["pid"], relay.0.id());
    assert_eq!(ready["broker"], port);
    let dir = Path::new(ready["directory"].as_str().context("No marker owner")?);
    assert_eq!(dir.parent(), Some(tmp.path().canonicalize()?.as_path()));
    let mut first = Session::open(&listener, ingress, false).await?;
    first.publish(1, None, false).await?;
    first.acknowledge(1).await?;
    first.expect_ack(1).await?;
    first
        .publish(2, Some((1_700_000_010_000, "42195")), false)
        .await?;
    first.acknowledge(2).await?;
    release(dir, "seen-1", 2, "release-1", b"release-1\n").await?;
    first.expect_ack(2).await?;
    let lost = Some((1_700_000_020_000, "99001"));
    first.publish(3, lost, false).await?;
    first.acknowledge(3).await?;
    release(dir, "seen-2", 3, "release-2.disconnect", &[0, 3]).await?;
    assert!(Packet::read(&mut first.client).await?.is_none());
    drop(first);

    let mut next = Session::open(&listener, ingress, true).await?;
    next.publish(replay_id, lost, true).await?;
    if replay_id == 3 {
        next.acknowledge(3).await?;
        next.publish(4, None, false).await?;
        next.acknowledge(4).await?;
        next.expect_ack(4).await?;
        next.publish(5, Some((1_700_000_030_000, "99002")), false)
            .await?;
        next.acknowledge(5).await?;
        release(dir, "seen-3", 5, "release-2", b"release-2\n").await?;
        next.expect_ack(3).await?;
        next.cross(&listener).await?;
        release(dir, "seen-2.acknowledged", 3, "release-3", b"release-3\n").await?;
        next.expect_ack(5).await?;
    }
    drop(next);
    let status = loop {
        if let Some(status) = relay.0.try_wait()? {
            break status;
        }
        sleep(Duration::from_millis(5)).await;
    };
    let result = fs::read_to_string(output)?;
    if replay_id == 3 {
        ensure!(status.success(), "{result}");
        let observed: Vec<_> = result
            .lines()
            .filter_map(|line| line.strip_prefix("MQTT\t"))
            .collect();
        assert_eq!(observed.len(), 6);
        assert_eq!(
            observed[2].strip_prefix("Lost\t"),
            observed[3].strip_prefix("Replay\t")
        );
        assert!(observed[2].starts_with("Lost\t3\t"));
    } else {
        ensure!(
            !status.success() && result.contains("Changed replay packet"),
            "{result}"
        );
        assert!(!result.contains("MQTT\t"));
    }
    assert!(!dir.try_exists()?);
    tmp.close()?;
    Ok(())
}

#[tokio::test]
async fn persistent_replay_keeps_the_original_puback() -> AnyhowResult<()> {
    timeout(Duration::from_secs(15), async {
        exchange(3).await?;
        exchange(7).await
    })
    .await?
}
