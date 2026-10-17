//! Complete native Multiple Service Packet framing and response boundaries.
use super::invalid;
use crate::error::Result;

pub(super) const HEADER_BYTES: usize = 8;
pub(super) const RESPONSE_HEADER_BYTES: usize = 6;
pub(super) const OFFSET_BYTES: usize = 2;

pub(crate) fn encode<'a, I>(requests: I, limit: usize) -> Result<Vec<u8>>
where
    I: ExactSizeIterator<Item = &'a [u8]> + Clone,
{
    let count = u16::try_from(requests.len()).map_err(|_| invalid("too many embedded services"))?;
    if count == 0 {
        return Err(invalid("empty Multiple Service Packet"));
    }
    let table = 2 + requests.len() * OFFSET_BYTES;
    let size = requests
        .clone()
        .try_fold(6 + table, |size, request| size.checked_add(request.len()))
        .ok_or_else(|| invalid("MSP size overflow"))?;
    if size > limit || size > usize::from(u16::MAX) - 16 {
        return Err(invalid("MSP exceeds original request byte capacity"));
    }
    let mut packet = Vec::with_capacity(size);
    packet.extend_from_slice(&[0x0A, 2, 0x20, 2, 0x24, 1]);
    packet.extend_from_slice(&count.to_le_bytes());
    let mut offset = table;
    for request in requests.clone() {
        packet.extend_from_slice(&(offset as u16).to_le_bytes());
        offset += request.len();
    }
    for request in requests {
        packet.extend_from_slice(request);
    }
    Ok(packet)
}

pub(crate) fn replies(data: &[u8], count: usize) -> Result<Vec<&[u8]>> {
    if data.len() < 6 || data[0] != 0x8A || data[1] != 0 || !matches!(data[2], 0 | 0x1E) {
        return Err(invalid("invalid MSP response header"));
    }
    let base = 4 + usize::from(data[3]) * 2;
    let bytes = data
        .get(base..base + 2)
        .ok_or_else(|| invalid("truncated MSP count"))?;
    if usize::from(u16::from_le_bytes([bytes[0], bytes[1]])) != count || count == 0 {
        return Err(invalid("MSP response count differs from request"));
    }
    let table_end = base + 2 + count * 2;
    let table = data
        .get(base + 2..table_end)
        .ok_or_else(|| invalid("truncated MSP offsets"))?;
    let mut starts = Vec::with_capacity(count + 1);
    for offset in table.chunks_exact(2) {
        let start = base + usize::from(u16::from_le_bytes([offset[0], offset[1]]));
        if start < table_end
            || start >= data.len()
            || starts.last().is_some_and(|previous| *previous >= start)
        {
            return Err(invalid("invalid MSP service boundaries"));
        }
        starts.push(start);
    }
    if starts[0] != table_end {
        return Err(invalid("unclaimed MSP prefix"));
    }
    starts.push(data.len());
    Ok(starts
        .windows(2)
        .map(|window| &data[window[0]..window[1]])
        .collect())
}
