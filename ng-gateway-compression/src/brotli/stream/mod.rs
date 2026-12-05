//! Official quality3/window22 streaming with bounded original-domain work capacity.

use super::{stream_workspace_bytes, BLOCK, MAX_WINDOW_BITS, STREAM_HISTORY_BYTES};
use ::brotli::enc::{
    encode::{
        BrotliEncoderDestroyInstance, BrotliEncoderOperation, BrotliEncoderParameter,
        BrotliEncoderStateStruct,
    },
    interface::{InputPair, InputReferenceMut, PredictionModeContextMap, StaticCommand},
    StandardAlloc,
};
use ng_gateway_runtime::admission::{ByteBudget, ByteLease};
use std::{
    io::{ErrorKind as StdErrorKind, Result as StdResult, Write},
    mem::size_of,
};

/// Matches the existing HTTP Brotli staging capacity.
const OUTPUT_BYTES: usize = 32 * 1024;

/// Owned output staging is destroyed before returning its data credit.
struct Staging {
    data: Vec<u8>,
    _credit: ByteLease,
}

type State = BrotliEncoderStateStruct<StandardAlloc>;

/// Exact native state storage owns its cleanup before freeing the control block.
struct Control {
    states: Vec<State>,
    _credit: ByteLease,
    /// Profile capacity remains reserved until every native buffer is destroyed.
    workspace: ByteLease,
}
impl Drop for Control {
    fn drop(&mut self) {
        for state in &mut self.states {
            // Cleanup only destroys native cells. It never performs FINISH.
            BrotliEncoderDestroyInstance(state);
        }
    }
}

/// Explicitly finished Brotli quality3/window22 streaming in one original domain.
///
/// State and staging use fallible owned allocation. The existing original budget
/// reserves a bounded workspace before native expansion, including replacement
/// peaks. Official private allocations use the standard allocator; this does not
/// promise in-process recovery from every internal allocator OOM.
/// Dropping a failed or abandoned writer only destroys its existing state.
pub struct BrotliWriter<W> {
    control: Control,
    output: Staging,
    writer: W,
    offset: usize,
    pending: usize,
    total_out: Option<usize>,
    ended: bool,
    failed: bool,
    /// Accepted history is capped at the fixed profile's maximum meta-block span.
    history_bytes: usize,
    /// Once the short initial ring is replaced, its full capacity remains reserved.
    full_ring: bool,
}

impl<W: Write> BrotliWriter<W> {
    /// Reserve state/staging before constructing the actual native state.
    pub fn new_admitted(writer: W, budget: &ByteBudget) -> StdResult<Self> {
        let control_credit = budget
            .reserve(size_of::<State>())
            .ok_or(StdErrorKind::OutOfMemory)?;
        let output_credit = budget
            .reserve(OUTPUT_BYTES)
            .ok_or(StdErrorKind::OutOfMemory)?;
        let mut control = Control {
            states: Vec::new(),
            _credit: control_credit,
            workspace: ByteLease::new(budget.clone()),
        };
        control
            .states
            .try_reserve_exact(1)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if control.states.capacity() != 1 {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        let mut output = Staging {
            data: Vec::new(),
            _credit: output_credit,
        };
        output
            .data
            .try_reserve_exact(OUTPUT_BYTES)
            .map_err(|_| StdErrorKind::OutOfMemory)?;
        if output.data.capacity() != OUTPUT_BYTES {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        output.data.resize(OUTPUT_BYTES, 0);
        let mut state = State::new(StandardAlloc::default());
        for (parameter, value) in [
            (BrotliEncoderParameter::BROTLI_PARAM_QUALITY, 3),
            (BrotliEncoderParameter::BROTLI_PARAM_LGWIN, MAX_WINDOW_BITS),
        ] {
            if !state.set_parameter(parameter, value) {
                return Err(StdErrorKind::InvalidData.into());
            }
        }
        control.states.push(state);
        Ok(Self {
            control,
            output,
            writer,
            offset: 0,
            pending: 0,
            total_out: Some(0),
            ended: false,
            failed: false,
            history_bytes: 0,
            full_ring: false,
        })
    }

    /// Borrow the original writer without finalizing native state.
    pub fn get_mut(&mut self) -> &mut W {
        &mut self.writer
    }

    /// Finish once; propagate the first error and never retry it from Drop.
    pub fn finish(mut self) -> StdResult<W> {
        self.complete(BrotliEncoderOperation::BROTLI_OPERATION_FINISH)?;
        Ok(self.writer)
    }

    /// Keep partial output stable until the underlying writer accepts it.
    fn drain(&mut self) -> StdResult<()> {
        if self.failed {
            return Err(StdErrorKind::BrokenPipe.into());
        }
        while self.offset < self.pending {
            match self
                .writer
                .write(&self.output.data[self.offset..self.pending])
            {
                Ok(0) => {
                    self.failed = true;
                    return Err(StdErrorKind::WriteZero.into());
                }
                Ok(n) if n <= self.pending - self.offset => self.offset += n,
                Ok(_) => {
                    self.failed = true;
                    return Err(StdErrorKind::InvalidData.into());
                }
                Err(error) if error.kind() == StdErrorKind::Interrupted => {}
                Err(error) => {
                    self.failed = true;
                    return Err(error);
                }
            }
        }
        self.offset = 0;
        self.pending = 0;
        Ok(())
    }

    /// A refused workspace expansion or failed native operation is terminal.
    fn process(
        &mut self,
        bytes: &[u8],
        operation: BrotliEncoderOperation,
    ) -> StdResult<(usize, bool)> {
        if self.failed || self.ended || self.pending != 0 {
            return Err(StdErrorKind::BrokenPipe.into());
        }
        self.failed = true;
        let history = self
            .history_bytes
            .saturating_add(bytes.len())
            .min(STREAM_HISTORY_BYTES);
        // Official RingBufferWrite replaces even a one-byte initial ring on a
        // later nonempty write; total history alone cannot predict that peak.
        let full_ring = self.full_ring
            || (!bytes.is_empty() && (self.history_bytes != 0 || bytes.len() >= BLOCK));
        let capacity =
            if bytes.is_empty() && operation == BrotliEncoderOperation::BROTLI_OPERATION_PROCESS {
                // Draining previously admitted output or accepting no input does
                // not create a new workspace expansion.
                self.control.workspace.bytes()
            } else {
                stream_workspace_bytes(history, full_ring).map_err(|_| StdErrorKind::OutOfMemory)?
            };
        if !self
            .control
            .workspace
            .grow(capacity.saturating_sub(self.control.workspace.bytes()))
        {
            return Err(StdErrorKind::OutOfMemory.into());
        }
        self.full_ring = full_ring;
        let state = self
            .control
            .states
            .first_mut()
            .ok_or(StdErrorKind::BrokenPipe)?;
        let mut available_in = bytes.len();
        let mut consumed = 0;
        let mut available_out = self.output.data.len();
        let mut produced = 0;
        let mut callback = |_: &mut PredictionModeContextMap<InputReferenceMut>,
                            _: &mut [StaticCommand],
                            _: InputPair,
                            _: &mut StandardAlloc| {};
        if !state.compress_stream(
            operation,
            &mut available_in,
            bytes,
            &mut consumed,
            &mut available_out,
            &mut self.output.data,
            &mut produced,
            &mut self.total_out,
            &mut callback,
        ) {
            return Err(StdErrorKind::InvalidData.into());
        }
        if consumed > bytes.len() || produced > self.output.data.len() {
            return Err(StdErrorKind::InvalidData.into());
        }
        let complete = if operation == BrotliEncoderOperation::BROTLI_OPERATION_FINISH {
            state.is_finished()
        } else {
            !state.has_more_output()
        };
        self.failed = false;
        self.history_bytes = self
            .history_bytes
            .saturating_add(consumed)
            .min(STREAM_HISTORY_BYTES);
        self.pending = produced;
        Ok((consumed, complete))
    }

    /// Flush and FINISH drain all native output before returning success.
    fn complete(&mut self, operation: BrotliEncoderOperation) -> StdResult<()> {
        loop {
            self.drain()?;
            if self.ended {
                return Ok(());
            }
            let (_, complete) = self.process(&[], operation)?;
            if complete {
                if operation == BrotliEncoderOperation::BROTLI_OPERATION_FINISH {
                    self.ended = true;
                }
                return self.drain();
            }
            if self.pending == 0 {
                self.failed = true;
                return Err(StdErrorKind::InvalidData.into());
            }
        }
    }
}

impl<W: Write> Write for BrotliWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> StdResult<usize> {
        loop {
            self.drain()?;
            let (consumed, _) =
                self.process(bytes, BrotliEncoderOperation::BROTLI_OPERATION_PROCESS)?;
            if consumed > 0 || bytes.is_empty() {
                return Ok(consumed);
            }
            if self.pending == 0 {
                self.failed = true;
                return Err(StdErrorKind::InvalidData.into());
            }
        }
    }

    fn flush(&mut self) -> StdResult<()> {
        self.complete(BrotliEncoderOperation::BROTLI_OPERATION_FLUSH)?;
        if let Err(error) = self.writer.flush() {
            self.failed = true;
            return Err(error);
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/brotli/stream.rs"]
mod tests;
