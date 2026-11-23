//! Validation candidate for a public-layout bound on native ControlFootprint work.
//! No Serde private type is referenced here. Qualification is target-specific.

use std::alloc::Layout;

/// Padded upper layouts qualified against the pinned native enum and its map pair.
pub(crate) struct ContentEnvelope {
    /// One complete native buffered value, including its tag and padding envelope.
    pub(crate) slot: Layout,
    /// One buffered native map entry, including pair padding.
    pub(crate) pair: Layout,
}

impl ContentEnvelope {
    /// Build a conservative candidate from every public payload shape plus a u128 tag.
    /// Rust's default enum ABI is not a public guarantee; a separate witness must
    /// establish coverage before this candidate can qualify a production receiver.
    pub(crate) fn new() -> Option<Self> {
        let payloads = [
            Layout::new::<bool>(),
            Layout::new::<u8>(),
            Layout::new::<u16>(),
            Layout::new::<u32>(),
            Layout::new::<u64>(),
            Layout::new::<i8>(),
            Layout::new::<i16>(),
            Layout::new::<i32>(),
            Layout::new::<i64>(),
            Layout::new::<f32>(),
            Layout::new::<f64>(),
            Layout::new::<char>(),
            Layout::new::<String>(),
            Layout::new::<&str>(),
            Layout::new::<Vec<u8>>(),
            Layout::new::<&[u8]>(),
            Layout::new::<()>(),
            Layout::new::<Box<()>>(),
            // These are header surrogates only, never zero-sized Vec growth models.
            Layout::new::<Vec<()>>(),
            Layout::new::<Vec<((), ())>>(),
        ];
        let size = payloads.iter().map(Layout::size).max()?;
        let align = payloads.iter().map(Layout::align).max()?;
        let payload = Layout::from_size_align(size, align).ok()?.pad_to_align();
        let slot = Layout::new::<u128>().extend(payload).ok()?.0.pad_to_align();
        let pair = slot.extend(slot).ok()?.0.pad_to_align();
        Some(Self { slot, pair })
    }

    /// Count only structural source bytes. This gives no syntax or type verdict.
    /// Counters are monotone; bytes before the first native syntax error are
    /// counted with the same quote/escape parity as valid JSON.
    pub(crate) fn native_work(&self, input: &[u8]) -> Option<ContentWork> {
        let (mut arrays, mut commas, mut colons) = (0usize, 0usize, 0usize);
        let (mut quoted, mut escaped) = (false, false);
        for byte in input.iter().copied() {
            if quoted {
                if escaped {
                    escaped = false;
                } else if byte == b'\\' {
                    escaped = true;
                } else if byte == b'"' {
                    quoted = false;
                }
            } else {
                match byte {
                    b'"' => quoted = true,
                    b'[' => arrays = arrays.checked_add(1)?,
                    b',' => commas = commas.checked_add(1)?,
                    b':' => colons = colons.checked_add(1)?,
                    _ => {}
                }
            }
        }
        // Each sequence needs an opening bracket for its first element and a
        // comma for each later element. Object commas only enlarge this bound.
        let elements = arrays.checked_add(commas)?;
        let sequence_slots = elements
            .checked_mul(2)?
            .checked_add(arrays.checked_mul(4)?)?;
        // Every nonempty map has at least one colon: sum(2*k + 4) <= 6*K.
        let map_pairs = colons.checked_mul(6)?;
        let sequences = self.slot.size().checked_mul(sequence_slots)?;
        let maps = self.pair.size().checked_mul(map_pairs)?;
        Layout::from_size_align(sequences, self.slot.align()).ok()?;
        Layout::from_size_align(maps, self.pair.align()).ok()?;
        // A doubling push can retain old and replacement backing together.
        let native_graph_peak = sequences.checked_add(maps)?.checked_mul(2)?;
        Some(ContentWork {
            native_graph_peak,
            completed_footprints_upper: elements,
        })
    }
}

/// Native cache work only; typed vectors, strings, scratch and diagnostics are separate.
pub(crate) struct ContentWork {
    /// Complete buffered Seq/Map backing, including simultaneous growth replacements.
    pub(crate) native_graph_peak: usize,
    /// A bound on completed outer Vec elements, not a configured or imposed input limit.
    pub(crate) completed_footprints_upper: usize,
}
