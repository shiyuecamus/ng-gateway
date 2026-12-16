//! Decode a single MQTT 3.1.1 frame without changing or reconstructing its wire representation.
use anyhow::{ensure, Context, Result as AnyhowResult};
use mqtt_proto::{
    total_len,
    v3::{Connect, Header, Packet as Decoded, PacketType, Publish},
    Protocol, QosPid,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const MAX_BODY: usize = 1024 * 1024;
const MAX_HEADER: usize = 5;

pub(super) struct Packet {
    header: Header,
    pub(super) original: Vec<u8>,
}

impl Packet {
    /// A boundary EOF is normal. A truncated header or body always fails the connection.
    pub(super) async fn read(reader: &mut (impl AsyncRead + Unpin)) -> AnyhowResult<Option<Self>> {
        let mut prefix = [0; MAX_HEADER];
        if reader.read(&mut prefix[..1]).await? == 0 {
            return Ok(None);
        }
        for used in 2..=MAX_HEADER {
            prefix[used - 1] = reader.read_u8().await?;
            let header = match Header::decode(&prefix[..used]) {
                Err(error) if error.is_eof() => continue,
                result => result.context("Invalid MQTT header")?,
            };
            let remaining = usize::try_from(header.remaining_len)?;
            let size = total_len(remaining)?;
            ensure!(
                remaining <= MAX_BODY && size == used + remaining,
                "Oversized or noncanonical MQTT packet"
            );
            let mut original = vec![0; size];
            original[..used].copy_from_slice(&prefix[..used]);
            reader.read_exact(&mut original[used..]).await?;
            return Ok(Some(Self { header, original }));
        }
        anyhow::bail!("Incomplete MQTT Remaining Length")
    }

    pub(super) async fn write(&self, writer: &mut (impl AsyncWrite + Unpin)) -> AnyhowResult<()> {
        writer.write_all(&self.original).await?;
        Ok(())
    }

    pub(super) fn require_client(&self, expected: &str) -> AnyhowResult<()> {
        ensure!(
            self.header.typ == PacketType::Connect,
            "First observation must be CONNECT"
        );
        let mut offset = self.original.len() - usize::try_from(self.header.remaining_len)?;
        let connect = Connect::decode(&self.original, &mut offset)?;
        ensure!(
            connect.protocol == Protocol::V311
                && connect.client_id.as_ref() == expected
                && offset == self.original.len(),
            "Different MQTT client or version"
        );
        Ok(())
    }

    pub(super) fn publish(&self) -> AnyhowResult<Option<(u16, Publish)>> {
        if self.header.typ != PacketType::Publish {
            return Ok(None);
        }
        let mut offset = self.original.len() - usize::try_from(self.header.remaining_len)?;
        let publish = Publish::decode(&self.original, &mut offset, self.header)?;
        ensure!(
            offset == self.original.len() && !publish.topic_name.is_empty(),
            "Incomplete MQTT publication"
        );
        if let QosPid::Level1(id) = publish.qos_pid {
            Ok(Some((id.value(), publish)))
        } else {
            ensure!(
                !publish.topic_name.ends_with("/telemetry"),
                "Unacknowledged MQTT telemetry"
            );
            Ok(None)
        }
    }

    pub(super) fn ack(&self) -> AnyhowResult<Option<u16>> {
        if self.header.typ != PacketType::Puback {
            return Ok(None);
        }
        ensure!(
            self.header.remaining_len == 2,
            "Invalid MQTT 3.1.1 PUBACK size"
        );
        let Some(Decoded::Puback(id)) = Decoded::decode(&self.original)? else {
            anyhow::bail!("Incomplete MQTT 3.1.1 PUBACK");
        };
        Ok(Some(id.value()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn observer_accepts_exactly_one_complete_mqtt_frame_at_a_time() -> AnyhowResult<()> {
        let mut bytes: &[u8] = b"\x32\x07\x00\x01a\x00\x01{}\x40\x02\x00\x01";
        let first = Packet::read(&mut bytes).await?.context("No PUBLISH")?;
        ensure!(first.publish()?.is_some(), "No QoS1 publication");
        let next = Packet::read(&mut bytes)
            .await?
            .context("No following ACK")?;
        ensure!(
            next.ack()? == Some(1)
                && next.publish()?.is_none()
                && Packet::read(&mut bytes).await?.is_none(),
            "Changed frame boundary"
        );
        for invalid in [
            b"\x40\x02\x00\x00".as_slice(),
            b"\x41\x02\x00\x01",
            b"\x40\x03\x00\x01\x00",
            b"\x40\x01\x00",
        ] {
            let mut raw = invalid;
            if let Ok(Some(frame)) = Packet::read(&mut raw).await {
                ensure!(
                    frame.ack().is_err(),
                    "Accepted invalid PUBACK {invalid:02x?}"
                );
            }
        }
        for invalid in [
            b"\x32\x04\x00\x00\x00\x01".as_slice(),
            b"\x32\x05\x00\x01#\x00\x01".as_slice(),
            b"\x32\x05\x00\x01+\x00\x01",
            b"\x32\x05\x00\x01\xff\x00\x01",
            b"\x32\x05\x00\x01a\x00\x00",
            b"\x32\x04\x00\x01a\x00",
            b"\x32\x85\x00\x00\x01a\x00\x01",
            b"\x32\x80\x80\x80\x01",
            b"\x32\x80\x80\x80\x80",
            b"\x32\x80",
            b"\x32\x05\x00\x01a\x00",
        ] {
            let mut raw = invalid;
            if let Ok(Some(frame)) = Packet::read(&mut raw).await {
                ensure!(
                    frame.publish().is_err(),
                    "Accepted invalid MQTT evidence {invalid:02x?}"
                );
            }
        }
        Ok(())
    }
}
