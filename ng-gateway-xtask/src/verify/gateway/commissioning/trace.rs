//! Checked reader for the isolated host's snapshot-commit trace.
//! No native or product model participates in decoding test observations.

use anyhow::{ensure, Context, Error as AnyhowError, Result as AnyhowResult};

pub(super) struct Trace<'a> {
    remaining: &'a [u8],
    max_frame: usize,
}

pub(super) struct Commit<'a> {
    pub channel: i32,
    pub generation: u64,
    pub version: u64,
    pub start: u64,
    pub committed: u64,
    pub samples: &'a [[u8; 16]],
}

pub(super) struct Observation {
    pub device: i32,
    pub point: i32,
    pub value: u32,
    /// Scalar kind, source quality, current observation and test flag.
    pub attributes: [u8; 4],
}

impl TryFrom<&[u8; 16]> for Observation {
    type Error = AnyhowError;
    fn try_from(raw: &[u8; 16]) -> AnyhowResult<Self> {
        Ok(Self {
            device: i32::from_le_bytes(raw[..4].try_into()?),
            point: i32::from_le_bytes(raw[4..8].try_into()?),
            value: u32::from_le_bytes(raw[8..12].try_into()?),
            attributes: raw[12..].try_into()?,
        })
    }
}

impl<'a> Trace<'a> {
    pub fn new(file: &'a [u8], max_frame: usize) -> AnyhowResult<Self> {
        let remaining = file
            .strip_prefix(b"NGCOM001")
            .context("Missing commissioning trace")?;
        ensure!(
            !remaining.is_empty() && max_frame > 0,
            "Empty observation trace"
        );
        Ok(Self {
            remaining,
            max_frame,
        })
    }

    pub fn read(&mut self) -> AnyhowResult<Option<Commit<'a>>> {
        if self.remaining.is_empty() {
            return Ok(None);
        }
        let (frame, rest) = self
            .remaining
            .split_first_chunk::<40>()
            .context("Short commit header")?;
        let count = usize::try_from(u32::from_le_bytes(frame[..4].try_into()?))?;
        let channel = i32::from_le_bytes(frame[4..8].try_into()?);
        let generation = u64::from_le_bytes(frame[8..16].try_into()?);
        let version = u64::from_le_bytes(frame[16..24].try_into()?);
        let start = u64::from_le_bytes(frame[24..32].try_into()?);
        let committed = u64::from_le_bytes(frame[32..40].try_into()?);
        ensure!(
            count > 0 && count <= self.max_frame && start <= committed && generation > 0,
            "Invalid commit frame"
        );
        let bytes = count.checked_mul(16).context("Frame overflow")?;
        let (raw, tail) = rest
            .split_at_checked(bytes)
            .context("Missing terminal sample")?;
        let (samples, padding) = raw.as_chunks::<16>();
        ensure!(
            padding.is_empty() && samples.len() == count,
            "Invalid commit size"
        );
        self.remaining = tail;
        Ok(Some(Commit {
            channel,
            generation,
            version,
            start,
            committed,
            samples,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn absent_and_partial_tail_cannot_shrink_the_observation_population() -> AnyhowResult<()> {
        let mut bytes = b"NGCOM001".to_vec();
        assert!(Trace::new(&bytes, 1).is_err());
        bytes.extend(1_u32.to_le_bytes());
        bytes.extend(13_i32.to_le_bytes());
        for value in [7_u64, 113, 510, 700] {
            bytes.extend(value.to_le_bytes());
        }
        for value in [2_u32, 4, 17] {
            bytes.extend(value.to_le_bytes());
        }
        bytes.extend([5, 1, 1, 0]);
        let mut trace = Trace::new(&bytes, 1)?;
        let frame = trace.read()?.context("missing complete frame")?;
        assert_eq!(
            (frame.channel, frame.start, frame.committed),
            (13, 510, 700)
        );
        assert_eq!(Observation::try_from(&frame.samples[0])?.value, 17);
        assert!(trace.read()?.is_none());
        for n in 9..bytes.len() {
            assert!(Trace::new(&bytes[..n], 1)?.read().is_err());
        }
        bytes.extend([1, 0, 0]);
        let mut bad = Trace::new(&bytes, 1)?;
        assert!(bad.read()?.is_some());
        assert!(bad.read().is_err());
        Ok(())
    }
}
