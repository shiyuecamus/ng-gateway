//! Bounded native batch planning with original positional response ownership.

use crate::{
    command::{self, validate_bits, Access, Batch, LongTimer},
    device::{Address, Addressing, Device, Unit},
    error::Error,
    frame::{Format, Status},
    random::{
        BitWrite, BitWriteItem, Item, Read as RandomRead, Width, Write as RandomWrite, WriteItem,
    },
};
use bytes::{Bytes, BytesMut};
use std::{cmp, mem};

/// Explicit operation and frame resource bounds supplied by the adapter.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// Original frame family.
    pub format: Format,
    /// Original device schema.
    pub addressing: Addressing,
    /// Full frame byte bound including native headers.
    pub frame_bytes: usize,
    /// Native WORD count cap for one batch.
    pub batch_words: u16,
    /// Native BIT count cap for one batch.
    pub batch_bits: u16,
    /// Maximum random WORD/DWORD observations in one native request.
    pub random_read_items: usize,
    /// Vendor weighted random-write budget: 12 per WORD and 14 per DWORD.
    pub random_write_weight: usize,
    /// Maximum random BIT accesses in one native request.
    pub random_bit_items: usize,
    /// Maximum source items in one operation.
    pub items: usize,
    /// Maximum retained native response bytes for the complete plan.
    pub retained_bytes: usize,
    /// Maximum planned frames/projection metadata.
    pub frames: usize,
}

impl Limits {
    /// Reject unusable bounds before planning or retaining source items.
    pub fn validate(self) -> Result<(), Error> {
        if self.frame_bytes < 32
            || self.frame_bytes > usize::from(u16::MAX)
            || self.batch_words == 0
            || self.batch_bits == 0
            || self.items == 0
            || self.retained_bytes == 0
            || self.frames == 0
        {
            return Err(Error::Field {
                field: "planner limits",
                value: 0,
            });
        }
        if (self.format == Format::OneE) != (self.addressing == Addressing::Legacy) {
            return Err(Error::Unsupported {
                feature: "planner frame/schema profile",
            });
        }
        Ok(())
    }
}

/// Native scalar memory observation; gateway types and database identifiers stay outside.
#[derive(Debug, Clone, Copy)]
pub struct ReadSpec {
    /// Exact native logical address.
    pub address: Address,
    /// Complete value bytes. A bit observation has one byte after native projection.
    pub value_bytes: u16,
}

/// One actual native transaction described by the plan.
#[derive(Debug, Clone)]
pub enum ReadFrame {
    /// Exact batch command and its successful native data footprint.
    Batch(Batch),
    /// An explicit random DWORD service, used for LZ and other service-specific devices.
    Random(RandomRead),
}

impl ReadFrame {
    /// Successful retained native response bytes, before per-item projection.
    pub fn payload_bytes(&self) -> usize {
        match self {
            Self::Batch(batch) => batch.payload_bytes(),
            Self::Random(read) => read.payload_bytes(),
        }
    }
}

/// Native frame result distinguishes a peer status from failure to obtain any reply.
#[derive(Debug, Clone)]
pub enum ReadReply {
    /// Complete successfully qualified native response payload.
    Data(Bytes),
    /// Original peer end/abnormal code.
    Rejected(Status),
    /// No complete qualified response for this exact original frame.
    Unavailable,
}

/// Exact native status or local inability to form a complete observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadStatus {
    /// Complete original native bytes passed projection validation.
    Success,
    /// Exact original peer response, including a legacy abnormal code.
    Rejected(Status),
    /// The original transaction did not obtain a complete response.
    Unavailable,
    /// Complete bytes could not satisfy their original native footprint.
    Invalid,
}

/// One result remains aligned with every original input position.
#[derive(Debug, Clone)]
pub struct ReadResult {
    /// Exact native/local outcome.
    pub status: ReadStatus,
    /// Present only for a complete accepted original observation.
    pub value: Option<Bytes>,
}

/// Native projection of one original item within its actual frame data.
#[derive(Debug, Clone, Copy)]
enum Projection {
    Bytes { offset: usize, length: usize },
    Bit { point: usize },
    WordBit { offset: usize, bit: u8 },
    LongTimerValue { offset: usize },
    LongTimerBit { offset: usize, bit: u8 },
}

/// Original positional mapping; no externally supplied sparse index can drive allocation.
#[derive(Debug, Clone, Copy)]
struct Mapping {
    frame: usize,
    projection: Projection,
}

/// Canonical bounded read plan that owns actual transaction shapes and all projections.
#[derive(Debug, Clone)]
pub struct ReadPlan {
    /// Complete native request frames, in deterministic wire order.
    frames: Vec<ReadFrame>,
    mappings: Vec<Mapping>,
}

impl ReadPlan {
    /// Borrow qualified frames without allowing mutation of their positional mapping.
    pub fn frames(&self) -> &[ReadFrame] {
        &self.frames
    }

    /// Retain each observation's actual frame provenance for adapter-owned reception metadata.
    pub fn frame_indices(&self) -> impl Iterator<Item = usize> + '_ {
        self.mappings.iter().map(|mapping| mapping.frame)
    }

    /// Upper bound while sorting native requests and growing random-address vectors.
    /// A random vector may replace four slots with eight while its source remains live.
    pub fn working_heap_bound(count: usize, limits: Limits) -> Option<usize> {
        let per_input = mem::size_of::<(usize, ReadSpec, Option<Batch>, Projection)>()
            + mem::size_of::<Mapping>()
            + 7 * mem::size_of::<Address>();
        count.checked_mul(per_input)?.checked_add(
            count
                .min(limits.frames)
                .checked_mul(mem::size_of::<ReadFrame>())?,
        )
    }

    /// Physical capacities still referenced after all sorting work has retired.
    pub fn retained_heap_bytes(&self) -> usize {
        let mut bytes = self.frames.capacity() * mem::size_of::<ReadFrame>()
            + self.mappings.capacity() * mem::size_of::<Mapping>();
        for frame in &self.frames {
            if let ReadFrame::Random(read) = frame {
                bytes += (read.words.capacity() + read.double_words.capacity())
                    * mem::size_of::<Address>();
            }
        }
        bytes
    }

    /// Plan validated source items, coalescing only truly adjacent compatible native ranges.
    pub fn new(limits: Limits, specs: &[ReadSpec]) -> Result<Self, Error> {
        limits.validate()?;
        if specs.len() > limits.items {
            return Err(Error::Capacity {
                resource: "read source items",
                limit: limits.items,
            });
        }
        let mut frames = Vec::with_capacity(specs.len().min(limits.frames));
        let mut mappings = vec![
            Mapping {
                frame: 0,
                projection: Projection::Bytes {
                    offset: 0,
                    length: 0
                }
            };
            specs.len()
        ];
        let mut order = Vec::with_capacity(specs.len());
        for (index, &spec) in specs.iter().enumerate() {
            let (batch, projection) = spec.batch(limits)?;
            order.push((index, spec, batch, projection));
        }
        order.sort_unstable_by_key(|(index, spec, batch, _)| {
            let address = batch.map_or(spec.address, |batch| batch.address);
            (
                address.device,
                address.head,
                cmp::Reverse(batch.map_or(0, Batch::device_span)),
                *index,
            )
        });
        let mut retained = 0usize;
        for (index, spec, batch, projection) in order {
            if let Some(batch) = batch {
                let mut merged = false;
                let previous_index = frames.len().saturating_sub(1);
                if let Some(ReadFrame::Batch(previous)) = frames.last_mut() {
                    if previous.address.device == batch.address.device
                        && previous.access == batch.access
                    {
                        if let Some(offset) = previous.point_offset(batch.address.head) {
                            if offset <= u32::from(previous.points) {
                                let points = u32::from(previous.points)
                                    .max(offset + u32::from(batch.points));
                                if let Ok(points) = u16::try_from(points) {
                                    let candidate = Batch {
                                        points,
                                        ..*previous
                                    };
                                    if candidate.fits(limits)? {
                                        retained = retained
                                            .checked_add(
                                                candidate.payload_bytes()
                                                    - previous.payload_bytes(),
                                            )
                                            .filter(|bytes| *bytes <= limits.retained_bytes)
                                            .ok_or(Error::Capacity {
                                                resource: "retained read bytes",
                                                limit: limits.retained_bytes,
                                            })?;
                                        mappings[index] = Mapping {
                                            frame: previous_index,
                                            projection: projection
                                                .shift(offset as usize * 2, offset as usize),
                                        };
                                        *previous = candidate;
                                        merged = true;
                                    }
                                }
                            }
                        }
                    }
                }
                if merged {
                    continue;
                }
                if !batch.fits(limits)? {
                    return Err(Error::Capacity {
                        resource: "single native read",
                        limit: limits.frame_bytes,
                    });
                }
                retained = retained
                    .checked_add(batch.payload_bytes())
                    .filter(|bytes| *bytes <= limits.retained_bytes)
                    .ok_or(Error::Capacity {
                        resource: "retained read bytes",
                        limit: limits.retained_bytes,
                    })?;
                if frames.len() >= limits.frames {
                    return Err(Error::Capacity {
                        resource: "read frames",
                        limit: limits.frames,
                    });
                }
                mappings[index] = Mapping {
                    frame: frames.len(),
                    projection,
                };
                frames.push(ReadFrame::Batch(batch));
            } else {
                let address = spec.address.qualify(limits.addressing, 1)?;
                let read = RandomRead {
                    addressing: limits.addressing,
                    words: vec![],
                    double_words: vec![address],
                };
                read.validate(limits.random_read_items)?;
                retained = retained
                    .checked_add(4)
                    .filter(|bytes| *bytes <= limits.retained_bytes)
                    .ok_or(Error::Capacity {
                        resource: "retained read bytes",
                        limit: limits.retained_bytes,
                    })?;
                let previous_index = frames.len().saturating_sub(1);
                if let Some(ReadFrame::Random(previous)) = frames.last_mut() {
                    let count = previous.double_words.len() + 1;
                    let address_bytes = if limits.addressing == Addressing::Extended {
                        6
                    } else {
                        4
                    };
                    let prefix = if limits.format == Format::ThreeE {
                        11
                    } else {
                        15
                    };
                    if previous.words.is_empty()
                        && count <= limits.random_read_items.min(255)
                        && prefix + 6 + count * address_bytes <= limits.frame_bytes
                        && prefix + count * 4 <= limits.frame_bytes
                    {
                        mappings[index] = Mapping {
                            frame: previous_index,
                            projection: projection.shift(previous.payload_bytes(), 0),
                        };
                        previous.double_words.push(address);
                        continue;
                    }
                }
                if frames.len() >= limits.frames {
                    return Err(Error::Capacity {
                        resource: "read frames",
                        limit: limits.frames,
                    });
                }
                mappings[index] = Mapping {
                    frame: frames.len(),
                    projection,
                };
                frames.push(ReadFrame::Random(read));
            }
        }
        Ok(Self { frames, mappings })
    }

    /// Validate each actual frame once, then project one outcome per original item.
    pub fn project(&self, replies: &[ReadReply]) -> Vec<ReadResult> {
        let qualified = self
            .frames
            .iter()
            .enumerate()
            .map(|(index, frame)| match replies.get(index) {
                Some(ReadReply::Data(payload)) if payload.len() == frame.payload_bytes() => {
                    if let ReadFrame::Batch(batch) = frame {
                        if batch.access == Access::Bits
                            && validate_bits(payload, batch.points).is_err()
                        {
                            return Err(ReadStatus::Invalid);
                        }
                    }
                    Ok(payload)
                }
                Some(ReadReply::Data(_)) => Err(ReadStatus::Invalid),
                Some(ReadReply::Rejected(status)) => Err(ReadStatus::Rejected(*status)),
                Some(ReadReply::Unavailable) | None => Err(ReadStatus::Unavailable),
            })
            .collect::<Vec<_>>();
        self.mappings
            .iter()
            .map(|mapping| {
                let payload = match qualified[mapping.frame] {
                    Ok(payload) => payload,
                    Err(status) => {
                        return ReadResult {
                            status,
                            value: None,
                        }
                    }
                };
                match mapping.projection.project(payload) {
                    Ok(value) => ReadResult {
                        status: ReadStatus::Success,
                        value: Some(value),
                    },
                    Err(_) => ReadResult {
                        status: ReadStatus::Invalid,
                        value: None,
                    },
                }
            })
            .collect()
    }
}

impl ReadSpec {
    /// Resolve transfer words from actual native layouts, never from a generic device byte size.
    fn batch(self, limits: Limits) -> Result<(Option<Batch>, Projection), Error> {
        let device = self.address.device;
        let mut address = self.address;
        let mut projection = Projection::Bytes {
            offset: 0,
            length: usize::from(self.value_bytes),
        };
        let (access, points) = if let Some(bit) = address.bit {
            if self.value_bytes != 1 || device.unit() != Unit::Word {
                return Err(Error::Unsupported {
                    feature: "word-bit observation shape",
                });
            }
            address.bit = None;
            projection = Projection::WordBit { offset: 0, bit };
            (Access::Words, 1)
        } else if matches!(
            device,
            Device::Lts | Device::Ltc | Device::Lsts | Device::Lstc
        ) {
            if self.value_bytes != 1 {
                return Err(Error::Unsupported {
                    feature: "long timer contact observation shape",
                });
            }
            address.device = if matches!(device, Device::Lts | Device::Ltc) {
                Device::Ltn
            } else {
                Device::Lstn
            };
            projection = Projection::LongTimerBit {
                offset: 0,
                bit: if matches!(device, Device::Ltc | Device::Lstc) {
                    0
                } else {
                    1
                },
            };
            (Access::Words, 4)
        } else {
            match device.unit() {
                Unit::Bit => {
                    if self.value_bytes != 1 {
                        return Err(Error::Unsupported {
                            feature: "scalar bit observation shape",
                        });
                    }
                    projection = Projection::Bit { point: 0 };
                    (Access::Bits, 1)
                }
                Unit::Word => {
                    if self.value_bytes == 0 || !self.value_bytes.is_multiple_of(2) {
                        return Err(Error::Field {
                            field: "complete observation words",
                            value: u64::from(self.value_bytes),
                        });
                    }
                    (Access::Words, self.value_bytes / 2)
                }
                Unit::DoubleWord => {
                    if self.value_bytes != 4 {
                        return Err(Error::Unsupported {
                            feature: "DWORD observation shape",
                        });
                    }
                    if device == Device::Lz {
                        return Ok((None, projection));
                    }
                    if matches!(device, Device::Ltn | Device::Lstn) {
                        projection = Projection::LongTimerValue { offset: 0 };
                        (Access::Words, 4)
                    } else {
                        (Access::Words, 2)
                    }
                }
            }
        };
        let batch = Batch {
            address,
            addressing: limits.addressing,
            access,
            points,
        }
        .validate(limits.format, false)?;
        Ok((Some(batch), projection))
    }
}

impl Batch {
    /// Number of actual device addresses covered by this original transfer.
    fn device_span(self) -> u32 {
        match (self.access, self.address.device.unit()) {
            (Access::Words, Unit::Bit) => u32::from(self.points) * 16,
            (Access::Words, Unit::DoubleWord) => u32::from(
                self.points
                    / if matches!(self.address.device, Device::Ltn | Device::Lstn) {
                        4
                    } else {
                        2
                    },
            ),
            _ => u32::from(self.points),
        }
    }
    /// Translate an overlapping/adjacent actual device address into native transfer points.
    fn point_offset(self, head: u32) -> Option<u32> {
        let delta = head.checked_sub(self.address.head)?;
        Some(match (self.access, self.address.device.unit()) {
            (Access::Words, Unit::Bit) => {
                if !delta.is_multiple_of(16) {
                    return None;
                }
                delta / 16
            }
            (Access::Words, Unit::DoubleWord) => delta.checked_mul(
                if matches!(self.address.device, Device::Ltn | Device::Lstn) {
                    4
                } else {
                    2
                },
            )?,
            _ => delta,
        })
    }
    /// Include the actual response header and original configured target count limit.
    fn fits(self, limits: Limits) -> Result<bool, Error> {
        let configured = if self.access == Access::Bits {
            limits.batch_bits
        } else {
            limits.batch_words
        };
        let maximum = if limits.format == Format::OneE {
            configured.min(256)
        } else {
            configured
        };
        // A valid source can start the next batch when its merged candidate is too large.
        if self.points > maximum {
            return Ok(false);
        }
        self.validate(limits.format, false)?;
        let overhead = match limits.format {
            Format::OneE => 2,
            Format::ThreeE => 11,
            Format::FourE => 15,
        };
        Ok(self.payload_bytes() + overhead <= limits.frame_bytes)
    }
}

impl Projection {
    /// Coalescing shifts both byte and native bit coordinates in the same mapping owner.
    fn shift(self, bytes: usize, bits: usize) -> Self {
        match self {
            Self::Bytes { offset, length } => Self::Bytes {
                offset: offset + bytes,
                length,
            },
            Self::Bit { point } => Self::Bit {
                point: point + bits,
            },
            Self::WordBit { offset, bit } => Self::WordBit {
                offset: offset + bytes,
                bit,
            },
            Self::LongTimerValue { offset } => Self::LongTimerValue {
                offset: offset + bytes,
            },
            Self::LongTimerBit { offset, bit } => Self::LongTimerBit {
                offset: offset + bytes,
                bit,
            },
        }
    }
    /// Validate native fields before deriving an exact original scalar value.
    fn project(self, payload: &Bytes) -> Result<Bytes, Error> {
        match self {
            Self::Bytes { offset, length } => {
                if offset + length > payload.len() {
                    return Err(Error::Field {
                        field: "projection range",
                        value: offset as u64,
                    });
                }
                Ok(payload.slice(offset..offset + length))
            }
            Self::Bit { point } => {
                let byte = *payload.get(point / 2).ok_or(Error::Field {
                    field: "bit projection",
                    value: point as u64,
                })?;
                let value = if point.is_multiple_of(2) {
                    byte >> 4
                } else {
                    byte & 15
                };
                if value > 1 {
                    return Err(Error::Field {
                        field: "bit response nibble",
                        value: u64::from(value),
                    });
                }
                Ok(Bytes::copy_from_slice(&[value]))
            }
            Self::WordBit { offset, bit } => {
                let data = payload.get(offset..offset + 2).ok_or(Error::Field {
                    field: "word-bit projection",
                    value: offset as u64,
                })?;
                Ok(Bytes::copy_from_slice(&[u8::from(
                    u16::from_le_bytes([data[0], data[1]]) & (1 << bit) != 0,
                )]))
            }
            Self::LongTimerValue { offset } => {
                let record = payload.get(offset..offset + 8).ok_or(Error::Field {
                    field: "long timer projection",
                    value: offset as u64,
                })?;
                LongTimer::try_from(record)?;
                Ok(payload.slice(offset..offset + 4))
            }
            Self::LongTimerBit { offset, bit } => {
                let record =
                    LongTimer::try_from(payload.get(offset..offset + 8).ok_or(Error::Field {
                        field: "long timer projection",
                        value: offset as u64,
                    })?)?;
                Ok(Bytes::copy_from_slice(&[u8::from(
                    record.status & (1 << bit) != 0,
                )]))
            }
        }
    }
}

/// One complete native memory write. Scalar coercion and transforms remain in the adapter.
#[derive(Debug, Clone)]
pub struct WriteSpec {
    /// Original exact native address.
    pub address: Address,
    /// Complete encoded native memory bytes.
    pub value: Bytes,
}

/// One atomic native command; a scalar write is never split across physical frames.
#[derive(Debug, Clone)]
pub enum WriteFrame {
    /// Contiguous native device writes, including exact binary bit packing.
    Batch { batch: Batch, data: Bytes },
    /// Device-specific random WORD/DWORD service with its complete original values.
    Random(RandomWrite),
    /// Bit devices requiring the explicit random BIT service.
    BitRandom(BitWrite),
}

/// Fully validated native write plan, constructed before physical dispatch authority.
#[derive(Debug, Clone)]
pub struct WritePlan {
    /// Original actual atomic transactions in deterministic memory order.
    frames: Vec<WriteFrame>,
}

impl WritePlan {
    /// Borrow qualified atomic transactions without reopening operation admission.
    pub fn frames(&self) -> &[WriteFrame] {
        &self.frames
    }

    /// Validate the entire operation and coalesce only truly adjacent compatible writes.
    pub fn new(limits: Limits, specs: &[WriteSpec]) -> Result<Self, Error> {
        limits.validate()?;
        if specs.is_empty() || specs.len() > limits.items {
            return Err(Error::Capacity {
                resource: "write source items",
                limit: limits.items,
            });
        }
        let mut retained = 0usize;
        for spec in specs {
            retained = retained
                .checked_add(spec.value.len())
                .filter(|bytes| *bytes <= limits.retained_bytes)
                .ok_or(Error::Capacity {
                    resource: "write memory bytes",
                    limit: limits.retained_bytes,
                })?;
            if spec.address.bit.is_some() {
                return Err(Error::Unsupported {
                    feature: "bit-indexed word write without native atomic service",
                });
            }
        }
        let mut order = specs
            .iter()
            .map(|spec| WriteSpec {
                address: Address {
                    device: spec.address.device.canonical(limits.addressing),
                    ..spec.address
                },
                value: spec.value.clone(),
            })
            .collect::<Vec<_>>();
        order.sort_by_key(|spec| (spec.address.device, spec.address.head));
        for pair in order.windows(2) {
            let first = &pair[0];
            let count = match first.address.device.unit() {
                Unit::Bit | Unit::DoubleWord => 1,
                Unit::Word => first.value.len() as u64 / 2,
            };
            if first.address.device == pair[1].address.device
                && u64::from(first.address.head) + count > u64::from(pair[1].address.head)
            {
                return Err(Error::Unsupported {
                    feature: "overlapping writes in one native operation",
                });
            }
        }
        let mut frames = Vec::new();
        for spec in order {
            let address = spec.address;
            let device = address.device;
            if matches!(
                device,
                Device::Lts | Device::Ltc | Device::Lsts | Device::Lstc
            ) {
                if spec.value.len() != 1 || spec.value[0] > 1 {
                    return Err(Error::Field {
                        field: "native random BIT value",
                        value: spec.value.len() as u64,
                    });
                }
                let address = address.qualify(limits.addressing, 1)?;
                let item = BitWriteItem {
                    address,
                    value: spec.value[0] == 1,
                };
                let prefix = if limits.format == Format::ThreeE {
                    11
                } else {
                    15
                };
                let item_bytes = if limits.addressing == Addressing::Extended {
                    8
                } else {
                    5
                };
                if limits.random_bit_items == 0 || prefix + 5 + item_bytes > limits.frame_bytes {
                    return Err(Error::Capacity {
                        resource: "random BIT write",
                        limit: limits.frame_bytes,
                    });
                }
                if let Some(WriteFrame::BitRandom(previous)) = frames.last_mut() {
                    let count = previous.items.len() + 1;
                    if count <= limits.random_bit_items.min(255)
                        && prefix + 5 + count * item_bytes <= limits.frame_bytes
                    {
                        previous.items.push(item);
                        continue;
                    }
                }
                if frames.len() >= limits.frames {
                    return Err(Error::Capacity {
                        resource: "write frames",
                        limit: limits.frames,
                    });
                }
                frames.push(WriteFrame::BitRandom(BitWrite {
                    addressing: limits.addressing,
                    items: vec![item],
                }));
                continue;
            }
            if matches!(device, Device::Ltn | Device::Lstn | Device::Lz) {
                if spec.value.len() != 4 {
                    return Err(Error::Field {
                        field: "native DWORD write bytes",
                        value: spec.value.len() as u64,
                    });
                }
                let item = Item {
                    address,
                    width: Width::DoubleWord,
                }
                .qualify(limits.addressing)?;
                let value = WriteItem {
                    item,
                    value: spec.value.clone(),
                };
                let prefix = if limits.format == Format::ThreeE {
                    11
                } else {
                    15
                };
                let item_bytes = if limits.addressing == Addressing::Extended {
                    10
                } else {
                    8
                };
                if limits.random_write_weight < 14 || prefix + 6 + item_bytes > limits.frame_bytes {
                    return Err(Error::Capacity {
                        resource: "random DWORD write",
                        limit: limits.frame_bytes,
                    });
                }
                if let Some(WriteFrame::Random(previous)) = frames.last_mut() {
                    let count = previous.double_words.len() + 1;
                    if previous.words.is_empty()
                        && count <= 255
                        && count * 14 <= limits.random_write_weight
                        && prefix + 6 + count * item_bytes <= limits.frame_bytes
                    {
                        previous.double_words.push(value);
                        continue;
                    }
                }
                if frames.len() >= limits.frames {
                    return Err(Error::Capacity {
                        resource: "write frames",
                        limit: limits.frames,
                    });
                }
                frames.push(WriteFrame::Random(RandomWrite {
                    addressing: limits.addressing,
                    words: vec![],
                    double_words: vec![value],
                }));
                continue;
            }
            let (access, points) = match device.unit() {
                Unit::Bit => {
                    if spec.value.len() != 1 || spec.value[0] > 1 {
                        return Err(Error::Field {
                            field: "native scalar bit value",
                            value: spec.value.first().copied().map_or(256, u64::from),
                        });
                    }
                    (Access::Bits, 1)
                }
                Unit::Word | Unit::DoubleWord => {
                    if spec.value.is_empty() || !spec.value.len().is_multiple_of(2) {
                        return Err(Error::Field {
                            field: "complete write words",
                            value: spec.value.len() as u64,
                        });
                    }
                    (
                        Access::Words,
                        u16::try_from(spec.value.len() / 2).map_err(|_| Error::Capacity {
                            resource: "write words",
                            limit: usize::from(u16::MAX),
                        })?,
                    )
                }
            };
            let batch = Batch {
                address,
                addressing: limits.addressing,
                access,
                points,
            }
            .validate(limits.format, true)?;
            let overhead = match limits.format {
                Format::OneE => 12,
                Format::ThreeE => 21,
                Format::FourE => 25,
            } + if limits.addressing == Addressing::Extended {
                2
            } else {
                0
            };
            let cap = if access == Access::Bits {
                limits.batch_bits
            } else {
                limits.batch_words
            };
            if points > cap || batch.payload_bytes() + overhead > limits.frame_bytes {
                return Err(Error::Capacity {
                    resource: "atomic write frame",
                    limit: limits.frame_bytes,
                });
            }
            let mut merged = false;
            if let Some(WriteFrame::Batch {
                batch: previous,
                data,
            }) = frames.last_mut()
            {
                if previous.address.device == batch.address.device
                    && previous.access == access
                    && u64::from(previous.address.head) + u64::from(previous.device_span())
                        == u64::from(batch.address.head)
                {
                    if let Some(points) = previous.points.checked_add(batch.points) {
                        let candidate = Batch {
                            points,
                            ..*previous
                        };
                        if candidate.validate(limits.format, true).is_ok()
                            && points <= cap
                            && candidate.payload_bytes() + overhead <= limits.frame_bytes
                        {
                            let original = mem::take(data);
                            let mut combined = match original.try_into_mut() {
                                Ok(data) => data,
                                Err(data) => BytesMut::from(data.as_ref()),
                            };
                            if access == Access::Bits {
                                if previous.points.is_multiple_of(2) {
                                    combined.extend_from_slice(&[spec.value[0] << 4]);
                                } else {
                                    let last = combined.len() - 1;
                                    combined[last] |= spec.value[0];
                                }
                            } else {
                                combined.extend_from_slice(&spec.value);
                            }
                            *data = combined.freeze();
                            *previous = candidate;
                            merged = true;
                        }
                    }
                }
            }
            if merged {
                continue;
            }
            if frames.len() >= limits.frames {
                return Err(Error::Capacity {
                    resource: "write frames",
                    limit: limits.frames,
                });
            }
            let data = if access == Access::Bits {
                command::pack_bits(&[spec.value[0] != 0])?
            } else {
                spec.value.clone()
            };
            frames.push(WriteFrame::Batch { batch, data });
        }
        Ok(Self { frames })
    }
}
