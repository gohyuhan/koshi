//! The per-pane terminal engine: a VTE parser — the state machine that decodes
//! raw terminal escape-sequence bytes into actions — paired with the
//! [`TerminalState`] it drives.
//!
//! One [`TerminalEngine`] backs one pane. PTY output arrives in read-sized
//! chunks that can split an escape sequence or a multi-byte UTF-8 code point
//! at any byte; the parser carries such a partial decode from one chunk to
//! the next. Each [`process_pty_output`](TerminalEngine::process_pty_output) call also hands back
//! the reply bytes the chunk's device queries produced, for the caller to
//! write into the PTY.
//!
//! The engine also keeps what puts another engine's parsers where this one
//! stands: the VTE parser bytes from
//! [`get_undecoded_terminal_bytes`](TerminalEngine::get_undecoded_terminal_bytes), and the
//! graphics parser state from
//! [`get_graphics_transport_state`](TerminalEngine::get_graphics_transport_state), which holds
//! wrapper nesting and a transfer that cannot be rebuilt within 64 KiB. A process-image swap
//! carries both to the next image's engine, and a sequence the swap cut in half completes there.

use std::borrow::Cow;
use std::collections::VecDeque;
use std::iter::Peekable;
use std::mem;
use std::ops::Range;
use std::time::{Duration, Instant, SystemTime};

use koshi_core::geometry::PixelCellSize;
use koshi_core::process::PtySize;
use serde::de::{self, SeqAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize};

mod clipboard_copy;
pub(crate) mod osc_reader;

pub use crate::graphics::GraphicsTransportState;
use crate::graphics::{
    count_valid_utf8_prefix_bytes, GraphicsError, GraphicsOperation, GraphicsParser,
    GraphicsProtocol, ImageRecord, MAX_IMAGE_BYTE_COUNT,
};
use crate::scrollback::ScrollbackLimit;
use crate::state::{ProgramFact, TerminalState};
use clipboard_copy::ClipboardCopyLimit;
pub use clipboard_copy::{ClipboardCopy, ClipboardRead};
use osc_reader::{OscReader, ProgramStatusSequence};

/// The byte every escape sequence starts with: `ESC`, `0x1b`.
const ESCAPE_BYTE: u8 = 0x1b;

/// `CAN`, `0x18`: abandons the sequence in progress from any parser state.
const CANCEL_BYTE: u8 = 0x18;

/// `SUB`, `0x1a`: abandons the sequence in progress from any parser state.
const SUBSTITUTE_BYTE: u8 = 0x1a;

/// The second byte of `ESC X`, which opens a start of string.
const START_OF_STRING_BYTE: u8 = 0x58;

/// The second byte of `ESC ^`, which opens a privacy message.
const PRIVACY_MESSAGE_BYTE: u8 = 0x5e;

/// The second byte of `ESC _`, which opens an application program command.
const APPLICATION_COMMAND_BYTE: u8 = 0x5f;

/// The bytes one of those three openings takes: `ESC` and the byte after it.
const STRING_OPENING_BYTE_COUNT: usize = 2;

/// The most bytes of a UTF-8 code point that can be missing at the end of a
/// chunk: a four-byte code point whose last byte has not arrived.
const CODE_POINT_TAIL_BYTE_COUNT: usize = 3;

/// The most bytes [`get_undecoded_terminal_bytes`](TerminalEngine::get_undecoded_terminal_bytes)
/// holds, 64 KiB. The engine stops holding a sequence that passes this size and reports nothing
/// until that sequence ends.
pub(crate) const MAX_UNDECODED_BYTE_COUNT: usize = 64 * 1024;

/// The largest number of image events held before the caller drains them.
pub const MAX_GRAPHICS_EVENT_COUNT: usize = 64;

/// The largest batch returned by [`TerminalEngine::take_graphics_events`], including
/// one queue-full report.
pub const MAX_GRAPHICS_EVENT_BATCH_COUNT: usize = MAX_GRAPHICS_EVENT_COUNT + 1;

/// One ordered image event produced by the terminal decoder.
pub type GraphicsEvent = Result<ImageRecord, GraphicsError>;

/// The maximum time an open synchronized-output update remains buffered.
pub const SYNCHRONIZED_OUTPUT_TIMEOUT_DURATION: Duration = Duration::from_millis(150);

/// The most normalized terminal bytes held by one synchronized-output update.
pub const MAX_SYNCHRONIZED_OUTPUT_BYTE_COUNT: usize = 0x20_0000;

/// The DEC private mode number of synchronized output.
const SYNCHRONIZED_OUTPUT_MODE_NUMBER: u16 = 2026;

/// Synchronized-output bytes, the read time of each chunk among them, and the
/// deadline, carried across a process-image swap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SynchronizedOutputTransport {
    terminal_input: TerminalInputPosition,
    normalized_bytes: Vec<u8>,
    held_chunk_read_times: Vec<HeldChunkReadTime>,
    deadline: Option<SystemTime>,
}

/// Where the bytes of one read chunk start among carried synchronized-output
/// bytes, and the wall time koshi read that chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct HeldChunkReadTime {
    /// The index of the chunk's first byte among the carried bytes.
    first_byte_index: usize,
    /// The wall time koshi read the chunk.
    read_at: SystemTime,
}

/// Synchronized-output bytes and deadline in the shape resume formats 4 and 5
/// carry them, with no read time for the chunks among the bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeFormat5SynchronizedOutputTransport {
    terminal_input: TerminalInputPosition,
    normalized_bytes: Vec<u8>,
    deadline: Option<SystemTime>,
}

impl ResumeFormat5SynchronizedOutputTransport {
    /// The same bytes and deadline, with every byte read at `deadline` minus
    /// [`SYNCHRONIZED_OUTPUT_TIMEOUT_DURATION`]: the time the previous build
    /// read the group's newest `CSI ? 2026 h`. A `deadline` that `SystemTime`
    /// cannot move 150 ms back gives the read time `deadline`.
    pub fn into_synchronized_output_transport(self) -> SynchronizedOutputTransport {
        let held_chunk_read_times = match self.deadline {
            Some(deadline) => vec![HeldChunkReadTime {
                first_byte_index: 0,
                read_at: deadline
                    .checked_sub(SYNCHRONIZED_OUTPUT_TIMEOUT_DURATION)
                    .unwrap_or(deadline),
            }],
            None => Vec::new(),
        };
        SynchronizedOutputTransport {
            terminal_input: self.terminal_input,
            normalized_bytes: self.normalized_bytes,
            held_chunk_read_times,
            deadline: self.deadline,
        }
    }
}

impl<'de> Deserialize<'de> for ResumeFormat5SynchronizedOutputTransport {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct SerializedSynchronizedOutputTransport {
            terminal_input: TerminalInputPosition,
            #[serde(deserialize_with = "deserialize_synchronized_output_bytes")]
            normalized_bytes: Vec<u8>,
            deadline: Option<SystemTime>,
        }

        let serialized_transport =
            SerializedSynchronizedOutputTransport::deserialize(deserializer)?;
        if let Some(transport_problem) = find_carried_synchronized_output_problem(
            &serialized_transport.terminal_input,
            &serialized_transport.normalized_bytes,
            serialized_transport.deadline,
        ) {
            return Err(de::Error::custom(transport_problem));
        }
        Ok(Self {
            terminal_input: serialized_transport.terminal_input,
            normalized_bytes: serialized_transport.normalized_bytes,
            deadline: serialized_transport.deadline,
        })
    }
}

/// The reason carried synchronized-output state cannot be restored, or `None`
/// when it can: a UTF-8 continuation count above 3, a deadline with no bytes,
/// or bytes with no deadline.
fn find_carried_synchronized_output_problem(
    terminal_input: &TerminalInputPosition,
    normalized_bytes: &[u8],
    deadline: Option<SystemTime>,
) -> Option<&'static str> {
    if terminal_input.remaining_utf8_continuation_count > 3 {
        return Some("terminal-input UTF-8 continuation count is invalid");
    }
    if deadline.is_some() && normalized_bytes.is_empty() {
        return Some("synchronized-output deadline has no bytes");
    }
    if deadline.is_none() && !normalized_bytes.is_empty() {
        return Some("synchronized-output bytes have no deadline");
    }
    None
}

/// The reason `held_chunk_read_times` cannot describe `normalized_bytes`, or
/// `None` when it can: no read time for no bytes, and otherwise a first read
/// time at index `0` and rising indexes below the byte count.
fn find_held_chunk_read_times_problem(
    normalized_bytes: &[u8],
    held_chunk_read_times: &[HeldChunkReadTime],
) -> Option<&'static str> {
    if normalized_bytes.is_empty() {
        if held_chunk_read_times.is_empty() {
            return None;
        }
        return Some("synchronized-output chunk read times have no bytes");
    }
    if held_chunk_read_times
        .first()
        .map(|held_chunk_read_time| held_chunk_read_time.first_byte_index)
        != Some(0)
    {
        return Some("synchronized-output bytes have no chunk read time at index 0");
    }
    let is_each_index_rising = held_chunk_read_times.windows(2).all(|read_time_pair| {
        read_time_pair[0].first_byte_index < read_time_pair[1].first_byte_index
    });
    let is_last_index_inside = held_chunk_read_times
        .last()
        .is_some_and(|held_chunk_read_time| {
            held_chunk_read_time.first_byte_index < normalized_bytes.len()
        });
    if !is_each_index_rising || !is_last_index_inside {
        return Some("synchronized-output chunk read times are out of order");
    }
    None
}

impl<'de> Deserialize<'de> for SynchronizedOutputTransport {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct SerializedSynchronizedOutputTransport {
            terminal_input: TerminalInputPosition,
            #[serde(deserialize_with = "deserialize_synchronized_output_bytes")]
            normalized_bytes: Vec<u8>,
            held_chunk_read_times: Vec<HeldChunkReadTime>,
            deadline: Option<SystemTime>,
        }

        let serialized_transport =
            SerializedSynchronizedOutputTransport::deserialize(deserializer)?;
        let transport_problem = find_carried_synchronized_output_problem(
            &serialized_transport.terminal_input,
            &serialized_transport.normalized_bytes,
            serialized_transport.deadline,
        )
        .or_else(|| {
            find_held_chunk_read_times_problem(
                &serialized_transport.normalized_bytes,
                &serialized_transport.held_chunk_read_times,
            )
        });
        if let Some(transport_problem) = transport_problem {
            return Err(de::Error::custom(transport_problem));
        }
        Ok(Self {
            terminal_input: serialized_transport.terminal_input,
            normalized_bytes: serialized_transport.normalized_bytes,
            held_chunk_read_times: serialized_transport.held_chunk_read_times,
            deadline: serialized_transport.deadline,
        })
    }
}

fn deserialize_synchronized_output_bytes<'de, D>(deserializer: D) -> Result<Vec<u8>, D::Error>
where
    D: Deserializer<'de>,
{
    struct SynchronizedOutputBytesVisitor;

    impl<'de> Visitor<'de> for SynchronizedOutputBytesVisitor {
        type Value = Vec<u8>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("at most 2097152 synchronized-output bytes")
        }

        fn visit_seq<A>(self, mut byte_sequence: A) -> Result<Self::Value, A::Error>
        where
            A: SeqAccess<'de>,
        {
            let byte_capacity = byte_sequence
                .size_hint()
                .unwrap_or(0)
                .min(MAX_SYNCHRONIZED_OUTPUT_BYTE_COUNT);
            let mut normalized_bytes = Vec::with_capacity(byte_capacity);
            while let Some(normalized_byte) = byte_sequence.next_element::<u8>()? {
                if normalized_bytes.len() == MAX_SYNCHRONIZED_OUTPUT_BYTE_COUNT {
                    return Err(de::Error::custom(
                        "synchronized-output bytes exceed 2097152",
                    ));
                }
                normalized_bytes.push(normalized_byte);
            }
            Ok(normalized_bytes)
        }
    }

    deserializer.deserialize_seq(SynchronizedOutputBytesVisitor)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SynchronizedControl {
    Begin,
    End,
}

/// A synchronized-output control among the normalized bytes of one chunk.
#[derive(Clone, Copy)]
struct LocatedSynchronizedControl {
    control: SynchronizedControl,
    /// The index of the control's first byte. `0` when an earlier chunk
    /// brought that byte.
    start_index: usize,
    /// The index after the control's final byte.
    end_index: usize,
}

/// Reads which synchronized-output control one control sequence holds: a
/// DECSET (`h`) or a DECRST (`l`) with `2026` anywhere in its mode list.
///
/// `CSI ? 2026 h` and `CSI ? 1 ; 2026 h` give `Begin`, `CSI ? 2026 l` gives
/// `End`, and `CSI ? 2026 $ p` gives `None`.
#[derive(Default)]
struct SynchronizedControlReader {
    synchronized_control: Option<SynchronizedControl>,
}

impl vte::Perform for SynchronizedControlReader {
    fn csi_dispatch(
        &mut self,
        csi_parameters: &vte::Params,
        intermediates: &[u8],
        should_ignore: bool,
        action: char,
    ) {
        if should_ignore || intermediates != b"?" {
            return;
        }
        let has_synchronized_output_mode = csi_parameters.iter().any(|csi_parameter_numbers| {
            csi_parameter_numbers.first() == Some(&SYNCHRONIZED_OUTPUT_MODE_NUMBER)
        });
        self.synchronized_control = match action {
            'h' if has_synchronized_output_mode => Some(SynchronizedControl::Begin),
            'l' if has_synchronized_output_mode => Some(SynchronizedControl::End),
            _ => None,
        };
    }
}

/// Where the bytes of one read chunk start in `SynchronizedOutput::buffered_bytes`,
/// and the instant koshi read that chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct HeldChunkStart {
    /// The index of the chunk's first held byte.
    first_byte_index: usize,
    /// The instant koshi read the chunk.
    read_instant: Instant,
}

/// One run of bytes that [`SynchronizedOutput`] gives to the parsers.
struct ReleasedBytes<'a> {
    normalized_bytes: &'a [u8],
    /// The instant koshi read the chunk that brought the bytes.
    read_instant: Instant,
    /// Whether a synchronized update held the bytes. `false` for bytes that go
    /// to the parsers from the chunk that brought them.
    is_held: bool,
}

#[derive(Default)]
struct SynchronizedOutput {
    buffered_bytes: Vec<u8>,
    /// The start of each read chunk in `buffered_bytes`, in byte order. The
    /// first starts at index `0`, and each index is below the next. Empty
    /// exactly when `buffered_bytes` is empty.
    held_chunk_starts: Vec<HeldChunkStart>,
    deadline: Option<Instant>,
}

impl SynchronizedOutput {
    /// Hold or release `normalized_input_bytes`, one chunk read at
    /// `read_instant`. `release_bytes` takes each released run of bytes.
    fn process_normalized_bytes<F>(
        &mut self,
        normalized_input_bytes: &[u8],
        synchronized_controls: &[LocatedSynchronizedControl],
        read_instant: Instant,
        mut release_bytes: F,
    ) -> bool
    where
        F: FnMut(ReleasedBytes<'_>),
    {
        let mut has_released_bytes = if self
            .deadline
            .is_some_and(|deadline| read_instant >= deadline)
        {
            self.release_buffered_bytes(&mut release_bytes)
        } else {
            false
        };
        let mut input_byte_index = 0;
        let mut next_control_index = 0;
        while input_byte_index < normalized_input_bytes.len() {
            if self.deadline.is_none() {
                let Some((relative_control_index, begin_control)) = synchronized_controls
                    [next_control_index..]
                    .iter()
                    .enumerate()
                    .find(|(_, located_control)| {
                        located_control.control == SynchronizedControl::Begin
                            && located_control.end_index > input_byte_index
                    })
                else {
                    release_bytes(ReleasedBytes {
                        normalized_bytes: &normalized_input_bytes[input_byte_index..],
                        read_instant,
                        is_held: false,
                    });
                    return has_released_bytes || input_byte_index < normalized_input_bytes.len();
                };
                let control_end_index = begin_control.end_index;
                let direct_release_end_index = begin_control.start_index.max(input_byte_index);
                let held_byte_count = control_end_index - direct_release_end_index;
                release_bytes(ReleasedBytes {
                    normalized_bytes: &normalized_input_bytes
                        [input_byte_index..direct_release_end_index],
                    read_instant,
                    is_held: false,
                });
                has_released_bytes |= input_byte_index < direct_release_end_index;
                if self.buffered_bytes.try_reserve(held_byte_count).is_err() {
                    release_bytes(ReleasedBytes {
                        normalized_bytes: &normalized_input_bytes
                            [direct_release_end_index..control_end_index],
                        read_instant,
                        is_held: false,
                    });
                    has_released_bytes = true;
                } else {
                    self.hold_bytes(
                        &normalized_input_bytes[direct_release_end_index..control_end_index],
                        read_instant,
                    );
                    self.deadline = Some(read_instant + SYNCHRONIZED_OUTPUT_TIMEOUT_DURATION);
                }
                input_byte_index = control_end_index;
                next_control_index += relative_control_index + 1;
                continue;
            }

            let available_byte_count =
                MAX_SYNCHRONIZED_OUTPUT_BYTE_COUNT - self.buffered_bytes.len();
            let read_byte_count =
                available_byte_count.min(normalized_input_bytes.len() - input_byte_index);
            if self.buffered_bytes.try_reserve(read_byte_count).is_err() {
                has_released_bytes |= self.release_buffered_bytes(&mut release_bytes);
                continue;
            }
            let buffered_byte_count = self.buffered_bytes.len();
            let input_end_index = input_byte_index + read_byte_count;
            self.hold_bytes(
                &normalized_input_bytes[input_byte_index..input_end_index],
                read_instant,
            );
            let mut last_begin_index = None;
            let mut last_end_index = None;
            while let Some(located_control) = synchronized_controls.get(next_control_index) {
                if located_control.end_index > input_end_index {
                    break;
                }
                if located_control.end_index > input_byte_index {
                    // A control whose first bytes were released already starts
                    // at the first held byte.
                    let control_start_index = (buffered_byte_count + located_control.start_index)
                        .saturating_sub(input_byte_index);
                    match located_control.control {
                        SynchronizedControl::Begin => last_begin_index = Some(control_start_index),
                        SynchronizedControl::End => last_end_index = Some(control_start_index),
                    }
                }
                next_control_index += 1;
            }
            self.apply_buffered_controls(
                last_begin_index,
                last_end_index,
                read_instant,
                &mut release_bytes,
                &mut has_released_bytes,
            );
            input_byte_index = input_end_index;

            if self.deadline.is_some()
                && self.buffered_bytes.len() == MAX_SYNCHRONIZED_OUTPUT_BYTE_COUNT
            {
                has_released_bytes |= self.release_buffered_bytes(&mut release_bytes);
            }
        }
        has_released_bytes
    }

    fn apply_buffered_controls<F>(
        &mut self,
        last_begin_index: Option<usize>,
        last_end_index: Option<usize>,
        read_instant: Instant,
        release_bytes: &mut F,
        has_released_bytes: &mut bool,
    ) where
        F: FnMut(ReleasedBytes<'_>),
    {
        let Some(end_index) = last_end_index else {
            if last_begin_index.is_some() {
                self.deadline = Some(read_instant + SYNCHRONIZED_OUTPUT_TIMEOUT_DURATION);
            }
            return;
        };
        if let Some(begin_index) = last_begin_index.filter(|begin_index| *begin_index > end_index) {
            let retained_bytes = self.buffered_bytes.split_off(begin_index);
            let complete_bytes = mem::replace(&mut self.buffered_bytes, retained_bytes);
            let complete_chunk_starts = self.split_held_chunk_starts(begin_index);
            release_held_bytes(&complete_bytes, &complete_chunk_starts, release_bytes);
            *has_released_bytes = true;
            self.deadline = Some(read_instant + SYNCHRONIZED_OUTPUT_TIMEOUT_DURATION);
        } else {
            *has_released_bytes |= self.release_buffered_bytes(release_bytes);
        }
    }

    /// Append `held_bytes`, from the chunk read at `read_instant`, to the held
    /// bytes. A chunk read at another instant than the last held chunk starts a
    /// new [`HeldChunkStart`]. No bytes change nothing.
    fn hold_bytes(&mut self, held_bytes: &[u8], read_instant: Instant) {
        if held_bytes.is_empty() {
            return;
        }
        let is_new_chunk = self
            .held_chunk_starts
            .last()
            .is_none_or(|held_chunk_start| held_chunk_start.read_instant != read_instant);
        if is_new_chunk {
            self.held_chunk_starts.push(HeldChunkStart {
                first_byte_index: self.buffered_bytes.len(),
                read_instant,
            });
        }
        self.buffered_bytes.extend_from_slice(held_bytes);
    }

    /// Split the chunk starts at `split_byte_index`: hand back the starts of the
    /// bytes before it, and keep the starts of the bytes from it on, each index
    /// lowered by `split_byte_index`. The chunk that holds the byte at
    /// `split_byte_index` starts both parts.
    ///
    /// Example: starts `[0 at t1, 10 at t2]` split at `4` give `[0 at t1]` and
    /// keep `[0 at t1, 6 at t2]`.
    fn split_held_chunk_starts(&mut self, split_byte_index: usize) -> Vec<HeldChunkStart> {
        let kept_start_position = self.held_chunk_starts.partition_point(|held_chunk_start| {
            held_chunk_start.first_byte_index <= split_byte_index
        });
        let mut kept_chunk_starts =
            Vec::with_capacity(self.held_chunk_starts.len() - kept_start_position + 1);
        if let Some(split_chunk_start) = kept_start_position
            .checked_sub(1)
            .and_then(|split_chunk_position| self.held_chunk_starts.get(split_chunk_position))
        {
            kept_chunk_starts.push(HeldChunkStart {
                first_byte_index: 0,
                read_instant: split_chunk_start.read_instant,
            });
        }
        kept_chunk_starts.extend(self.held_chunk_starts[kept_start_position..].iter().map(
            |held_chunk_start| HeldChunkStart {
                first_byte_index: held_chunk_start.first_byte_index - split_byte_index,
                read_instant: held_chunk_start.read_instant,
            },
        ));
        let mut released_chunk_starts =
            mem::replace(&mut self.held_chunk_starts, kept_chunk_starts);
        released_chunk_starts.truncate(kept_start_position);
        if released_chunk_starts
            .last()
            .is_some_and(|held_chunk_start| held_chunk_start.first_byte_index == split_byte_index)
        {
            released_chunk_starts.pop();
        }
        released_chunk_starts
    }

    fn release_buffered_bytes<F>(&mut self, release_bytes: &mut F) -> bool
    where
        F: FnMut(ReleasedBytes<'_>),
    {
        self.deadline = None;
        if self.buffered_bytes.is_empty() {
            return false;
        }
        let released_bytes = mem::take(&mut self.buffered_bytes);
        let released_chunk_starts = mem::take(&mut self.held_chunk_starts);
        release_held_bytes(&released_bytes, &released_chunk_starts, release_bytes);
        true
    }

    fn release_expired_bytes<F>(
        &mut self,
        monotonic_timestamp: Instant,
        mut release_bytes: F,
    ) -> bool
    where
        F: FnMut(ReleasedBytes<'_>),
    {
        if self
            .deadline
            .is_none_or(|deadline| monotonic_timestamp < deadline)
        {
            return false;
        }
        self.release_buffered_bytes(&mut release_bytes)
    }

    fn compute_release_delay(&self, monotonic_timestamp: Instant) -> Option<Duration> {
        self.deadline
            .map(|deadline| deadline.saturating_duration_since(monotonic_timestamp))
    }

    fn build_synchronized_output_transport(
        &self,
        monotonic_timestamp: Instant,
        wall_clock_timestamp: SystemTime,
        terminal_input: TerminalInputPosition,
    ) -> Option<SynchronizedOutputTransport> {
        if self.deadline.is_none() && !terminal_input.is_transport_required() {
            return None;
        }
        let held_chunk_read_times = self
            .held_chunk_starts
            .iter()
            .map(|held_chunk_start| {
                let read_age =
                    monotonic_timestamp.saturating_duration_since(held_chunk_start.read_instant);
                HeldChunkReadTime {
                    first_byte_index: held_chunk_start.first_byte_index,
                    read_at: wall_clock_timestamp
                        .checked_sub(read_age)
                        .unwrap_or(wall_clock_timestamp),
                }
            })
            .collect();
        Some(SynchronizedOutputTransport {
            terminal_input,
            normalized_bytes: self.buffered_bytes.clone(),
            held_chunk_read_times,
            deadline: self
                .compute_release_delay(monotonic_timestamp)
                .map(|delay| wall_clock_timestamp + delay),
        })
    }

    fn restore_synchronized_output_transport(
        &mut self,
        synchronized_output_transport: SynchronizedOutputTransport,
        monotonic_timestamp: Instant,
        wall_clock_timestamp: SystemTime,
    ) {
        self.buffered_bytes = synchronized_output_transport.normalized_bytes;
        self.held_chunk_starts = synchronized_output_transport
            .held_chunk_read_times
            .iter()
            .map(|held_chunk_read_time| {
                let read_age = wall_clock_timestamp
                    .duration_since(held_chunk_read_time.read_at)
                    .unwrap_or(Duration::ZERO);
                HeldChunkStart {
                    first_byte_index: held_chunk_read_time.first_byte_index,
                    read_instant: monotonic_timestamp
                        .checked_sub(read_age)
                        .unwrap_or(monotonic_timestamp),
                }
            })
            .collect();
        self.deadline = synchronized_output_transport.deadline.map(|deadline| {
            let remaining_duration = deadline
                .duration_since(wall_clock_timestamp)
                .unwrap_or(Duration::ZERO)
                .min(SYNCHRONIZED_OUTPUT_TIMEOUT_DURATION);
            monotonic_timestamp + remaining_duration
        });
    }
}

/// Hand `held_bytes` to `release_bytes`, one run per entry of
/// `held_chunk_starts`, each with the read instant of its chunk.
fn release_held_bytes<F>(
    held_bytes: &[u8],
    held_chunk_starts: &[HeldChunkStart],
    release_bytes: &mut F,
) where
    F: FnMut(ReleasedBytes<'_>),
{
    for (chunk_position, held_chunk_start) in held_chunk_starts.iter().enumerate() {
        let chunk_end_index = held_chunk_starts
            .get(chunk_position + 1)
            .map_or(held_bytes.len(), |next_chunk_start| {
                next_chunk_start.first_byte_index
            });
        release_bytes(ReleasedBytes {
            normalized_bytes: &held_bytes[held_chunk_start.first_byte_index..chunk_end_index],
            read_instant: held_chunk_start.read_instant,
            is_held: true,
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum C1StringKind {
    Dcs,
    Osc,
    Dropped,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
enum C1InputState {
    #[default]
    Ground,
    Escape,
    EscapeIntermediate,
    Csi,
    String(C1StringKind),
    StringEscape(C1StringKind),
}

/// Where a [`C1InputNormalizer`] stands between two bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
struct TerminalInputPosition {
    input_state: C1InputState,
    remaining_utf8_continuation_count: u8,
}

impl TerminalInputPosition {
    fn is_transport_required(&self) -> bool {
        self.input_state != C1InputState::Ground || self.remaining_utf8_continuation_count != 0
    }
}

#[derive(Default)]
struct C1InputNormalizer {
    position: TerminalInputPosition,
    /// Reads the parameters of each control sequence that can hold a
    /// synchronized-output control. It has read every byte of an open control
    /// sequence exactly while `position` stands in one.
    control_sequence_parser: vte::Parser,
}

struct NormalizedTerminalInput<'a> {
    normalized_bytes: Cow<'a, [u8]>,
    synchronized_controls: Vec<LocatedSynchronizedControl>,
}

fn remove_terminal_inert_bytes<'a>(
    input_bytes: &'a [u8],
    terminal_inert_ranges: &[Range<usize>],
) -> Cow<'a, [u8]> {
    if terminal_inert_ranges.is_empty() {
        return Cow::Borrowed(input_bytes);
    }

    let removed_byte_count = terminal_inert_ranges
        .iter()
        .map(std::ops::Range::len)
        .sum::<usize>();
    let mut compacted_bytes = Vec::with_capacity(input_bytes.len() - removed_byte_count);
    let mut input_byte_index = 0;
    for inert_range in terminal_inert_ranges {
        debug_assert!(
            input_byte_index <= inert_range.start
                && inert_range.start <= inert_range.end
                && inert_range.end <= input_bytes.len()
        );
        compacted_bytes.extend_from_slice(&input_bytes[input_byte_index..inert_range.start]);
        input_byte_index = inert_range.end;
    }
    compacted_bytes.extend_from_slice(&input_bytes[input_byte_index..]);
    Cow::Owned(compacted_bytes)
}

fn compute_terminal_byte_offset_without_inert_ranges(
    raw_end_byte_index: usize,
    terminal_inert_ranges: &[Range<usize>],
) -> usize {
    let removed_byte_count = terminal_inert_ranges
        .iter()
        .take_while(|inert_range| inert_range.start < raw_end_byte_index)
        .map(|inert_range| inert_range.end.min(raw_end_byte_index) - inert_range.start)
        .sum::<usize>();
    raw_end_byte_index - removed_byte_count
}

impl C1InputNormalizer {
    /// Read `control_sequence_bytes`, the next bytes of a control sequence, and
    /// return the synchronized-output control that they end.
    fn read_synchronized_control(
        &mut self,
        control_sequence_bytes: &[u8],
    ) -> Option<SynchronizedControl> {
        let mut control_reader = SynchronizedControlReader::default();
        self.control_sequence_parser
            .advance(&mut control_reader, control_sequence_bytes);
        control_reader.synchronized_control
    }

    fn normalize_terminal_input_bytes<'a>(
        &mut self,
        terminal_input_bytes: &'a [u8],
    ) -> NormalizedTerminalInput<'a> {
        let mut normalized_bytes: Option<Vec<u8>> = None;
        let mut synchronized_controls = Vec::new();
        let mut byte_index = 0;
        // Where the open sequence starts among the normalized bytes. `0` for one
        // that an earlier chunk opened.
        let mut sequence_start_index = 0;

        while byte_index < terminal_input_bytes.len() {
            let plain_byte_count =
                self.get_plain_terminal_input_byte_count(&terminal_input_bytes[byte_index..]);
            if plain_byte_count != 0 {
                let plain_bytes = &terminal_input_bytes[byte_index..byte_index + plain_byte_count];
                if self.position.input_state == C1InputState::Csi {
                    self.read_synchronized_control(plain_bytes);
                }
                if let Some(normalized_byte_buffer) = normalized_bytes.as_mut() {
                    normalized_byte_buffer.extend_from_slice(plain_bytes);
                }
                byte_index += plain_byte_count;
                continue;
            }

            if let Some(control_sequence_byte_count) =
                self.find_complete_control_sequence_byte_count(&terminal_input_bytes[byte_index..])
            {
                let control_sequence_bytes =
                    &terminal_input_bytes[byte_index..byte_index + control_sequence_byte_count];
                let control_start_index = normalized_bytes.as_ref().map_or(byte_index, Vec::len);
                self.position.remaining_utf8_continuation_count = 0;
                if let Some(normalized_byte_buffer) = normalized_bytes.as_mut() {
                    normalized_byte_buffer.extend_from_slice(control_sequence_bytes);
                }
                if matches!(control_sequence_bytes.last(), Some(b'h' | b'l')) {
                    if let Some(control) = self.read_synchronized_control(control_sequence_bytes) {
                        synchronized_controls.push(LocatedSynchronizedControl {
                            control,
                            start_index: control_start_index,
                            end_index: control_start_index + control_sequence_byte_count,
                        });
                    }
                }
                byte_index += control_sequence_byte_count;
                continue;
            }

            let terminal_input_byte = terminal_input_bytes[byte_index];
            if terminal_input_byte == ESCAPE_BYTE
                || self.position.input_state == C1InputState::Ground
            {
                sequence_start_index = normalized_bytes.as_ref().map_or(byte_index, Vec::len);
            }
            let is_in_control_sequence = self.position.input_state == C1InputState::Csi;
            let replacement_bytes = self.normalize_terminal_input_byte(terminal_input_byte);
            if let Some(normalized_byte_buffer) = normalized_bytes.as_mut() {
                if let Some(replacement_bytes) = replacement_bytes {
                    normalized_byte_buffer.extend_from_slice(replacement_bytes);
                } else {
                    normalized_byte_buffer.push(terminal_input_byte);
                }
            } else if let Some(replacement_bytes) = replacement_bytes {
                let mut normalized_byte_buffer =
                    Vec::with_capacity(terminal_input_bytes.len().saturating_add(1));
                normalized_byte_buffer.extend_from_slice(&terminal_input_bytes[..byte_index]);
                normalized_byte_buffer.extend_from_slice(replacement_bytes);
                normalized_bytes = Some(normalized_byte_buffer);
            }
            let synchronized_control = if is_in_control_sequence {
                self.read_synchronized_control(&[terminal_input_byte])
            } else if self.position.input_state == C1InputState::Csi {
                self.read_synchronized_control(b"\x1b[")
            } else {
                None
            };
            if let Some(control) = synchronized_control {
                synchronized_controls.push(LocatedSynchronizedControl {
                    control,
                    start_index: sequence_start_index,
                    end_index: normalized_bytes.as_ref().map_or(byte_index + 1, Vec::len),
                });
            }
            byte_index += 1;
        }

        match normalized_bytes {
            Some(normalized_bytes) => NormalizedTerminalInput {
                normalized_bytes: Cow::Owned(normalized_bytes),
                synchronized_controls,
            },
            None => NormalizedTerminalInput {
                normalized_bytes: Cow::Borrowed(terminal_input_bytes),
                synchronized_controls,
            },
        }
    }

    /// The count of leading bytes in `terminal_input_bytes` that cannot change
    /// the normalizer state. `0` while a UTF-8 code point is still open.
    ///
    /// In the ground state that is the complete UTF-8 text before the first
    /// `ESCAPE_BYTE`. Inside a control sequence it is every byte before the
    /// first CAN, SUB, `ESCAPE_BYTE` or final byte (`0x40`–`0x7E`). Example — in
    /// the ground state, `ab\u{e9}\x1b[1m` gives `4`; inside `ESC [`, `38;5;1m`
    /// gives `6`.
    fn get_plain_terminal_input_byte_count(&self, terminal_input_bytes: &[u8]) -> usize {
        if self.position.remaining_utf8_continuation_count != 0 {
            return 0;
        }
        match self.position.input_state {
            C1InputState::Ground => {
                let escape_byte_index = memchr::memchr(ESCAPE_BYTE, terminal_input_bytes)
                    .unwrap_or(terminal_input_bytes.len());
                count_valid_utf8_prefix_bytes(&terminal_input_bytes[..escape_byte_index])
            }
            C1InputState::Csi => terminal_input_bytes
                .iter()
                .position(|terminal_input_byte| {
                    matches!(
                        *terminal_input_byte,
                        CANCEL_BYTE | SUBSTITUTE_BYTE | ESCAPE_BYTE | 0x40..=0x7e
                    )
                })
                .unwrap_or(terminal_input_bytes.len()),
            C1InputState::String(string_kind) => terminal_input_bytes
                .iter()
                .position(|terminal_input_byte| {
                    matches!(
                        *terminal_input_byte,
                        CANCEL_BYTE | SUBSTITUTE_BYTE | ESCAPE_BYTE
                    ) || *terminal_input_byte >= 0x80
                        || (*terminal_input_byte == 0x07
                            && matches!(string_kind, C1StringKind::Osc))
                })
                .unwrap_or(terminal_input_bytes.len()),
            C1InputState::Escape
            | C1InputState::EscapeIntermediate
            | C1InputState::StringEscape(_) => 0,
        }
    }

    /// The byte count of the control sequence that opens
    /// `terminal_input_bytes`, `ESC [` through its final byte (`0x40`–`0x7E`),
    /// while the normalizer stands in the ground state. `None` in any other
    /// state, and when a CAN, SUB or `ESCAPE_BYTE` comes before the final byte
    /// or the bytes end first. Example — in the ground state, `\x1b[38;5;1mab`
    /// gives `Some(9)`, and `\x1b[38;5` gives `None`.
    fn find_complete_control_sequence_byte_count(
        &self,
        terminal_input_bytes: &[u8],
    ) -> Option<usize> {
        if self.position.input_state != C1InputState::Ground {
            return None;
        }
        let [ESCAPE_BYTE, b'[', parameter_bytes @ ..] = terminal_input_bytes else {
            return None;
        };
        let final_byte_index = parameter_bytes.iter().position(|parameter_byte| {
            matches!(
                *parameter_byte,
                CANCEL_BYTE | SUBSTITUTE_BYTE | ESCAPE_BYTE | 0x40..=0x7e
            )
        })?;
        matches!(parameter_bytes[final_byte_index], 0x40..=0x7e).then_some(final_byte_index + 3)
    }

    fn normalize_terminal_input_byte(&mut self, terminal_input_byte: u8) -> Option<&'static [u8]> {
        if matches!(
            self.position.input_state,
            C1InputState::Ground | C1InputState::String(_)
        ) {
            if self.position.remaining_utf8_continuation_count != 0 {
                if (terminal_input_byte & 0xc0) == 0x80 {
                    self.position.remaining_utf8_continuation_count -= 1;
                    return None;
                }
                self.position.remaining_utf8_continuation_count = 0;
            }
            self.position.remaining_utf8_continuation_count = match terminal_input_byte {
                0xc2..=0xdf => 1,
                0xe0..=0xef => 2,
                0xf0..=0xf4 => 3,
                _ => 0,
            };
            if self.position.remaining_utf8_continuation_count != 0 {
                return None;
            }
        } else {
            self.position.remaining_utf8_continuation_count = 0;
        }

        match terminal_input_byte {
            0x90 if matches!(self.position.input_state, C1InputState::Ground) => {
                self.position.input_state = C1InputState::String(C1StringKind::Dcs);
                Some(b"\x1bP")
            }
            0x98 | 0x9e if matches!(self.position.input_state, C1InputState::Ground) => {
                self.position.input_state = C1InputState::String(C1StringKind::Dropped);
                Some(if terminal_input_byte == 0x98 {
                    b"\x1bX"
                } else {
                    b"\x1b^"
                })
            }
            0x9d if matches!(self.position.input_state, C1InputState::Ground) => {
                self.position.input_state = C1InputState::String(C1StringKind::Osc);
                Some(b"\x1b]")
            }
            0x9b if matches!(self.position.input_state, C1InputState::Ground) => {
                self.position.input_state = C1InputState::Csi;
                Some(b"\x1b[")
            }
            0x9f if matches!(self.position.input_state, C1InputState::Ground) => {
                self.position.input_state = C1InputState::String(C1StringKind::Dropped);
                Some(b"\x1b_")
            }
            0x9c if matches!(
                self.position.input_state,
                C1InputState::String(_) | C1InputState::StringEscape(_)
            ) =>
            {
                self.position.input_state = C1InputState::Ground;
                Some(b"\x1b\\")
            }
            _ => {
                self.advance_terminal_input_state(terminal_input_byte);
                None
            }
        }
    }

    fn advance_terminal_input_state(&mut self, terminal_input_byte: u8) {
        self.position.input_state = match self.position.input_state {
            C1InputState::Ground => match terminal_input_byte {
                ESCAPE_BYTE => C1InputState::Escape,
                _ => C1InputState::Ground,
            },
            C1InputState::Escape => Self::advance_escape(terminal_input_byte),
            C1InputState::EscapeIntermediate => match terminal_input_byte {
                CANCEL_BYTE | SUBSTITUTE_BYTE | 0x30..=0x7e => C1InputState::Ground,
                ESCAPE_BYTE => C1InputState::Escape,
                _ => C1InputState::EscapeIntermediate,
            },
            C1InputState::Csi => match terminal_input_byte {
                CANCEL_BYTE | SUBSTITUTE_BYTE => C1InputState::Ground,
                ESCAPE_BYTE => C1InputState::Escape,
                0x40..=0x7e => C1InputState::Ground,
                _ => C1InputState::Csi,
            },
            C1InputState::String(string_kind) => match terminal_input_byte {
                CANCEL_BYTE | SUBSTITUTE_BYTE => C1InputState::Ground,
                ESCAPE_BYTE => C1InputState::StringEscape(string_kind),
                0x07 if matches!(string_kind, C1StringKind::Osc) => C1InputState::Ground,
                _ => C1InputState::String(string_kind),
            },
            C1InputState::StringEscape(string_kind) => match terminal_input_byte {
                CANCEL_BYTE | SUBSTITUTE_BYTE | b'\\' => C1InputState::Ground,
                ESCAPE_BYTE => C1InputState::StringEscape(string_kind),
                _ => C1InputState::String(string_kind),
            },
        };
    }

    fn advance_escape(terminal_input_byte: u8) -> C1InputState {
        match terminal_input_byte {
            CANCEL_BYTE | SUBSTITUTE_BYTE => C1InputState::Ground,
            ESCAPE_BYTE => C1InputState::Escape,
            0x20..=0x2f => C1InputState::EscapeIntermediate,
            0x50 => C1InputState::String(C1StringKind::Dcs),
            0x58 | 0x5e | 0x5f => C1InputState::String(C1StringKind::Dropped),
            0x5b => C1InputState::Csi,
            0x5d => C1InputState::String(C1StringKind::Osc),
            0x30..=0x7e => C1InputState::Ground,
            _ => C1InputState::Escape,
        }
    }
}

/// The most bytes one OSC sequence accumulates. The parser drops every byte
/// past this and dispatches what it holds when the sequence ends.
pub(crate) const OSC_BUFFER_BYTE_CAPACITY: usize = 8 * 1024;

/// What one advance of a pane's parsers produced for the engine's caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalAdvance {
    /// The answers to the device queries (DA, DSR, DECRQM) the advance read,
    /// in order. The caller writes them back into the pane's PTY. Empty when
    /// the advance read no query.
    pub device_query_replies: Vec<u8>,
    /// The program facts the advance read, in the order the program wrote
    /// them, each with the read instant of the chunk that completed it. Empty
    /// when it read none.
    pub program_facts: Vec<TimedProgramFact>,
}

/// A program fact, and the instant koshi read the chunk whose bytes completed
/// it. A fact in bytes that synchronized output held takes the read instant of
/// the chunk that brought those bytes, not the instant of their release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimedProgramFact {
    /// What the program wrote.
    pub program_fact: ProgramFact,
    /// The instant koshi read the chunk.
    pub read_instant: Instant,
}

/// One pane's emulation engine: the byte decoder and the screen model it
/// feeds.
pub struct TerminalEngine {
    /// The VTE state machine. Holds any partial escape sequence or split
    /// UTF-8 code point between [`process_pty_output`](TerminalEngine::process_pty_output) calls.
    parser: vte::Parser<OSC_BUFFER_BYTE_CAPACITY>,
    /// The screen model the parser's decoded actions mutate.
    terminal_state: TerminalState,
    /// The characters the parser printed since its last other action, held
    /// until that action or the end of the bytes one advance reads. Empty
    /// between calls.
    printed_text: String,
    /// The canonical bytes that put another parser where `parser` stands, as
    /// [`get_undecoded_terminal_bytes`](TerminalEngine::get_undecoded_terminal_bytes) describes
    /// them. Eight-bit string controls are stored in their seven-bit `ESC` forms, which the VTE
    /// parser replays.
    undecoded_terminal_bytes: Vec<u8>,
    /// A second parser fed the same bytes as `parser`, driving no screen. It
    /// reports where each sequence ends. One chunk costs one pass over that
    /// chunk, however long the sequence it continues.
    undecoded_parser: vte::Parser<OSC_BUFFER_BYTE_CAPACITY>,
    /// Set while `undecoded_parser` sits on a sequence boundary, where
    /// `get_undecoded_terminal_bytes` holds at most the first bytes of a UTF-8 code point.
    is_at_sequence_boundary: bool,
    /// Set while `undecoded_parser` sits in the body of a string whose bytes
    /// `get_undecoded_terminal_bytes` does not hold: a device control string, a start of string, a
    /// privacy message, an application program command, or any sequence that passed
    /// [`MAX_UNDECODED_BYTE_COUNT`]. `get_undecoded_terminal_bytes` holds the opening bytes of the
    /// first four kinds and nothing of the fifth.
    is_in_string_body: bool,
    /// The raw terminal-image parser that observes the same bytes as the VTE
    /// parser without changing the terminal model.
    graphics_parser: GraphicsParser,
    /// Complete image records and recoverable image errors waiting for the
    /// terminal caller.
    graphics_events: VecDeque<GraphicsEvent>,
    /// Converts 8-bit string controls to the 7-bit forms supported by `vte`.
    terminal_input_normalizer: C1InputNormalizer,
    /// Holds complete top-level DEC synchronized-output groups before either parser sees them.
    synchronized_output: SynchronizedOutput,
    /// The read instant of each program fact the terminal state holds, in the
    /// same order: as many instants as facts.
    program_fact_read_instants: Vec<Instant>,
    /// RGBA bytes held by successful image events.
    queued_graphics_rgba_byte_count: usize,
    /// Number of events dropped after the bounded graphics queue filled.
    dropped_graphics_event_count: usize,
    /// Number of dropped events that were graphics errors.
    dropped_graphics_error_count: usize,
    /// Number of parser advances that changed the title
    /// ([`TerminalState::take_title_change`]).
    title_change_count: u64,
    /// Number of parser advances that changed the reported working directory
    /// ([`TerminalState::take_working_directory_change`]).
    working_directory_change_count: u64,
    /// Reads the bytes `parser` reads, before `parser` reads them, and keeps
    /// the whole text of each OSC whose command is an
    /// [`OscTextCommand`](crate::state::OscTextCommand), each `OSC 7501`
    /// program status sequence, and the `OSC 52` clipboard copies. It keeps a
    /// copy only while it holds a copy limit: from
    /// [`start_reading_clipboard_copies`](Self::start_reading_clipboard_copies),
    /// or from [`update_clipboard_copy_limit`](Self::update_clipboard_copy_limit)
    /// with `Some`, until `update_clipboard_copy_limit` with `None`.
    osc_reader: OscReader,
}

impl TerminalEngine {
    /// An engine for a fresh pane of `pty_size`: an idle parser and a blank
    /// [`TerminalState`].
    pub fn from_pty_size(pty_size: PtySize) -> Self {
        Self::with_scrollback(pty_size, ScrollbackLimit::default())
    }

    /// Like [`from_pty_size`](Self::from_pty_size), with `scrollback_limit` as
    /// the scrollback limit.
    pub fn with_scrollback(pty_size: PtySize, scrollback_limit: ScrollbackLimit) -> Self {
        Self::from_idle_parsers(TerminalState::with_scrollback(pty_size, scrollback_limit))
    }

    /// An engine around `terminal_state` with both parsers idle and nothing held.
    fn from_idle_parsers(terminal_state: TerminalState) -> Self {
        TerminalEngine {
            parser: vte::Parser::<OSC_BUFFER_BYTE_CAPACITY>::new_with_size(),
            terminal_state,
            printed_text: String::new(),
            undecoded_terminal_bytes: Vec::new(),
            undecoded_parser: vte::Parser::<OSC_BUFFER_BYTE_CAPACITY>::new_with_size(),
            is_at_sequence_boundary: true,
            is_in_string_body: false,
            graphics_parser: GraphicsParser::default(),
            graphics_events: VecDeque::new(),
            terminal_input_normalizer: C1InputNormalizer::default(),
            synchronized_output: SynchronizedOutput::default(),
            program_fact_read_instants: Vec::new(),
            queued_graphics_rgba_byte_count: 0,
            dropped_graphics_event_count: 0,
            dropped_graphics_error_count: 0,
            title_change_count: 0,
            working_directory_change_count: 0,
            osc_reader: OscReader::default(),
        }
    }

    /// Feed one chunk of PTY output through the parser into the state, and
    /// return the reply bytes any device queries in the chunk produced —
    /// answers to DA (Device Attributes), DSR (Device Status Report), and
    /// DECRQM (Request Mode) queries the app sent; empty when the chunk held
    /// no query. The caller writes the replies back into the pane's PTY.
    ///
    /// Chunks may split an escape sequence or a UTF-8 code point at any byte; the parser resumes
    /// the partial decode on the next call, and
    /// [`get_undecoded_terminal_bytes`](Self::get_undecoded_terminal_bytes) is set to the canonical
    /// bytes that put another parser where this one now stands. This method drops the
    /// program facts the chunk produced; use [`Self::process_pty_output_at`] when the caller
    /// handles those facts.
    #[must_use = "undelivered replies hang the querying app"]
    pub fn process_pty_output(&mut self, pty_output_bytes: &[u8]) -> Vec<u8> {
        match self.process_pty_output_at(pty_output_bytes, Instant::now()) {
            Some(terminal_advance) => terminal_advance.device_query_replies,
            None => Vec::new(),
        }
    }

    /// Feed one chunk of PTY output, read at `read_instant`, through the
    /// parsers, and take what the advance produced: the device query replies
    /// and the program facts, in the order the program wrote them. Returns
    /// `None`, and takes nothing, when no byte reached the parsers, as while
    /// synchronized output (`CSI ? 2026 h`) holds the chunk. A synchronized
    /// output group's deadline counts from `read_instant`.
    ///
    /// `ESC ] 133 ; C`, then `BEL`, then `ESC ] 133 ; D ; 137` read at `t`
    /// gives `program_facts` `[CommandStarted, Bell, CommandFinished { exit_code:
    /// Some(137) }]`, each at `t`.
    #[must_use = "undelivered replies or program facts are lost"]
    pub fn process_pty_output_at(
        &mut self,
        pty_output_bytes: &[u8],
        read_instant: Instant,
    ) -> Option<TerminalAdvance> {
        let normalized_terminal_input = self
            .terminal_input_normalizer
            .normalize_terminal_input_bytes(pty_output_bytes);
        let mut synchronized_output = mem::take(&mut self.synchronized_output);
        let has_advanced = synchronized_output.process_normalized_bytes(
            &normalized_terminal_input.normalized_bytes,
            &normalized_terminal_input.synchronized_controls,
            read_instant,
            |released_bytes| self.process_released_bytes(&released_bytes),
        );
        self.synchronized_output = synchronized_output;
        has_advanced.then(|| self.take_terminal_advance())
    }

    /// Take the device query replies and the program facts the state holds,
    /// each fact with its read instant.
    fn take_terminal_advance(&mut self) -> TerminalAdvance {
        let program_facts = self.terminal_state.take_program_facts();
        let program_fact_read_instants = mem::take(&mut self.program_fact_read_instants);
        debug_assert_eq!(program_facts.len(), program_fact_read_instants.len());
        TerminalAdvance {
            device_query_replies: self.terminal_state.take_device_query_replies(),
            program_facts: program_facts
                .into_iter()
                .zip(program_fact_read_instants)
                .map(|(program_fact, read_instant)| TimedProgramFact {
                    program_fact,
                    read_instant,
                })
                .collect(),
        }
    }

    /// Feed `released_bytes` to the parsers, and give each program fact they add
    /// the read instant of the bytes. Bytes that no synchronized update held end
    /// the update that the terminal state has open.
    fn process_released_bytes(&mut self, released_bytes: &ReleasedBytes<'_>) {
        if !released_bytes.is_held {
            self.terminal_state.end_synchronized_update();
        }
        self.process_normalized_terminal_bytes(released_bytes.normalized_bytes);
        let program_fact_count = self.terminal_state.get_program_fact_count();
        self.program_fact_read_instants
            .resize(program_fact_count, released_bytes.read_instant);
    }

    fn process_normalized_terminal_bytes(&mut self, normalized_bytes: &[u8]) {
        let graphics_advance = self
            .graphics_parser
            .process_graphics_operations_with_offsets(normalized_bytes);
        let terminal_input =
            remove_terminal_inert_bytes(normalized_bytes, &graphics_advance.terminal_inert_ranges);
        let terminal_bytes = terminal_input.as_ref();
        self.osc_reader.process_terminal_bytes(terminal_bytes);
        self.terminal_state
            .queue_osc_texts(self.osc_reader.take_osc_texts());
        let mut program_status_sequences = self
            .osc_reader
            .take_program_status_sequences()
            .into_iter()
            .peekable();
        let mut parser_byte_index = 0;
        for (graphics_byte_offset, graphics_event) in graphics_advance.completed_graphics_events {
            let graphics_event_end_index = compute_terminal_byte_offset_without_inert_ranges(
                graphics_byte_offset + 1,
                &graphics_advance.terminal_inert_ranges,
            );
            parser_byte_index = self.advance_terminal_parser_to(
                terminal_bytes,
                parser_byte_index,
                graphics_event_end_index,
                &mut program_status_sequences,
            );
            let cursor_position = self.terminal_state.get_active_cursor_position();
            self.process_graphics_operation(graphics_event, cursor_position);
        }
        self.advance_terminal_parser_to(
            terminal_bytes,
            parser_byte_index,
            terminal_bytes.len(),
            &mut program_status_sequences,
        );
        if self.terminal_state.take_title_change() {
            self.title_change_count += 1;
        }
        if self.terminal_state.take_working_directory_change() {
            self.working_directory_change_count += 1;
        }
        self.capture_undecoded_terminal_bytes(terminal_bytes);
    }

    /// Feed `terminal_bytes[parser_byte_index..end_byte_index]` to the VTE
    /// parser, and return the index the parser stands at: `end_byte_index`,
    /// or `parser_byte_index` when that is not before `end_byte_index`.
    ///
    /// Each sequence at the front of `program_status_sequences` whose
    /// `end_byte_index` is at most `end_byte_index` is taken and applied with
    /// [`TerminalState::apply_program_status_sequence`], right after the
    /// parser reads the last byte of that sequence.
    fn advance_terminal_parser_to(
        &mut self,
        terminal_bytes: &[u8],
        mut parser_byte_index: usize,
        end_byte_index: usize,
        program_status_sequences: &mut Peekable<std::vec::IntoIter<ProgramStatusSequence>>,
    ) -> usize {
        while let Some(program_status_sequence) =
            program_status_sequences.next_if(|program_status_sequence| {
                program_status_sequence.end_byte_index <= end_byte_index
            })
        {
            advance_terminal_parser(
                &mut self.parser,
                &mut self.terminal_state,
                &mut self.printed_text,
                &terminal_bytes[parser_byte_index..program_status_sequence.end_byte_index],
            );
            parser_byte_index = program_status_sequence.end_byte_index;
            self.terminal_state.apply_program_status_sequence(
                &program_status_sequence.argument_bytes,
                program_status_sequence.is_bell_terminated,
            );
        }
        if end_byte_index > parser_byte_index {
            advance_terminal_parser(
                &mut self.parser,
                &mut self.terminal_state,
                &mut self.printed_text,
                &terminal_bytes[parser_byte_index..end_byte_index],
            );
            parser_byte_index = end_byte_index;
        }
        parser_byte_index
    }

    /// An engine wrapped around an existing `terminal_state`, with the VTE
    /// parser and the OSC reader fed `terminal_undecoded_bytes` — the bytes that
    /// put a parser where the previous engine's parser stood, from
    /// [`get_undecoded_terminal_bytes`](Self::get_undecoded_terminal_bytes).
    ///
    /// The replay reaches no screen: every action those bytes dispatch is
    /// dropped, and `terminal_state` stays as passed. The replay leaves the parser
    /// and the reader at the previous parser's position, and the rest of a
    /// sequence that was cut in half completes here. Pass an empty slice for a state that was not
    /// carried out of a running engine.
    pub fn from_terminal_state(
        terminal_state: TerminalState,
        terminal_undecoded_bytes: &[u8],
    ) -> Self {
        Self::from_carried_state(
            terminal_state,
            terminal_undecoded_bytes,
            &[],
            GraphicsTransportState::default(),
            None,
            Instant::now(),
            SystemTime::now(),
        )
    }

    /// An engine around `terminal_state` with what a process-image swap carried
    /// from the previous engine restored, at `monotonic_timestamp` and
    /// `wall_clock_timestamp`:
    ///
    /// - the VTE parser and the OSC reader are fed `terminal_undecoded_bytes`,
    ///   as [`from_terminal_state`](Self::from_terminal_state) feeds them;
    /// - the graphics parser is rebuilt from `graphics_transport_state`;
    /// - each of `graphics_events` is queued again, except a
    ///   `GraphicsError::QueueFull`, whose `dropped_event_count` is added to the
    ///   dropped-event count;
    /// - an open synchronized-output group comes back from
    ///   `synchronized_output_transport`.
    pub fn from_carried_state(
        terminal_state: TerminalState,
        terminal_undecoded_bytes: &[u8],
        graphics_events: &[GraphicsEvent],
        graphics_transport_state: GraphicsTransportState,
        synchronized_output_transport: Option<SynchronizedOutputTransport>,
        monotonic_timestamp: Instant,
        wall_clock_timestamp: SystemTime,
    ) -> Self {
        let mut terminal_engine = Self::from_idle_parsers(terminal_state);
        terminal_engine
            .graphics_parser
            .restore_graphics_transport_state(graphics_transport_state);
        let normalized_terminal_input_bytes = terminal_engine
            .terminal_input_normalizer
            .normalize_terminal_input_bytes(terminal_undecoded_bytes)
            .normalized_bytes
            .into_owned();
        terminal_engine
            .parser
            .advance(&mut NoScreen, &normalized_terminal_input_bytes);
        terminal_engine
            .osc_reader
            .process_terminal_bytes(&normalized_terminal_input_bytes);
        terminal_engine.capture_undecoded_terminal_bytes(&normalized_terminal_input_bytes);
        for graphics_event in graphics_events {
            if let Err(GraphicsError::QueueFull {
                dropped_event_count,
            }) = graphics_event
            {
                terminal_engine.dropped_graphics_event_count = terminal_engine
                    .dropped_graphics_event_count
                    .saturating_add(*dropped_event_count);
            } else {
                terminal_engine.enqueue_graphics_event(graphics_event.clone());
            }
        }
        if let Some(synchronized_output_transport) = synchronized_output_transport {
            // The held bytes follow the undecoded ones. An open control sequence
            // starts in either.
            let _ = terminal_engine
                .terminal_input_normalizer
                .normalize_terminal_input_bytes(&synchronized_output_transport.normalized_bytes);
            terminal_engine.terminal_input_normalizer.position =
                synchronized_output_transport.terminal_input;
            terminal_engine
                .synchronized_output
                .restore_synchronized_output_transport(
                    synchronized_output_transport,
                    monotonic_timestamp,
                    wall_clock_timestamp,
                );
        }
        terminal_engine
    }

    /// Take the engine apart and hand back its screen model, dropping the
    /// parser. Read [`get_undecoded_terminal_bytes`](Self::get_undecoded_terminal_bytes),
    /// [`get_graphics_transport_state`](Self::get_graphics_transport_state), and
    /// [`take_graphics_events`](Self::take_graphics_events) first to carry parser positions
    /// and queued image events.
    pub fn into_terminal_state(self) -> TerminalState {
        self.terminal_state
    }

    /// Iterate the queued image records and recoverable image errors in the
    /// order their protocol terminators reached the terminal parser, without
    /// removing them. An event dropped after the bounded queue filled is not
    /// visible here; [`get_dropped_graphics_error_count`](Self::get_dropped_graphics_error_count)
    /// and [`take_graphics_events`](Self::take_graphics_events) report dropped events.
    pub fn list_graphics_events(&self) -> impl Iterator<Item = &GraphicsEvent> {
        self.graphics_events.iter()
    }

    /// Return the number of graphics errors dropped because the event queue
    /// reached its count or image-byte limit.
    pub fn get_dropped_graphics_error_count(&self) -> usize {
        self.dropped_graphics_error_count
    }

    /// Return the number of parser advances that changed the title: an OSC
    /// 0/1/2 naming another title, or a reset that cleared it
    /// ([`TerminalState::take_title_change`]). Read before and after one
    /// chunk, two different values mean that the chunk changed the title: on
    /// a pane titled `htop`, `ESC ] 2 ; vim BEL` adds `1`, and a second
    /// `ESC ] 2 ; vim BEL` adds `0`.
    pub fn get_title_change_count(&self) -> u64 {
        self.title_change_count
    }

    /// Return the number of parser advances that changed the reported working
    /// directory: an OSC 7 naming another host or path
    /// ([`TerminalState::take_working_directory_change`]). Read before and
    /// after one chunk, two different values mean that the chunk changed the
    /// directory.
    pub fn get_working_directory_change_count(&self) -> u64 {
        self.working_directory_change_count
    }

    /// Drain complete image records and recoverable image errors in the order
    /// their protocol terminators reached the terminal parser. When the queue
    /// dropped records, one `QueueFull` report follows the held events.
    ///
    /// A display record is applied to image state before it is made available
    /// to the caller; a malformed or unplaceable record returns a typed error.
    pub fn take_graphics_events(&mut self) -> Vec<GraphicsEvent> {
        let mut graphics_events: Vec<GraphicsEvent> = self.graphics_events.drain(..).collect();
        self.queued_graphics_rgba_byte_count = 0;
        if self.dropped_graphics_event_count != 0 {
            graphics_events.push(Err(GraphicsError::QueueFull {
                dropped_event_count: self.dropped_graphics_event_count,
            }));
            self.dropped_graphics_event_count = 0;
        }
        self.dropped_graphics_error_count = 0;
        graphics_events
    }

    /// The canonical bytes that put another parser where this one stands: one escape
    /// sequence that has no final byte yet, the opening of a string whose body
    /// is still arriving, or the first bytes of a UTF-8 code point. Empty when
    /// the parser sits on a sequence boundary, with one exception: a control
    /// sequence the parser ignores (`ESC [ 3 ? m`) dispatches nothing, and
    /// the scan holds it, and every C0 or C1 control byte after it, until the
    /// next escape byte, printed character, `CAN`, or `SUB`. Replaying it
    /// leaves the parser on a sequence boundary.
    ///
    /// A caller carries these across a process-image swap and hands them to
    /// [`from_terminal_state`](Self::from_terminal_state). Eight-bit string controls are stored
    /// in their seven-bit `ESC` forms.
    ///
    /// Example: the chunk ends with `ESC ] 7 ; file://host/home/user/Proj` →
    /// those bytes, and the pane's reported directory is still whatever the
    /// last finished report set.
    ///
    /// Four string kinds keep only their opening bytes. The parser hands each
    /// body byte straight on or drops it, holding none of it:
    ///
    /// - a device control string — `ESC P q # 0 ; 2 ; 0` → `ESC P q`; a sixel
    ///   image of any size adds nothing here;
    /// - a start of string, `ESC X` — `ESC X hello` → `ESC X`;
    /// - a privacy message, `ESC ^` — `ESC ^ hello` → `ESC ^`;
    /// - an application program command, `ESC _` — `ESC _ G a=T,f=100;<image>`
    ///   → `ESC _`; a kitty graphics image of any size adds nothing here.
    ///
    /// An operating system command keeps its whole body; the parser reads the
    /// body and dispatches it at the terminator. Once any sequence passes
    /// 64 KiB the engine stops holding it and reports empty until it ends. A
    /// swap in that window leaves the next parser on a sequence boundary, and
    /// the rest of the body prints as text.
    ///
    /// An `OSC 7501` that the OSC reader has not finished keeps
    /// `ESC ] 7501 ;` and the argument bytes the reader kept, and the `ESC`
    /// when the reader waits for the `\` of its `ESC \`. Example: the chunk
    /// ends with `ESC ] 7501 ; state=idle ESC` → those bytes, and the next
    /// chunk's `\` finishes the report.
    pub fn get_undecoded_terminal_bytes(&self) -> &[u8] {
        &self.undecoded_terminal_bytes
    }

    /// The complete graphics-parser state needed by a process-image swap, or
    /// `None` while the graphics parser sits in ground state with no open
    /// transfer, wrapper continuation, abandoned transfer, or partial UTF-8.
    ///
    /// Example: a GNU Screen wrapper that ended inside an iTerm2 command
    /// returns a state whose `screen_inner_transport` holds that command's
    /// parser.
    pub fn get_graphics_transport_state(&self) -> Option<GraphicsTransportState> {
        self.graphics_parser.get_graphics_transport_state()
    }

    /// Return the synchronized-output bytes and remaining deadline at the monotonic timestamp.
    pub fn get_synchronized_output_transport(
        &self,
        monotonic_timestamp: Instant,
    ) -> Option<SynchronizedOutputTransport> {
        self.get_synchronized_output_transport_at(monotonic_timestamp, SystemTime::now())
    }

    fn get_synchronized_output_transport_at(
        &self,
        monotonic_timestamp: Instant,
        wall_clock_timestamp: SystemTime,
    ) -> Option<SynchronizedOutputTransport> {
        self.synchronized_output
            .build_synchronized_output_transport(
                monotonic_timestamp,
                wall_clock_timestamp,
                self.terminal_input_normalizer.position,
            )
    }

    /// Return the time until an open synchronized-output group must be released.
    #[must_use]
    pub fn get_next_synchronized_output_delay(
        &self,
        monotonic_timestamp: Instant,
    ) -> Option<Duration> {
        self.synchronized_output
            .compute_release_delay(monotonic_timestamp)
    }

    /// Release an expired synchronized-output group through both terminal
    /// parsers, and take what the release produced, as
    /// [`process_pty_output_at`](Self::process_pty_output_at) does. Returns
    /// `None`, and takes nothing, when no group was due at `monotonic_timestamp`.
    #[must_use = "undelivered replies or program facts are lost"]
    pub fn expire_synchronized_output(
        &mut self,
        monotonic_timestamp: Instant,
    ) -> Option<TerminalAdvance> {
        let mut synchronized_output = mem::take(&mut self.synchronized_output);
        let has_advanced = synchronized_output
            .release_expired_bytes(monotonic_timestamp, |released_bytes| {
                self.process_released_bytes(&released_bytes)
            });
        self.synchronized_output = synchronized_output;
        has_advanced.then(|| self.take_terminal_advance())
    }

    /// Start reading the `OSC 52` clipboard copies in this pane's output, each
    /// of at most `maximum_copy_byte_count` decoded bytes, by the rules of the
    /// module `clipboard_copy`. The OSC reader is replaced by a new one that
    /// keeps copies.
    ///
    /// The new reader reads [`get_undecoded_terminal_bytes`](Self::get_undecoded_terminal_bytes)
    /// first, as the VTE parser of an engine built from them does. A copy or an
    /// OSC text that a process-image swap cut within its first 64 KiB completes
    /// in the next chunk. Example: the previous engine stopped after
    /// `ESC ] 52 ; c ; aG`, and the chunk `k= BEL` gives the copy `hi`.
    pub fn start_reading_clipboard_copies(&mut self, maximum_copy_byte_count: usize) {
        self.terminal_state.set_clipboard_copy_allowed(true);
        let mut osc_reader = OscReader::with_maximum_copy_byte_count(maximum_copy_byte_count);
        osc_reader.process_terminal_bytes(&self.undecoded_terminal_bytes);
        self.osc_reader = osc_reader;
    }

    /// Read the next `OSC 52` clipboard copies of this pane with a limit of
    /// `maximum_copy_byte_count` decoded bytes each, and read no copy with
    /// `None`. The OSC reader keeps where it stands, and an open copy that the
    /// new limit refuses makes no copy.
    ///
    /// Example: after `ESC ] 52 ; c ; aGk= ESC` read with a limit of 1024
    /// bytes, a limit of 2048 bytes, then `\`, gives the copy `hi`. `None`
    /// instead gives no copy.
    pub fn update_clipboard_copy_limit(&mut self, maximum_copy_byte_count: Option<usize>) {
        self.terminal_state
            .set_clipboard_copy_allowed(maximum_copy_byte_count.is_some());
        self.osc_reader.update_clipboard_copy_limit(
            maximum_copy_byte_count.map(ClipboardCopyLimit::with_maximum_copy_byte_count),
        );
    }

    /// Hand back the clipboard copies finished since the last call, in the
    /// order their sequences ended. Empty when the engine reads no copy.
    pub fn take_clipboard_copies(&mut self) -> Vec<ClipboardCopy> {
        self.osc_reader.take_clipboard_copies()
    }

    /// Hand back the clipboard reads finished since the last call, in the
    /// order their sequences ended. Empty when no sequence asked to read the
    /// clipboard.
    pub fn take_clipboard_reads(&mut self) -> Vec<ClipboardRead> {
        self.osc_reader.take_clipboard_reads()
    }

    /// The screen model, for reads (rendering, cursor and mode queries).
    pub fn get_terminal_state(&self) -> &TerminalState {
        &self.terminal_state
    }

    /// Set the shared pixel-to-cell measurement for new image placements and queries.
    pub fn set_cell_size(&mut self, pixel_cell_size: PixelCellSize) {
        self.terminal_state.set_cell_size(pixel_cell_size);
    }

    /// Return the time from `monotonic_timestamp` until the next retained image
    /// animation frame is due. A running animation whose clock has not started
    /// is due at once.
    #[must_use]
    pub fn get_next_image_animation_delay(&self, monotonic_timestamp: Instant) -> Option<Duration> {
        self.terminal_state
            .get_next_image_animation_delay(monotonic_timestamp)
    }

    /// Advance retained image animations to `monotonic_timestamp` and report
    /// whether visible pixels changed. Each animation keeps its own clock: the
    /// first advance after an animation starts running starts that clock at
    /// `monotonic_timestamp`.
    pub fn advance_image_animations(&mut self, monotonic_timestamp: Instant) -> bool {
        self.terminal_state
            .advance_image_animations(monotonic_timestamp)
    }

    /// Resize the terminal state to `pty_size` (see [`TerminalState::resize_terminal_state`]).
    ///
    /// The parser keeps any partial decode: a sequence split across the
    /// resize still completes.
    pub fn resize_terminal_state(&mut self, pty_size: PtySize) {
        self.terminal_state.resize_terminal_state(pty_size);
    }

    fn process_graphics_operation(
        &mut self,
        graphics_result: Result<GraphicsOperation, GraphicsError>,
        cursor_position: (u16, u16),
    ) {
        match graphics_result {
            Ok(GraphicsOperation::Failure {
                image_display,
                graphics_error,
            }) => {
                self.terminal_state
                    .reply_to_kitty_failure(&image_display, &graphics_error);
                self.enqueue_graphics_event(Err(graphics_error));
            }
            Ok(GraphicsOperation::Command(graphics_command)) => {
                if let Err(placement_error) =
                    self.terminal_state.apply_kitty_command(&graphics_command)
                {
                    self.enqueue_graphics_event(Err(GraphicsError::PlacementRejected {
                        protocol: GraphicsProtocol::Kitty,
                        placement_error,
                    }));
                }
            }
            Ok(GraphicsOperation::Image(decoded_image)) => {
                if decoded_image.is_query {
                    self.terminal_state
                        .reply_to_kitty(&decoded_image.display, None, true);
                    return;
                }
                let image_record = ImageRecord {
                    protocol: decoded_image.protocol,
                    image: self
                        .terminal_state
                        .get_or_share_image_pixels(decoded_image.image.into()),
                    animation: decoded_image.animation.map(std::sync::Arc::new),
                    action: decoded_image.action,
                    display: decoded_image.display,
                    anchor: cursor_position,
                };
                let image_rgba_byte_count = image_record.image.rgba_bytes.len();
                let image_protocol = image_record.protocol;
                let placement_result = self.terminal_state.apply_image_record(&image_record);
                let reply_display = if placement_result.is_ok() {
                    self.terminal_state
                        .get_kitty_reply_display(&image_record.display)
                } else {
                    image_record.display.clone()
                };
                self.terminal_state.reply_to_kitty(
                    &reply_display,
                    placement_result.as_ref().err().copied(),
                    image_protocol == GraphicsProtocol::Kitty,
                );
                let graphics_event =
                    placement_result
                        .map(|()| image_record)
                        .map_err(|placement_error| GraphicsError::PlacementRejected {
                            protocol: image_protocol,
                            placement_error,
                        });
                let queued_image_rgba_byte_count = if graphics_event.is_ok() {
                    image_rgba_byte_count
                } else {
                    0
                };
                self.enqueue_graphics_event_with_rgba_byte_count(
                    graphics_event,
                    queued_image_rgba_byte_count,
                );
            }
            Ok(GraphicsOperation::Sixel(sixel_graphic)) => {
                match self
                    .terminal_state
                    .apply_sixel_graphic(sixel_graphic, cursor_position)
                {
                    Ok(Some(image_record)) => {
                        let image_rgba_byte_count = image_record.image.rgba_bytes.len();
                        self.enqueue_graphics_event_with_rgba_byte_count(
                            Ok(image_record),
                            image_rgba_byte_count,
                        );
                    }
                    Ok(None) => {}
                    Err(graphics_error) => self.enqueue_graphics_event(Err(graphics_error)),
                }
            }
            Err(graphics_error) => self.enqueue_graphics_event(Err(graphics_error)),
        }
    }

    fn enqueue_graphics_event(&mut self, graphics_event: GraphicsEvent) {
        let image_rgba_byte_count = match &graphics_event {
            Ok(image_record) => image_record.image.rgba_bytes.len(),
            Err(_) => 0,
        };
        self.enqueue_graphics_event_with_rgba_byte_count(graphics_event, image_rgba_byte_count);
    }

    fn enqueue_graphics_event_with_rgba_byte_count(
        &mut self,
        graphics_event: GraphicsEvent,
        image_rgba_byte_count: usize,
    ) {
        if self.graphics_events.len() == MAX_GRAPHICS_EVENT_COUNT
            || self
                .queued_graphics_rgba_byte_count
                .checked_add(image_rgba_byte_count)
                .is_none_or(|total_rgba_byte_count| total_rgba_byte_count > MAX_IMAGE_BYTE_COUNT)
        {
            self.dropped_graphics_event_count = self.dropped_graphics_event_count.saturating_add(1);
            if graphics_event.is_err() {
                self.dropped_graphics_error_count =
                    self.dropped_graphics_error_count.saturating_add(1);
            }
            return;
        }
        self.queued_graphics_rgba_byte_count += image_rgba_byte_count;
        self.graphics_events.push_back(graphics_event);
    }

    /// Move `undecoded_parser` over `normalized_bytes` and update
    /// [`get_undecoded_terminal_bytes`](Self::get_undecoded_terminal_bytes) from where it stops.
    ///
    /// A parser leaves a sequence boundary only at [`ESCAPE_BYTE`]. The scan drops
    /// what it holds and restarts on a fresh parser at the last `ESCAPE_BYTE` in
    /// `normalized_bytes`; the last sequence opens there and everything before it is
    /// decoded. A chunk with no `ESCAPE_BYTE` carries on from where the previous
    /// chunk stopped: on a sequence boundary it opens no sequence, and the scan
    /// keeps only its unfinished last code point. A sequence spread over many
    /// chunks is read once.
    ///
    /// The scan holds at most [`MAX_UNDECODED_BYTE_COUNT`] bytes of one sequence. Past
    /// that it releases the buffer and holds nothing more until the sequence
    /// ends.
    ///
    /// While the OSC reader is inside an `OSC 7501`, the bytes are the
    /// reader's own, from [`OscReader::serialize_open_program_status_sequence`].
    fn capture_undecoded_terminal_bytes(&mut self, normalized_bytes: &[u8]) {
        let mut normalized_byte_index = 0;
        if let Some(last_escape_byte_index) = memchr::memrchr(ESCAPE_BYTE, normalized_bytes) {
            self.undecoded_parser = vte::Parser::<OSC_BUFFER_BYTE_CAPACITY>::new_with_size();
            self.undecoded_terminal_bytes.clear();
            self.is_at_sequence_boundary = false;
            self.is_in_string_body = false;
            normalized_byte_index = last_escape_byte_index;
        } else if self.is_at_sequence_boundary {
            normalized_byte_index = normalized_bytes.len();
        }
        // Each round runs to the action that ends a sequence or opens the body
        // of a device control string, or to the end of the normalized bytes.
        while normalized_byte_index < normalized_bytes.len() {
            let mut action_probe = ActionProbe::default();
            let consumed_byte_count = self.undecoded_parser.advance_until_terminated(
                &mut action_probe,
                &normalized_bytes[normalized_byte_index..],
            );
            let stop_byte_index = normalized_byte_index + consumed_byte_count;
            if action_probe.is_at_sequence_boundary {
                self.undecoded_terminal_bytes.clear();
                self.is_at_sequence_boundary = true;
                self.is_in_string_body = false;
            } else if !self.is_at_sequence_boundary && !self.is_in_string_body {
                self.undecoded_terminal_bytes
                    .extend_from_slice(&normalized_bytes[normalized_byte_index..stop_byte_index]);
                if is_dropped_string_opening(&self.undecoded_terminal_bytes) {
                    // The opening alone puts another parser inside the body.
                    self.undecoded_terminal_bytes
                        .truncate(STRING_OPENING_BYTE_COUNT);
                    self.is_in_string_body = true;
                } else if self.undecoded_terminal_bytes.len() > MAX_UNDECODED_BYTE_COUNT {
                    // A fresh `Vec` frees the buffer's capacity.
                    self.undecoded_terminal_bytes = Vec::new();
                    self.is_in_string_body = true;
                } else {
                    self.is_in_string_body = action_probe.is_string_started;
                }
            }
            normalized_byte_index = stop_byte_index;
        }
        if self.is_at_sequence_boundary {
            // Only the first bytes of a UTF-8 code point can be left over.
            let code_point_trailing_start_index = normalized_bytes
                .len()
                .saturating_sub(CODE_POINT_TAIL_BYTE_COUNT);
            self.undecoded_terminal_bytes
                .extend_from_slice(&normalized_bytes[code_point_trailing_start_index..]);
            let incomplete_byte_count =
                find_incomplete_utf8_code_point_bytes(&self.undecoded_terminal_bytes).len();
            let decoded_byte_count = self.undecoded_terminal_bytes.len() - incomplete_byte_count;
            self.undecoded_terminal_bytes.drain(..decoded_byte_count);
        }
        if let Some(program_status_sequence_bytes) =
            self.osc_reader.serialize_open_program_status_sequence()
        {
            self.undecoded_terminal_bytes = program_status_sequence_bytes;
        }
    }
}

/// Feed `terminal_bytes` through `parser` into `terminal_state`, handing each
/// run of printed characters to the state at once. `printed_text` holds a run
/// until it ends, and is empty again on return.
pub(crate) fn advance_terminal_parser(
    parser: &mut vte::Parser<OSC_BUFFER_BYTE_CAPACITY>,
    terminal_state: &mut TerminalState,
    printed_text: &mut String,
    terminal_bytes: &[u8],
) {
    let mut print_run_collector = PrintRunCollector {
        terminal_state,
        printed_text,
    };
    parser.advance(&mut print_run_collector, terminal_bytes);
    print_run_collector.print_collected_text();
}

/// A [`vte::Perform`] that collects each run of printed characters and hands
/// it to [`TerminalState::print_text`] before the next other action reaches
/// the state. Every other action goes to the state as it comes.
struct PrintRunCollector<'a> {
    /// The screen model every action reaches.
    terminal_state: &'a mut TerminalState,
    /// The characters printed since the last other action.
    printed_text: &'a mut String,
}

impl PrintRunCollector<'_> {
    /// Hand the collected characters to the state, and empty `printed_text`.
    fn print_collected_text(&mut self) {
        if !self.printed_text.is_empty() {
            self.terminal_state.print_text(self.printed_text);
            self.printed_text.clear();
        }
    }
}

impl vte::Perform for PrintRunCollector<'_> {
    fn print(&mut self, character: char) {
        self.printed_text.push(character);
    }

    fn execute(&mut self, control_byte: u8) {
        self.print_collected_text();
        self.terminal_state.execute(control_byte);
    }

    fn hook(
        &mut self,
        dcs_parameters: &vte::Params,
        intermediates: &[u8],
        should_ignore: bool,
        action: char,
    ) {
        self.print_collected_text();
        self.terminal_state
            .hook(dcs_parameters, intermediates, should_ignore, action);
    }

    fn put(&mut self, dcs_byte: u8) {
        self.print_collected_text();
        self.terminal_state.put(dcs_byte);
    }

    fn unhook(&mut self) {
        self.print_collected_text();
        self.terminal_state.unhook();
    }

    fn osc_dispatch(&mut self, osc_parameters: &[&[u8]], is_bell_terminated: bool) {
        self.print_collected_text();
        self.terminal_state
            .osc_dispatch(osc_parameters, is_bell_terminated);
    }

    fn csi_dispatch(
        &mut self,
        csi_parameters: &vte::Params,
        intermediates: &[u8],
        should_ignore: bool,
        action: char,
    ) {
        self.print_collected_text();
        self.terminal_state
            .csi_dispatch(csi_parameters, intermediates, should_ignore, action);
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], should_ignore: bool, final_byte: u8) {
        self.print_collected_text();
        self.terminal_state
            .esc_dispatch(intermediates, should_ignore, final_byte);
    }
}

/// A [`vte::Perform`] that drops every action. Replaying carried bytes through
/// it moves a parser without touching a screen.
struct NoScreen;

impl vte::Perform for NoScreen {}

/// A [`vte::Perform`] that records two things: whether an action put the
/// parser back on a sequence boundary, and whether the parser opened a device
/// control string. It touches no screen.
///
/// Every action listed here leaves the parser on a sequence boundary, as long
/// as the bytes scanned hold no [`ESCAPE_BYTE`] past their first byte: `ESCAPE_BYTE`
/// alone ends an operating system command or a device control string into the
/// next sequence instead of into the ground state.
#[derive(Default)]
struct ActionProbe {
    /// Set when an action put the parser back on a sequence boundary.
    is_at_sequence_boundary: bool,
    /// Set when the parser opened a device control string.
    is_string_started: bool,
}

impl vte::Perform for ActionProbe {
    fn print(&mut self, _character: char) {
        self.is_at_sequence_boundary = true;
    }

    fn execute(&mut self, control_byte: u8) {
        if control_byte == CANCEL_BYTE || control_byte == SUBSTITUTE_BYTE {
            self.is_at_sequence_boundary = true;
        }
    }

    fn hook(
        &mut self,
        _dcs_parameters: &vte::Params,
        _intermediates: &[u8],
        _should_ignore: bool,
        _action: char,
    ) {
        self.is_string_started = true;
    }

    fn unhook(&mut self) {
        self.is_at_sequence_boundary = true;
    }

    fn osc_dispatch(&mut self, _osc_parameters: &[&[u8]], _is_bell_terminated: bool) {
        self.is_at_sequence_boundary = true;
    }

    fn csi_dispatch(
        &mut self,
        _csi_parameters: &vte::Params,
        _intermediates: &[u8],
        _should_ignore: bool,
        _action: char,
    ) {
        self.is_at_sequence_boundary = true;
    }

    fn esc_dispatch(&mut self, _intermediates: &[u8], _should_ignore: bool, _final_byte: u8) {
        self.is_at_sequence_boundary = true;
    }

    /// Stops [`vte::Parser::advance_until_terminated`] at each sequence
    /// boundary and at the start of a device control string body.
    fn terminated(&self) -> bool {
        self.is_at_sequence_boundary || self.is_string_started
    }
}

/// True when `input_bytes` opens a start of string, a privacy message or an
/// application program command: `ESC X`, `ESC ^` or `ESC _`. The parser reads
/// the body of each one and keeps none of it.
fn is_dropped_string_opening(input_bytes: &[u8]) -> bool {
    matches!(
        input_bytes,
        [
            ESCAPE_BYTE,
            START_OF_STRING_BYTE | PRIVACY_MESSAGE_BYTE | APPLICATION_COMMAND_BYTE,
            ..
        ]
    )
}

/// The bytes at the end of `input_bytes` that begin a UTF-8 code point without
/// completing it, or empty when the last code point is whole.
fn find_incomplete_utf8_code_point_bytes(input_bytes: &[u8]) -> &[u8] {
    let mut incomplete_bytes =
        &input_bytes[input_bytes.len().saturating_sub(CODE_POINT_TAIL_BYTE_COUNT)..];
    loop {
        let Err(utf8_error) = std::str::from_utf8(incomplete_bytes) else {
            return &[];
        };
        let Some(invalid_byte_count) = utf8_error.error_len() else {
            return &incomplete_bytes[utf8_error.valid_up_to()..];
        };
        incomplete_bytes = &incomplete_bytes[utf8_error.valid_up_to() + invalid_byte_count..];
    }
}

#[cfg(test)]
mod tests;
