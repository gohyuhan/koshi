//! The stand-in viewer and clipboard tools: the koshi program run under the
//! name of a tool, through a link in the folder of stand-ins that a session
//! puts first on the `PATH` of its panes.
//!
//! The stand-ins for `xdg-open`, `x-www-browser`, `www-browser` and `open`
//! send the targets they open to the pane's receiving terminal through the
//! session's `OpenOnViewer` request. A call they do not read, a session that
//! gives no answer, and a `HandledLocally`, `NoReceivingTerminal` or
//! `AmbiguousReceivingTerminal` refusal run the real tool when one is
//! installed. Another refusal prints the reason and exits with code 1 without
//! running the real tool. Without a real tool the stand-in prints the reason
//! or the unknown flag, and exits with code 1; a call with no target prints
//! that no real tool exists and exits with code 127.
//!
//! A program in a pane that runs `pbcopy`, `xclip`, `xsel` or `wl-copy` runs
//! the stand-in. The stand-in reads the arguments as the real tool reads them
//! ([`parse_clipboard_tool_call`](crate::viewer_tool::parse_clipboard_tool_call)):
//!
//! - A copy of text goes to the pane's session part by part, as standard
//!   input is read
//!   ([`open_clipboard_copy_exchange`](koshi_link::ipc_client::open_clipboard_copy_exchange)).
//!   The copy goes to the pane's operator, or, with no operator, to the one
//!   client attached to its session when the session holds exactly one. A
//!   recipient on another machine, or on this machine when the stand-in found
//!   no real tool, takes the copy and writes its own clipboard. A recipient on
//!   this machine with a real tool gets it through the real tool. The
//!   stand-in runs the real tool with the same arguments and the same input
//!   whenever one exists. When a terminal took the copy, the stand-in hides
//!   the real tool's error text and exits with code 0, also when no real tool
//!   exists. Otherwise the stand-in exits with the real tool's exit code. When
//!   the session refuses the copy and no real tool exists, the stand-in prints
//!   the reason and exits with code 1. The stand-in holds every byte it read
//!   for the real tool: at most `max-copy-bytes` plus one part and one byte
//!   while the session takes the parts. The bytes of a copy pick no type:
//!   `pbcopy` input that starts with `{\rtf`, which the real `pbcopy` keeps as
//!   rich text, goes to the session as its RTF source.
//! - A plain-text read such as `xclip -o` runs `koshi paste` and its
//!   `ClipboardRead` request. The session refuses a read of any selection
//!   other than the clipboard. When the receiving terminal refuses the read
//!   or cannot receive it, the stand-in prints the text the session kept from
//!   its last pane copy ([`run_stand_in_paste_command_with_targets`](crate::paste::run_stand_in_paste_command_with_targets)).
//! - Every other call runs the real tool in place of the stand-in, with
//!   standard input untouched: a clear, a copy whose arguments name another
//!   type than plain text, such as `xclip -target image/png`, and every
//!   argument the stand-in does not read.
//!
//! Example: `printf hi | xclip -selection clipboard` in a pane whose operator
//! is a terminal on another machine puts `hi` on that terminal's clipboard
//! and runs a real `xclip` when one exists. The stand-in exits with code 0
//! and hides the real `xclip`'s error text. When no real `xclip` exists and
//! the operator on this machine has disconnected, the stand-in prints `koshi:
//! xclip: <label> left the session` and exits with code 1.

use std::ffi::{OsStr, OsString};
use std::io::{IsTerminal, Read, StdinLock, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, ExitCode, Stdio};
use std::time::Duration;

use koshi_core::notification::end_sentence;
use koshi_host::program_path::resolve_program_path;
use koshi_host::viewer_tools::{find_real_viewer_tool, CLIPBOARD_TOOL_NAMES, VIEWER_TOOL_NAMES};
use koshi_ipc::protocol::{
    ViewerOpenOptions, ViewerOpenOutcome, ViewerOpenRefusal, MAX_CLIPBOARD_COPY_PART_BYTE_COUNT,
};
use koshi_link::error::CliError;
use koshi_link::in_session::InSessionContext;
use koshi_link::ipc_client::{
    is_ended_by_image_replacement, open_clipboard_copy_exchange, submit_in_session_open_on_viewer,
    ClipboardCopyAnswer, SERVER_ANSWER_TIMEOUT_DURATION,
};
use koshi_link::process::exec_and_keep_ignoring_sigpipe;

use crate::viewer_open::{build_viewer_open_target, format_viewer_open_refusal};

#[cfg(test)]
mod tests;

/// The exit code of a stand-in that finds no real tool on `PATH`: 127, the
/// code a shell gives for a command it does not find.
const MISSING_CLIPBOARD_TOOL_EXIT_CODE: u8 = 127;

/// The exit code of a stand-in whose real tool does not start: 126, the code a
/// shell gives for a command it finds and cannot run.
const UNSTARTABLE_CLIPBOARD_TOOL_EXIT_CODE: u8 = 126;

/// The most bytes of standard input that one read passes on to the real tool
/// once the bytes the stand-in held are written: 65536.
const PASSED_INPUT_CHUNK_BYTE_COUNT: usize = 64 * 1024;

/// Every option `xclip` reads, as the option table of `xclip.c` lists them.
const XCLIP_OPTION_NAMES: [&str; 18] = [
    "-loops",
    "-display",
    "-selection",
    "-filter",
    "-in",
    "-out",
    "-version",
    "-help",
    "-silent",
    "-quiet",
    "-verbose",
    "-debug",
    "-noutf8",
    "-target",
    "-alt-text",
    "-rmlastnl",
    "-sensitive",
    "-wait",
];

/// What one run of a stand-in clipboard tool does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardToolCall {
    /// Copy text to the selections `clipboard_targets` names, in `OSC 52`
    /// spelling: `c` for the clipboard, `p` for the primary selection, and `q`
    /// for the secondary selection.
    Copy {
        /// The `OSC 52` targets of the selection the real tool sets.
        clipboard_targets: &'static str,
        /// Where the text of the copy comes from.
        copy_source: CopySource,
    },
    /// Read the selections `clipboard_targets` names from the receiving
    /// terminal through `koshi paste`.
    Read {
        /// The `OSC 52` targets of the selection the real tool reads.
        clipboard_targets: &'static str,
    },
    /// Run the real tool with the same arguments, and with standard input
    /// untouched.
    PassThrough,
}

/// Where the text of a copy comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CopySource {
    /// Every byte of standard input.
    StandardInput {
        /// One `\n` at the very end of the input stays out of the copy.
        should_trim_last_newline: bool,
    },
    /// The words given as arguments, joined by one space each: `wl-copy hi
    /// there` copies `hi there`.
    ArgumentText(String),
}

/// The tool this process runs as: the name in [`VIEWER_TOOL_NAMES`] or
/// [`CLIPBOARD_TOOL_NAMES`] that is the file name of the program path
/// ([`resolve_program_path`]). `None` for every other file name, and when the
/// program path cannot be read.
///
/// Example: the program path `/run/koshi/session-<uuid>.viewer-tools/xclip`
/// gives `xclip`, and `/usr/local/bin/koshi` gives `None`.
#[must_use]
pub fn find_invoked_viewer_tool() -> Option<&'static str> {
    let program_path = resolve_program_path().ok()?;
    let program_file_name = program_path.file_name()?;
    VIEWER_TOOL_NAMES
        .iter()
        .chain(CLIPBOARD_TOOL_NAMES.iter())
        .copied()
        .find(|tool_name| program_file_name == OsStr::new(tool_name))
}

/// Run as the stand-in for `tool_name`, a name that
/// [`find_invoked_viewer_tool`] gives, and hand back the exit code.
///
/// A clipboard tool runs [`run_clipboard_tool`]. A viewer tool runs
/// [`run_open_tool`].
#[must_use]
pub fn run_viewer_tool(tool_name: &str) -> ExitCode {
    if CLIPBOARD_TOOL_NAMES.contains(&tool_name) {
        return run_clipboard_tool(tool_name);
    }
    run_open_tool(tool_name)
}

/// Run as the stand-in for `tool_name`, a name in [`CLIPBOARD_TOOL_NAMES`],
/// with this process's arguments and standard input, and hand back the exit
/// code.
///
/// 1. The arguments are read by [`parse_clipboard_tool_call`]. An argument
///    that is not UTF-8 makes the call a pass-through.
/// 2. A pass-through runs the real tool in place of this process, with
///    standard input untouched.
/// 3. A copy goes to the session that the pane's `KOSHI_*` variables name,
///    part by part: standard input as it is read, in parts of up to
///    [`MAX_CLIPBOARD_COPY_PART_BYTE_COUNT`] bytes, or the argument text.
///    When the session did not take the whole copy and did not refuse it, the
///    stand-in runs the real tool when one exists and exits with its exit
///    code. When a terminal took the whole copy, the stand-in runs the real
///    tool when one exists, hides its error text, and exits with code 0. When
///    the session refused the copy, the stand-in runs the real tool when one
///    exists and exits with its exit code; with no real tool it prints the
///    refusal reason and exits with code 1. When the session took the whole
///    copy and gave no answer, the stand-in prints that failure and exits with
///    code 1, and the real tool does not run.
/// 4. The real tool of a copy of standard input reads every byte the stand-in
///    read, before any newline was trimmed, then the rest of standard input.
///    The stand-in exits with the real tool's exit code, or with 128 plus the
///    number of the signal that ended it. The real tool of a copy of argument
///    text runs in place of this process unless a terminal took the copy; then
///    the stand-in waits for it and exits with code 0.
/// 5. A failed read of standard input prints the failure and exits with
///    code 1, also after the real tool ran.
///
/// The real tool is the first `tool_name` that [`find_real_viewer_tool`]
/// finds on this process's `PATH`. When it finds none and the session did not
/// take or refuse the copy, the stand-in prints a message and exits with code
/// 127. A real tool that does not start prints the failure, and the
/// stand-in exits with code 126.
#[must_use]
pub fn run_clipboard_tool(tool_name: &str) -> ExitCode {
    let mut invocation_arguments = std::env::args_os();
    let invoked_name = invocation_arguments
        .next()
        .unwrap_or_else(|| OsString::from(tool_name));
    let tool_arguments: Vec<OsString> = invocation_arguments.collect();
    let tool_argument_texts: Option<Vec<&str>> = tool_arguments
        .iter()
        .map(|tool_argument| tool_argument.to_str())
        .collect();
    let clipboard_tool_call = match tool_argument_texts {
        Some(tool_argument_texts) => parse_clipboard_tool_call(
            tool_name,
            &tool_argument_texts,
            std::io::stdin().is_terminal(),
            std::io::stdout().is_terminal(),
        ),
        None => ClipboardToolCall::PassThrough,
    };
    if let ClipboardToolCall::Read { clipboard_targets } = clipboard_tool_call {
        if let Ok(Some(_)) = InSessionContext::from_env() {
            return match crate::paste::run_stand_in_paste_command_with_targets(clipboard_targets) {
                Ok(()) => ExitCode::SUCCESS,
                Err(paste_error) => {
                    eprintln!(
                        "{}",
                        end_sentence(&format!("koshi: {tool_name}: {paste_error}"))
                    );
                    ExitCode::FAILURE
                }
            };
        }
        return run_real_clipboard_tool(tool_name, &invoked_name, &tool_arguments, None, false);
    }
    let ClipboardToolCall::Copy {
        clipboard_targets,
        copy_source,
    } = clipboard_tool_call
    else {
        return run_real_clipboard_tool(tool_name, &invoked_name, &tool_arguments, None, false);
    };
    let has_local_clipboard_tool =
        find_real_viewer_tool(tool_name, std::env::var_os("PATH").as_deref()).is_some();
    match copy_source {
        CopySource::ArgumentText(argument_text) => {
            let mut copy_input = CopyInput::from_input_reader(argument_text.as_bytes(), false);
            let copy_routing = match route_copy_input(
                &mut copy_input,
                clipboard_targets,
                has_local_clipboard_tool,
            ) {
                Ok(copy_routing) => copy_routing,
                Err(read_error) => {
                    eprintln!(
                        "{}",
                        end_sentence(&format!("koshi: {tool_name}: {read_error}"))
                    );
                    return ExitCode::FAILURE;
                }
            };
            finish_clipboard_copy(
                tool_name,
                &invoked_name,
                &tool_arguments,
                None,
                has_local_clipboard_tool,
                copy_routing,
            )
        }
        CopySource::StandardInput {
            should_trim_last_newline,
        } => {
            let mut copy_input =
                CopyInput::from_input_reader(std::io::stdin().lock(), should_trim_last_newline);
            let copy_routing = match route_copy_input(
                &mut copy_input,
                clipboard_targets,
                has_local_clipboard_tool,
            ) {
                Ok(copy_routing) => copy_routing,
                Err(read_error) => {
                    eprintln!(
                        "{}",
                        end_sentence(&format!(
                            "koshi: {tool_name}: reading standard input failed: {read_error}"
                        ))
                    );
                    return ExitCode::FAILURE;
                }
            };
            finish_clipboard_copy(
                tool_name,
                &invoked_name,
                &tool_arguments,
                Some(copy_input),
                has_local_clipboard_tool,
                copy_routing,
            )
        }
    }
}

/// Finish a copy whose input read gave `copy_routing`.
fn finish_clipboard_copy(
    tool_name: &str,
    invoked_name: &OsStr,
    tool_arguments: &[OsString],
    copy_input: Option<CopyInput<StdinLock<'static>>>,
    has_local_clipboard_tool: bool,
    copy_routing: CopyRouting,
) -> ExitCode {
    match copy_routing {
        CopyRouting::TookByTerminal => {
            run_real_clipboard_tool(tool_name, invoked_name, tool_arguments, copy_input, true)
        }
        CopyRouting::NotTakenByTerminal { reason } => {
            if has_local_clipboard_tool {
                return run_real_clipboard_tool(
                    tool_name,
                    invoked_name,
                    tool_arguments,
                    copy_input,
                    false,
                );
            }
            eprintln!("{}", end_sentence(&format!("koshi: {tool_name}: {reason}")));
            ExitCode::FAILURE
        }
        CopyRouting::Refused { refusal } => {
            if has_local_clipboard_tool {
                return run_real_clipboard_tool(
                    tool_name,
                    invoked_name,
                    tool_arguments,
                    copy_input,
                    false,
                );
            }
            eprintln!(
                "{}",
                end_sentence(&format!(
                    "koshi: {tool_name}: {}",
                    format_copy_refusal(&refusal)
                ))
            );
            ExitCode::FAILURE
        }
        CopyRouting::Unanswered(unanswered_error) => {
            eprintln!(
                "{}",
                end_sentence(&format!("koshi: {tool_name}: {unanswered_error}"))
            );
            ExitCode::FAILURE
        }
    }
}

/// The message for a refused clipboard copy.
fn format_copy_refusal(refusal: &koshi_ipc::protocol::ClipboardCopyRefusal) -> String {
    use koshi_ipc::protocol::ClipboardCopyRefusal;
    match refusal {
        ClipboardCopyRefusal::PaneClipboardWritesDisabled => {
            "pane clipboard writes are disabled".to_owned()
        }
        ClipboardCopyRefusal::CopyTooLarge {
            maximum_copy_byte_count,
        } => format!("the copy is larger than max-copy-bytes ({maximum_copy_byte_count} bytes)"),
        ClipboardCopyRefusal::PaneNotFound => "the pane is gone".to_owned(),
        ClipboardCopyRefusal::OperatorLeft { client_label } => {
            format!("{client_label} left the session")
        }
        ClipboardCopyRefusal::NoReceivingTerminal => {
            "no attached terminal can receive the copy".to_owned()
        }
        ClipboardCopyRefusal::SeveralReceivingTerminals => {
            "several terminals are attached and no operator is recorded".to_owned()
        }
        ClipboardCopyRefusal::ViewerClipboardWritesDisabled { client_label } => {
            format!("{client_label} takes no copies from this machine. Set `allow-clipboard-writes` in koshi.kdl on the machine of that terminal")
        }
        ClipboardCopyRefusal::ReceivingTerminalRefused { client_label } => {
            format!("{client_label} did not take the clipboard copy")
        }
    }
}

/// The bytes of a copy, read from `input_reader` part by part
/// ([`CopyInput::read_next_copy_part`]). Every byte read stays in
/// `read_input_bytes` until the copy ends. While the session takes the
/// parts, that is at most `max-copy-bytes` plus one part and one byte.
struct CopyInput<InputReader> {
    /// Where the copy comes from: the stand-in's standard input, or the
    /// argument text.
    input_reader: InputReader,
    /// Every byte read from `input_reader`, in order.
    read_input_bytes: Vec<u8>,
    /// How many bytes at the front of `read_input_bytes` went out in parts.
    sent_byte_count: usize,
    /// How many bytes at the front of `read_input_bytes` are whole UTF-8
    /// characters.
    utf8_byte_count: usize,
    /// Whether `input_reader` reported its end.
    is_input_ended: bool,
    /// Whether the last part leaves out one `\n` that ends the input.
    should_trim_last_newline: bool,
}

impl<InputReader: Read> CopyInput<InputReader> {
    /// A copy from `input_reader` with nothing read yet. With
    /// `should_trim_last_newline`, the last part leaves out one `\n` that ends
    /// the input.
    fn from_input_reader(input_reader: InputReader, should_trim_last_newline: bool) -> Self {
        CopyInput {
            input_reader,
            read_input_bytes: Vec::new(),
            sent_byte_count: 0,
            utf8_byte_count: 0,
            is_input_ended: false,
            should_trim_last_newline,
        }
    }

    /// Read the next part of the copy, and hand it back with whether it is
    /// the last part.
    ///
    /// The read goes on until [`MAX_CLIPBOARD_COPY_PART_BYTE_COUNT`] + 1 bytes
    /// wait behind the parts handed back before, or until the input ends.
    /// While more than [`MAX_CLIPBOARD_COPY_PART_BYTE_COUNT`] bytes wait, the
    /// part is the first [`MAX_CLIPBOARD_COPY_PART_BYTE_COUNT`] of them.
    /// Otherwise the input has ended, and the part is every byte that waits,
    /// less one `\n` that ends the input while `should_trim_last_newline`, and
    /// it is the last part.
    ///
    /// Example: the input `hi\n` with `should_trim_last_newline` gives the
    /// last part `hi`. An input of 12582748 bytes gives a part of 12582747
    /// bytes, then a last part of 1 byte.
    ///
    /// `Ok(None)` when the bytes read are not UTF-8: a byte that starts or
    /// continues no UTF-8 character, or, once the input has ended, a
    /// character cut off at the end. A character cut by the end of a part is
    /// whole once the next bytes are read.
    ///
    /// # Errors
    /// A read of `input_reader` that fails.
    fn read_next_copy_part(&mut self) -> std::io::Result<Option<(&[u8], bool)>> {
        let wanted_byte_count = self.sent_byte_count + MAX_CLIPBOARD_COPY_PART_BYTE_COUNT + 1;
        if !self.is_input_ended && self.read_input_bytes.len() < wanted_byte_count {
            let missing_byte_count = wanted_byte_count - self.read_input_bytes.len();
            let read_byte_count = (&mut self.input_reader)
                .take(missing_byte_count as u64)
                .read_to_end(&mut self.read_input_bytes)?;
            self.is_input_ended = read_byte_count < missing_byte_count;
        }
        match std::str::from_utf8(&self.read_input_bytes[self.utf8_byte_count..]) {
            Ok(_) => self.utf8_byte_count = self.read_input_bytes.len(),
            Err(utf8_error) if utf8_error.error_len().is_none() && !self.is_input_ended => {
                self.utf8_byte_count += utf8_error.valid_up_to();
            }
            Err(_) => return Ok(None),
        }
        let part_start_index = self.sent_byte_count;
        if self.read_input_bytes.len() - part_start_index > MAX_CLIPBOARD_COPY_PART_BYTE_COUNT {
            self.sent_byte_count += MAX_CLIPBOARD_COPY_PART_BYTE_COUNT;
            let copy_part = &self.read_input_bytes[part_start_index..self.sent_byte_count];
            return Ok(Some((copy_part, false)));
        }
        self.sent_byte_count = self.read_input_bytes.len();
        let mut last_copy_part = &self.read_input_bytes[part_start_index..];
        if self.should_trim_last_newline {
            last_copy_part = last_copy_part.strip_suffix(b"\n").unwrap_or(last_copy_part);
        }
        Ok(Some((last_copy_part, true)))
    }

    /// Hand the parts out again from the first byte read: the next
    /// [`read_next_copy_part`](Self::read_next_copy_part) gives the first part
    /// again, from the bytes already read.
    ///
    /// Example: an input of 12582748 bytes whose first part went out gives
    /// the part of 12582747 bytes again, then the last part of 1 byte.
    fn rewind_copy_parts(&mut self) {
        self.sent_byte_count = 0;
    }

    /// Write every byte read, then each byte that `input_reader` still gives
    /// until its end, to `real_tool_input`, and drop the bytes read once they
    /// are written. A write that fails ends the writing, and so does a read
    /// that fails.
    ///
    /// Example: after the part `hi` of the input `hi\n`, the real tool reads
    /// `hi\n`.
    ///
    /// # Errors
    /// A read of `input_reader` that fails. A write that fails is no error.
    fn write_whole_input(self, real_tool_input: &mut impl Write) -> std::io::Result<()> {
        let CopyInput {
            mut input_reader,
            read_input_bytes,
            is_input_ended,
            ..
        } = self;
        if real_tool_input.write_all(&read_input_bytes).is_err() || is_input_ended {
            return Ok(());
        }
        drop(read_input_bytes);
        let mut passed_input_bytes = vec![0; PASSED_INPUT_CHUNK_BYTE_COUNT];
        loop {
            let read_byte_count = match input_reader.read(&mut passed_input_bytes) {
                Ok(0) => return Ok(()),
                Ok(read_byte_count) => read_byte_count,
                Err(read_error) if read_error.kind() == std::io::ErrorKind::Interrupted => {
                    continue;
                }
                Err(read_error) => return Err(read_error),
            };
            if real_tool_input
                .write_all(&passed_input_bytes[..read_byte_count])
                .is_err()
            {
                return Ok(());
            }
        }
    }
}

/// What the stand-in for `tool_name` does with `tool_arguments`, the
/// arguments after the program name, read as the real tool reads them.
/// `is_stdin_terminal` and `is_stdout_terminal` say whether standard input and
/// standard output are terminals: `xclip` and `xsel` choose between a copy and
/// a read with them.
///
/// Each tool makes a [`ClipboardToolCall::Copy`] for a copy call, a
/// [`ClipboardToolCall::Read`] for a plain-text read call, and a
/// [`ClipboardToolCall::PassThrough`] for every other call. A plain text type
/// is `text/plain`, `text/plain;charset=utf-8`, `UTF8_STRING`, `STRING` or
/// `TEXT`, spelled exactly so.
///
/// - `pbcopy`: no argument, or `-pboard general`. The target is `c`.
/// - `pbpaste`: no argument, `-Prefer txt`, or `-pboard general`, in any
///   order. The target is `c`.
/// - `wl-copy`: options come first, then the words to copy. Words make the
///   argument text, and no words read standard input. The target is `c`.
///   The other options are `-n`/`--trim-newline` (trims the last newline of
///   standard input), `-f`/`--foreground`, `-s`/`--seat` with its value, and
///   `-t`/`--type` with a plain text type. `--` ends the options, and
///   `--seat=<seat>` and `--type=<type>` give the value in the same argument.
///   `-o`/`--paste-once` and an argument that starts with `-` after the first
///   word pass through.
/// - `wl-paste`: plain-text read options with no words. The target is `p` with
///   `-p`/`--primary`, else `c`. Every other call passes through.
/// - `xclip`: each argument names the `xclip` option it spells whole, else the
///   one option it is the start of: `-sel` is `-selection`, and `-s`, the
///   start of three options, names none. The call reads standard input: `-in`,
///   or no `-out` and standard input is not a terminal. The last of `-in` and
///   `-out` counts. The other options are `-selection` (its first letter, in
///   any case: `c` gives `c`, `s` gives `q`, `b` passes through, and every
///   other letter gives `p`, the target with no `-selection`), `-rmlastnl`
///   (trims the last newline), `-target` with a plain text type, `-loops`,
///   `-display`, `-silent`, `-quiet`, `-verbose`, `-debug` and `-noutf8`. A
///   call with `-out` reads; a call without `-out` and with standard input
///   not a terminal copies.
/// - `xsel`: each argument of 3 or more characters that starts with one `-`
///   splits into one option per letter first, so `-ib` reads as `-i -b`. The
///   call reads standard input and writes nothing: `-i`/`--input` and no
///   `-o`/`--output`, or neither and only standard output is a terminal. The
///   target is `c` with `-b`/`--clipboard`, else `q` when the last of
///   `-p`/`--primary` and `-s`/`--secondary` is `-s`, else `p`. The other
///   options are `--trim` (trims the last newline), `-n`/`--nodetach`,
///   `-v`/`--verbose`, and `--display`, `-t`/`--selectionTimeout`,
///   `-l`/`--logfile`, `-m`/`--name` and `--windowName` with their value. A
///   call with `-o`/`--output` reads; a read uses the same target as a copy.
///
/// Example: `xclip` with `["-sel", "clip"]` and standard input from a pipe
/// copies standard input to `c`, and `xclip` with `["-o"]` reads `p`.
#[must_use]
pub fn parse_clipboard_tool_call(
    tool_name: &str,
    tool_arguments: &[&str],
    is_stdin_terminal: bool,
    is_stdout_terminal: bool,
) -> ClipboardToolCall {
    match tool_name {
        "pbcopy" => parse_pbcopy_call(tool_arguments),
        "pbpaste" => parse_pbpaste_call(tool_arguments),
        "xclip" => parse_xclip_call(tool_arguments, is_stdin_terminal),
        "xsel" => parse_xsel_call(tool_arguments, is_stdin_terminal, is_stdout_terminal),
        "wl-copy" => parse_wl_copy_call(tool_arguments),
        "wl-paste" => parse_wl_paste_call(tool_arguments),
        _ => ClipboardToolCall::PassThrough,
    }
}
/// The `pbpaste` call `tool_arguments` makes, as [`parse_clipboard_tool_call`]
/// states. A plain-text read of the general pasteboard passes: each option is
/// `-Prefer txt` or `-pboard general`.
fn parse_pbpaste_call(tool_arguments: &[&str]) -> ClipboardToolCall {
    let mut argument_index = 0;
    while let Some(&tool_argument) = tool_arguments.get(argument_index) {
        argument_index += 1;
        let expected_value = match tool_argument {
            "-Prefer" => "txt",
            "-pboard" => "general",
            _ => return ClipboardToolCall::PassThrough,
        };
        if tool_arguments.get(argument_index) != Some(&expected_value) {
            return ClipboardToolCall::PassThrough;
        }
        argument_index += 1;
    }
    ClipboardToolCall::Read {
        clipboard_targets: "c",
    }
}
/// The `wl-paste` call `tool_arguments` makes, as
/// [`parse_clipboard_tool_call`] states. A plain-text read with no words passes,
/// with `-n`/`--no-newline`, `-p`/`--primary`, and a plain text `--type`.
fn parse_wl_paste_call(tool_arguments: &[&str]) -> ClipboardToolCall {
    let mut argument_index = 0;
    let mut is_primary_selection = false;
    while let Some(&tool_argument) = tool_arguments.get(argument_index) {
        if !tool_argument.starts_with('-') || tool_argument == "-" {
            return ClipboardToolCall::PassThrough;
        }
        argument_index += 1;
        match tool_argument {
            "-p" | "--primary" => is_primary_selection = true,
            "-n" | "--no-newline" | "-o" | "--paste-once" | "-f" | "--foreground" => {}
            "-s" | "--seat" => {
                if tool_arguments.get(argument_index).is_none() {
                    return ClipboardToolCall::PassThrough;
                }
                argument_index += 1;
            }
            "-t" | "--type" => match tool_arguments.get(argument_index) {
                Some(content_type) if is_plain_text_type(content_type) => argument_index += 1,
                _ => return ClipboardToolCall::PassThrough,
            },
            seat_option if seat_option.starts_with("--seat=") => {}
            other_option => match other_option.strip_prefix("--type=") {
                Some(content_type) if is_plain_text_type(content_type) => {}
                _ => return ClipboardToolCall::PassThrough,
            },
        }
    }
    ClipboardToolCall::Read {
        clipboard_targets: if is_primary_selection { "p" } else { "c" },
    }
}

/// The `pbcopy` call `tool_arguments` makes, as [`parse_clipboard_tool_call`]
/// states.
fn parse_pbcopy_call(tool_arguments: &[&str]) -> ClipboardToolCall {
    match tool_arguments {
        [] | ["-pboard", "general"] => ClipboardToolCall::Copy {
            clipboard_targets: "c",
            copy_source: CopySource::StandardInput {
                should_trim_last_newline: false,
            },
        },
        _ => ClipboardToolCall::PassThrough,
    }
}

/// The `xclip` call `tool_arguments` makes, as [`parse_clipboard_tool_call`]
/// states.
fn parse_xclip_call(tool_arguments: &[&str], is_stdin_terminal: bool) -> ClipboardToolCall {
    let mut is_reading_input = !is_stdin_terminal;
    let mut has_output_option = false;
    let mut selection_name = "";
    let mut should_trim_last_newline = false;
    let mut remaining_arguments = tool_arguments.iter();
    while let Some(tool_argument) = remaining_arguments.next() {
        match find_xclip_option(tool_argument) {
            Some("-in") => {
                is_reading_input = true;
                has_output_option = false;
            }
            Some("-out") => {
                is_reading_input = false;
                has_output_option = true;
            }
            Some("-rmlastnl") => should_trim_last_newline = true,
            Some("-silent" | "-quiet" | "-verbose" | "-debug" | "-noutf8") => {}
            Some("-selection") => match remaining_arguments.next() {
                Some(selection_value) => selection_name = selection_value,
                None => return ClipboardToolCall::PassThrough,
            },
            Some("-loops" | "-display") => {
                if remaining_arguments.next().is_none() {
                    return ClipboardToolCall::PassThrough;
                }
            }
            Some("-target") => match remaining_arguments.next() {
                Some(content_type) if is_plain_text_type(content_type) => {}
                _ => return ClipboardToolCall::PassThrough,
            },
            _ => return ClipboardToolCall::PassThrough,
        }
    }
    let first_selection_letter = selection_name
        .bytes()
        .next()
        .map(|selection_letter| selection_letter.to_ascii_lowercase());
    let clipboard_targets = match first_selection_letter {
        Some(b'c') => "c",
        Some(b's') => "q",
        Some(b'b') => return ClipboardToolCall::PassThrough,
        _ => "p",
    };
    if has_output_option {
        return ClipboardToolCall::Read { clipboard_targets };
    }
    if !is_reading_input {
        return ClipboardToolCall::PassThrough;
    }
    ClipboardToolCall::Copy {
        clipboard_targets,
        copy_source: CopySource::StandardInput {
            should_trim_last_newline,
        },
    }
}

/// The option in [`XCLIP_OPTION_NAMES`] that `xclip_argument` names, read as
/// `XrmParseCommand` reads it: the option it spells whole, else the one option
/// it is the start of. `None` when it names no option, or starts more than
/// one: `xclip` reads such an argument as a file name.
///
/// Example: `-sel` gives `-selection` and `-i` gives `-in`. `-s` gives `None`,
/// since it starts `-selection`, `-silent` and `-sensitive`, and so does
/// `-input`.
fn find_xclip_option(xclip_argument: &str) -> Option<&'static str> {
    if let Some(option_name) = XCLIP_OPTION_NAMES
        .iter()
        .copied()
        .find(|option_name| *option_name == xclip_argument)
    {
        return Some(option_name);
    }
    let mut started_option_names = XCLIP_OPTION_NAMES
        .iter()
        .copied()
        .filter(|option_name| option_name.starts_with(xclip_argument));
    match (started_option_names.next(), started_option_names.next()) {
        (Some(option_name), None) => Some(option_name),
        _ => None,
    }
}

/// The `xsel` call `tool_arguments` makes, as [`parse_clipboard_tool_call`]
/// states.
fn parse_xsel_call(
    tool_arguments: &[&str],
    is_stdin_terminal: bool,
    is_stdout_terminal: bool,
) -> ClipboardToolCall {
    let mut has_input_option = false;
    let mut has_output_option = false;
    let mut has_clipboard_option = false;
    let mut is_secondary_selection = false;
    let mut should_trim_last_newline = false;
    let expanded_arguments = expand_xsel_short_options(tool_arguments);
    let mut remaining_arguments = expanded_arguments.iter().map(String::as_str);
    while let Some(tool_argument) = remaining_arguments.next() {
        match tool_argument {
            "-i" | "--input" => has_input_option = true,
            "-o" | "--output" => has_output_option = true,
            "-b" | "--clipboard" => has_clipboard_option = true,
            "-p" | "--primary" => is_secondary_selection = false,
            "-s" | "--secondary" => is_secondary_selection = true,
            "--trim" => should_trim_last_newline = true,
            "-n" | "--nodetach" | "-v" | "--verbose" => {}
            "--display" | "-t" | "--selectionTimeout" | "-l" | "--logfile" | "-m" | "--name"
            | "--windowName" => {
                if remaining_arguments.next().is_none() {
                    return ClipboardToolCall::PassThrough;
                }
            }
            _ => return ClipboardToolCall::PassThrough,
        }
    }
    let clipboard_targets = if has_clipboard_option {
        "c"
    } else if is_secondary_selection {
        "q"
    } else {
        "p"
    };
    if has_output_option {
        return ClipboardToolCall::Read { clipboard_targets };
    }
    let is_copy_from_input = has_input_option || (!is_stdin_terminal && is_stdout_terminal);
    if !is_copy_from_input {
        return ClipboardToolCall::PassThrough;
    }
    ClipboardToolCall::Copy {
        clipboard_targets,
        copy_source: CopySource::StandardInput {
            should_trim_last_newline,
        },
    }
}

/// `tool_arguments` with each argument of 3 or more characters that starts
/// with one `-` split into one option per character, as `xsel` splits its
/// arguments before it reads them.
///
/// Example: `["-ib", "--input", "-t"]` gives `["-i", "-b", "--input", "-t"]`.
fn expand_xsel_short_options(tool_arguments: &[&str]) -> Vec<String> {
    let mut expanded_arguments = Vec::with_capacity(tool_arguments.len());
    for tool_argument in tool_arguments {
        match tool_argument.strip_prefix('-') {
            Some(option_letters)
                if option_letters.chars().count() > 1 && !option_letters.starts_with('-') =>
            {
                expanded_arguments.extend(
                    option_letters
                        .chars()
                        .map(|option_letter| format!("-{option_letter}")),
                );
            }
            _ => expanded_arguments.push((*tool_argument).to_string()),
        }
    }
    expanded_arguments
}

/// The `wl-copy` call `tool_arguments` makes, as [`parse_clipboard_tool_call`]
/// states.
fn parse_wl_copy_call(tool_arguments: &[&str]) -> ClipboardToolCall {
    let mut is_primary_selection = false;
    let mut should_trim_last_newline = false;
    let mut has_option_end = false;
    let mut argument_index = 0;
    while let Some(&tool_argument) = tool_arguments.get(argument_index) {
        if tool_argument == "--" {
            has_option_end = true;
            argument_index += 1;
            break;
        }
        if !tool_argument.starts_with('-') || tool_argument == "-" {
            break;
        }
        argument_index += 1;
        match tool_argument {
            "-p" | "--primary" => is_primary_selection = true,
            "-n" | "--trim-newline" => should_trim_last_newline = true,
            "-o" | "--paste-once" | "-f" | "--foreground" => {}
            "-s" | "--seat" => {
                if tool_arguments.get(argument_index).is_none() {
                    return ClipboardToolCall::PassThrough;
                }
                argument_index += 1;
            }
            "-t" | "--type" => match tool_arguments.get(argument_index) {
                Some(content_type) if is_plain_text_type(content_type) => argument_index += 1,
                _ => return ClipboardToolCall::PassThrough,
            },
            seat_option if seat_option.starts_with("--seat=") => {}
            other_option => match other_option.strip_prefix("--type=") {
                Some(content_type) if is_plain_text_type(content_type) => {}
                _ => return ClipboardToolCall::PassThrough,
            },
        }
    }
    let words = &tool_arguments[argument_index..];
    let has_option_after_word = !has_option_end
        && words
            .iter()
            .any(|word| word.starts_with('-') && *word != "-");
    if has_option_after_word {
        return ClipboardToolCall::PassThrough;
    }
    let clipboard_targets = if is_primary_selection { "p" } else { "c" };
    let copy_source = if words.is_empty() {
        CopySource::StandardInput {
            should_trim_last_newline,
        }
    } else {
        CopySource::ArgumentText(words.join(" "))
    };
    ClipboardToolCall::Copy {
        clipboard_targets,
        copy_source,
    }
}

/// Whether `content_type`, the value of `xclip -target` or `wl-copy --type`,
/// names plain text: `text/plain`, `text/plain;charset=utf-8`, `UTF8_STRING`,
/// `STRING` or `TEXT`, spelled exactly so.
fn is_plain_text_type(content_type: &str) -> bool {
    matches!(
        content_type,
        "text/plain" | "text/plain;charset=utf-8" | "UTF8_STRING" | "STRING" | "TEXT"
    )
}

/// What became of a copy that [`route_copy_input`] handed to the session.
#[derive(Debug)]
enum CopyRouting {
    /// A terminal took the copy. The stand-in runs the real tool when one
    /// exists, hides its error text, and exits with code 0.
    TookByTerminal,
    /// The session did not take or refuse the copy. The stand-in runs the real
    /// tool when one exists and exits with its exit code and error text.
    NotTakenByTerminal {
        /// Why the session did not take the copy.
        reason: CopyNotTakenReason,
    },
    /// The session refused the copy with a typed reason.
    Refused {
        /// Why the session refused it.
        refusal: koshi_ipc::protocol::ClipboardCopyRefusal,
    },
    /// The session took the whole copy and gave no answer:
    /// [`CliError::CommittedRequestUnanswered`]. The copy may reach the
    /// terminal. The real tool does not run.
    Unanswered(CliError),
}

/// Why the session took no copy.
#[derive(Debug)]
enum CopyNotTakenReason {
    /// The stand-in is not in a koshi pane.
    NotInKoshiPane,
    /// The stand-in cannot find the koshi runtime directory.
    UnknownRuntimeDirectory,
    /// The copied bytes are not UTF-8.
    InputNotUtf8,
    /// The copy exchange failed before the commit.
    ExchangeFailed(CliError),
    /// The session answered that it did not take the copy.
    SessionDidNotTakeCopy,
}

impl std::fmt::Display for CopyNotTakenReason {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotInKoshiPane => formatter.write_str("not running in a koshi pane"),
            Self::UnknownRuntimeDirectory => {
                formatter.write_str("the koshi runtime directory is unknown")
            }
            Self::InputNotUtf8 => formatter.write_str("the copy is not UTF-8"),
            Self::ExchangeFailed(copy_error) => copy_error.fmt(formatter),
            Self::SessionDidNotTakeCopy => formatter.write_str("the session did not take the copy"),
        }
    }
}

/// Hand the copy that `copy_input` reads, for `clipboard_targets`, to the
/// session of the pane that the `KOSHI_*` variables name, and hand back what
/// became of it ([`CopyRouting`]).
///
/// [`CopyRouting::NotTakenByTerminal`] at once when the `KOSHI_*` variables of a
/// pane are missing or broken ([`InSessionContext::from_env`]), or the runtime
/// directory is unknown. Nothing is read. Otherwise the copy goes as
/// [`route_copy_input_to_session`] states.
///
/// # Errors
/// What [`route_copy_input_to_session`] gives.
fn route_copy_input(
    copy_input: &mut CopyInput<impl Read>,
    clipboard_targets: &str,
    has_local_clipboard_tool: bool,
) -> std::io::Result<CopyRouting> {
    let Ok(Some(in_session_context)) = InSessionContext::from_env() else {
        return Ok(CopyRouting::NotTakenByTerminal {
            reason: CopyNotTakenReason::NotInKoshiPane,
        });
    };
    let Some(runtime_directory) = koshi_paths::resolve_runtime_directory() else {
        return Ok(CopyRouting::NotTakenByTerminal {
            reason: CopyNotTakenReason::UnknownRuntimeDirectory,
        });
    };
    route_copy_input_to_session(
        copy_input,
        clipboard_targets,
        has_local_clipboard_tool,
        &runtime_directory,
        &in_session_context,
        SERVER_ANSWER_TIMEOUT_DURATION,
    )
}

/// Hand the copy that `copy_input` reads, for `clipboard_targets`, to the
/// session of the pane that `in_session_context` names, whose endpoint file
/// is in `runtime_directory`, and hand back what became of it
/// ([`CopyRouting`]).
///
/// 1. The first part ([`CopyInput::read_next_copy_part`]) opens the exchange
///    ([`open_clipboard_copy_exchange`]). Each part after the first goes out
///    after the session took the part before it
///    ([`ClipboardCopyExchange::send_copy_part`](koshi_link::ipc_client::ClipboardCopyExchange::send_copy_part)).
///    The session has `server_answer_timeout` to answer each
///    part.
/// 2. A part after the first that meets the session while it replaces its
///    process image ([`is_ended_by_image_replacement`]) leaves no part in the
///    session.
///    Once per copy, the parts go out again from the first one
///    ([`CopyInput::rewind_copy_parts`]), over an exchange opened again as
///    step 1 opens it.
/// 3. [`CopyRouting::NotTakenByTerminal`] when the bytes read are not UTF-8,
///    when asking the session fails before it took the whole copy, and when
///    the session answers that no terminal took the copy.
///    [`CopyRouting::Refused`] carries the typed refusal when the session
///    refuses the copy. The exchange closes, and the session drops every part
///    it holds.
/// 4. [`CopyRouting::Unanswered`] when the session took the whole copy and
///    its answer did not come ([`classify_copy_failure`]).
///
/// # Errors
/// A read of the input that fails. The exchange closes, and the session
/// drops every part it holds.
fn route_copy_input_to_session(
    copy_input: &mut CopyInput<impl Read>,
    clipboard_targets: &str,
    has_local_clipboard_tool: bool,
    runtime_directory: &Path,
    in_session_context: &InSessionContext,
    server_answer_timeout: Duration,
) -> std::io::Result<CopyRouting> {
    let mut has_reopened_after_restart = false;
    'copy_exchange: loop {
        let Some((first_copy_part, is_last_part)) = copy_input.read_next_copy_part()? else {
            return Ok(CopyRouting::NotTakenByTerminal {
                reason: CopyNotTakenReason::InputNotUtf8,
            });
        };
        let (mut copy_exchange, mut copy_answer) = match open_clipboard_copy_exchange(
            runtime_directory,
            in_session_context,
            clipboard_targets,
            first_copy_part,
            is_last_part,
            has_local_clipboard_tool,
            server_answer_timeout,
        ) {
            Ok(opened_exchange) => opened_exchange,
            Err(copy_error) => return Ok(classify_copy_failure(copy_error)),
        };
        while copy_answer == ClipboardCopyAnswer::PartTaken {
            let Some((copy_part, is_last_part)) = copy_input.read_next_copy_part()? else {
                return Ok(CopyRouting::NotTakenByTerminal {
                    reason: CopyNotTakenReason::InputNotUtf8,
                });
            };
            copy_answer = match copy_exchange.send_copy_part(copy_part, is_last_part) {
                Ok(next_copy_answer) => next_copy_answer,
                Err(copy_error)
                    if !has_reopened_after_restart
                        && is_ended_by_image_replacement(
                            runtime_directory,
                            in_session_context.session_id,
                            &copy_error,
                        ) =>
                {
                    has_reopened_after_restart = true;
                    copy_input.rewind_copy_parts();
                    continue 'copy_exchange;
                }
                Err(copy_error) => return Ok(classify_copy_failure(copy_error)),
            };
        }
        return Ok(match copy_answer {
            ClipboardCopyAnswer::Routed {
                is_copy_taken_by_terminal: true,
            } => CopyRouting::TookByTerminal,
            ClipboardCopyAnswer::Routed {
                is_copy_taken_by_terminal: false,
            } => CopyRouting::NotTakenByTerminal {
                reason: CopyNotTakenReason::SessionDidNotTakeCopy,
            },
            ClipboardCopyAnswer::Refused { refusal } => CopyRouting::Refused { refusal },
            ClipboardCopyAnswer::PartTaken => {
                unreachable!("the part loop ends on a routed answer")
            }
        });
    }
}

/// What a failed clipboard copy exchange leaves: [`CopyRouting::Unanswered`]
/// for [`CliError::CommittedRequestUnanswered`], and
/// [`CopyRouting::NotTakenByTerminal`] for every other failure.
fn classify_copy_failure(copy_error: CliError) -> CopyRouting {
    match copy_error {
        CliError::CommittedRequestUnanswered { .. } => CopyRouting::Unanswered(copy_error),
        _ => CopyRouting::NotTakenByTerminal {
            reason: CopyNotTakenReason::ExchangeFailed(copy_error),
        },
    }
}

/// Run the real `tool_name`, found by [`find_real_viewer_tool`] on this
/// process's `PATH`, with `tool_arguments` and the program name
/// `invoked_name`, and hand back the exit code.
///
/// - With `copy_input`, the real tool reads every byte of standard input on
///   its standard input ([`CopyInput::write_whole_input`]). The stand-in
///   waits for it and exits with its exit code, or with 128 plus the number
///   of the signal that ended it. A read of standard input that fails prints
///   the failure and gives 1 once the real tool ended.
/// - With `None`, the real tool replaces this process, with standard input
///   untouched.
/// - With `is_copy_taken_by_terminal`, the real tool runs with its error text
///   hidden, and the stand-in waits for it and gives 0. When no real tool is
///   found, the stand-in gives 0 without printing a message.
///
/// No real tool found prints a message and gives
/// [`MISSING_CLIPBOARD_TOOL_EXIT_CODE`] unless `is_copy_taken_by_terminal`. A
/// real tool that does not start prints the failure and gives
/// [`UNSTARTABLE_CLIPBOARD_TOOL_EXIT_CODE`], unless `is_copy_taken_by_terminal`.
/// A failed wait prints the failure and gives 1, unless
/// `is_copy_taken_by_terminal`.
fn run_real_clipboard_tool(
    tool_name: &str,
    invoked_name: &OsStr,
    tool_arguments: &[OsString],
    copy_input: Option<CopyInput<StdinLock<'static>>>,
    is_copy_taken_by_terminal: bool,
) -> ExitCode {
    let Some(real_tool_path) =
        find_real_viewer_tool(tool_name, std::env::var_os("PATH").as_deref())
    else {
        if is_copy_taken_by_terminal {
            return ExitCode::SUCCESS;
        }
        eprintln!("koshi: no {tool_name} found on PATH outside koshi's stand-in folder.");
        return ExitCode::from(MISSING_CLIPBOARD_TOOL_EXIT_CODE);
    };
    let mut real_tool_command = Command::new(&real_tool_path);
    real_tool_command.arg0(invoked_name).args(tool_arguments);
    if is_copy_taken_by_terminal {
        real_tool_command.stderr(Stdio::null());
        if copy_input.is_none() {
            let _ = real_tool_command
                .spawn()
                .and_then(|mut real_tool| real_tool.wait());
            return ExitCode::SUCCESS;
        }
        let Ok(mut real_tool) = real_tool_command.stdin(Stdio::piped()).spawn() else {
            return ExitCode::SUCCESS;
        };
        if let (Some(copy_input), Some(mut real_tool_input)) = (copy_input, real_tool.stdin.take())
        {
            let _ = copy_input.write_whole_input(&mut real_tool_input);
        }
        let _ = real_tool.wait();
        return ExitCode::SUCCESS;
    }
    let Some(copy_input) = copy_input else {
        let exec_error = exec_and_keep_ignoring_sigpipe(&mut real_tool_command);
        eprintln!(
            "{}",
            end_sentence(&format!(
                "koshi: {}: {exec_error}",
                real_tool_path.display()
            ))
        );
        return ExitCode::from(UNSTARTABLE_CLIPBOARD_TOOL_EXIT_CODE);
    };
    let mut real_tool_process = match real_tool_command.stdin(Stdio::piped()).spawn() {
        Ok(real_tool_process) => real_tool_process,
        Err(spawn_error) => {
            eprintln!(
                "{}",
                end_sentence(&format!(
                    "koshi: {}: {spawn_error}",
                    real_tool_path.display()
                ))
            );
            return ExitCode::from(UNSTARTABLE_CLIPBOARD_TOOL_EXIT_CODE);
        }
    };
    // A real tool that stops reading leaves the rest of the bytes unwritten,
    // and its exit code still stands.
    let input_read_result = match real_tool_process.stdin.take() {
        Some(mut real_tool_input) => copy_input.write_whole_input(&mut real_tool_input),
        None => Ok(()),
    };
    let exit_code = match real_tool_process.wait() {
        Ok(exit_status) => {
            let exit_code = match exit_status.code() {
                Some(exit_code) => exit_code,
                None => 128 + exit_status.signal().unwrap_or_default(),
            };
            ExitCode::from(u8::try_from(exit_code).unwrap_or(u8::MAX))
        }
        Err(wait_error) => {
            eprintln!(
                "{}",
                end_sentence(&format!(
                    "koshi: {}: {wait_error}",
                    real_tool_path.display()
                ))
            );
            ExitCode::FAILURE
        }
    };
    if let Err(read_error) = input_read_result {
        eprintln!(
            "{}",
            end_sentence(&format!(
                "koshi: {tool_name}: reading standard input failed: {read_error}"
            ))
        );
        return ExitCode::FAILURE;
    }
    exit_code
}

/// What one run of a stand-in viewer tool does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenToolCall {
    /// Open `targets` on the pane's receiving terminal with `options`.
    Open {
        /// The target arguments in order.
        targets: Vec<String>,
        /// How the viewer opens each target.
        options: ViewerOpenOptions,
    },
    /// Run the real tool with the same arguments. `unknown_option` names the
    /// first option the stand-in does not read.
    RunRealTool {
        /// The first option the stand-in does not read, when one exists.
        unknown_option: Option<String>,
    },
    /// Refuse a target that is not UTF-8 without running the real tool.
    InvalidTarget,
}

/// Read `tool_arguments`, the arguments after `tool_name`, as the stand-in
/// for a viewer tool reads them.
///
/// - `open` reads `-a <application>`, `-R`, `-n` and `-g` before the first
///   target. The option `-a` takes the next argument as `application_name`.
///   `--` ends the options.
/// - `xdg-open`, `x-www-browser` and `www-browser` read `--` as the end of the
///   options.
/// - An option the stand-in does not read makes the call
///   [`OpenToolCall::RunRealTool`], with `unknown_option` naming it.
/// - A target or option argument that is not valid UTF-8 makes the call
///   [`OpenToolCall::InvalidTarget`].
/// - No target makes the call [`OpenToolCall::RunRealTool`] with no
///   `unknown_option`.
#[must_use]
pub fn parse_open_tool_call(tool_name: &str, tool_arguments: &[OsString]) -> OpenToolCall {
    let mut targets: Vec<String> = Vec::new();
    let mut options = ViewerOpenOptions::default();
    let mut argument_index = 0;
    let mut has_option_end = false;
    while let Some(tool_argument) = tool_arguments.get(argument_index) {
        let Some(tool_argument_text) = tool_argument.to_str() else {
            return OpenToolCall::InvalidTarget;
        };
        argument_index += 1;
        if !has_option_end && tool_argument_text == "--" {
            has_option_end = true;
            continue;
        }
        if !has_option_end && tool_argument_text.starts_with('-') && tool_argument_text != "-" {
            if tool_name == "open" {
                match tool_argument_text {
                    "-a" => {
                        let Some(application_name) = tool_arguments
                            .get(argument_index)
                            .and_then(|argument_text| argument_text.to_str())
                        else {
                            return OpenToolCall::RunRealTool {
                                unknown_option: Some("-a".to_string()),
                            };
                        };
                        options.application_name = Some(application_name.to_string());
                        argument_index += 1;
                        continue;
                    }
                    "-R" => {
                        options.is_revealed = true;
                        continue;
                    }
                    "-n" => {
                        options.is_new_instance = true;
                        continue;
                    }
                    "-g" => {
                        options.is_in_background = true;
                        continue;
                    }
                    unknown_option => {
                        return OpenToolCall::RunRealTool {
                            unknown_option: Some(unknown_option.to_string()),
                        };
                    }
                }
            }
            return OpenToolCall::RunRealTool {
                unknown_option: Some(tool_argument_text.to_string()),
            };
        }
        targets.push(tool_argument_text.to_string());
        has_option_end = true;
    }
    if targets.is_empty() {
        return OpenToolCall::RunRealTool {
            unknown_option: None,
        };
    }
    OpenToolCall::Open { targets, options }
}

/// Run as the stand-in for the viewer tool `tool_name` with this process's
/// arguments, and hand back the exit code.
///
/// A call [`parse_open_tool_call`] returns as
/// [`OpenToolCall::RunRealTool`] runs the real tool; with no real tool it
/// prints its failure and exits with code 127. An unknown option with no real
/// tool prints that option and exits with code 1.
///
/// An [`OpenToolCall::InvalidTarget`] prints that a target is not valid UTF-8
/// and exits with code 1 without running the real tool.
///
/// An [`OpenToolCall::Open`] sends its targets to the pane's session
/// ([`submit_in_session_open_on_viewer`]). `Ok(Opened)` exits with code 0. A
/// `HandledLocally`, `NoReceivingTerminal` or `AmbiguousReceivingTerminal`
/// refusal runs the real tool when one is installed. Another refusal prints
/// the reason and exits with code 1 without running the real tool. A missing
/// pane environment or a failed request runs the real tool when one is
/// installed, or prints the failure and exits with code 1. A target that
/// cannot be converted prints its detail and exits with code 1 without
/// running the real tool. A
/// [`ViewerOpenRefusal::DeclinedByViewer`] prints
/// `the person at the receiving terminal denied the open`.
#[must_use]
pub fn run_open_tool(tool_name: &str) -> ExitCode {
    let mut invocation_arguments = std::env::args_os();
    let invoked_name = invocation_arguments
        .next()
        .unwrap_or_else(|| OsString::from(tool_name));
    let tool_arguments: Vec<OsString> = invocation_arguments.collect();
    match parse_open_tool_call(tool_name, &tool_arguments) {
        OpenToolCall::RunRealTool { unknown_option } => {
            if let Some(unknown_option) = unknown_option {
                if find_real_viewer_tool(tool_name, std::env::var_os("PATH").as_deref()).is_none() {
                    eprintln!(
                        "{tool_name}: {unknown_option} is not a flag koshi can send to the laptop"
                    );
                    return ExitCode::from(1);
                }
            }
            run_real_viewer_tool_in_place(tool_name, &invoked_name, &tool_arguments)
        }
        OpenToolCall::InvalidTarget => {
            eprintln!("koshi: {tool_name}: a target argument is not valid UTF-8.");
            ExitCode::from(1)
        }
        OpenToolCall::Open { targets, options } => {
            let viewer_targets = match targets
                .iter()
                .map(|target| build_viewer_open_target(target))
                .collect::<Result<Vec<_>, _>>()
            {
                Ok(viewer_targets) => viewer_targets,
                Err(failure_detail) => {
                    eprintln!(
                        "{}",
                        end_sentence(&format!("koshi: {tool_name}: {failure_detail}"))
                    );
                    return ExitCode::from(1);
                }
            };
            let in_session_context = match InSessionContext::from_env() {
                Ok(Some(in_session_context)) => in_session_context,
                Ok(None) | Err(_) => {
                    return run_real_viewer_tool_in_place(tool_name, &invoked_name, &tool_arguments)
                }
            };
            match submit_in_session_open_on_viewer(
                &in_session_context,
                in_session_context.pane_id,
                None,
                viewer_targets,
                options,
            ) {
                Ok(ViewerOpenOutcome::Opened) => ExitCode::SUCCESS,
                Ok(ViewerOpenOutcome::Refused { refusal, .. }) => {
                    let should_run_real_tool = should_run_real_tool_after(&refusal)
                        && find_real_viewer_tool(tool_name, std::env::var_os("PATH").as_deref())
                            .is_some();
                    if should_run_real_tool {
                        return run_real_viewer_tool_in_place(
                            tool_name,
                            &invoked_name,
                            &tool_arguments,
                        );
                    }
                    let reason = if refusal == ViewerOpenRefusal::HandledLocally {
                        format!("no real {tool_name} found on PATH outside koshi's stand-in folder")
                    } else {
                        format_viewer_open_refusal(&refusal)
                    };
                    eprintln!("{}", end_sentence(&format!("koshi: {tool_name}: {reason}")));
                    ExitCode::from(1)
                }
                Err(cli_error) => {
                    if find_real_viewer_tool(tool_name, std::env::var_os("PATH").as_deref())
                        .is_some()
                    {
                        return run_real_viewer_tool_in_place(
                            tool_name,
                            &invoked_name,
                            &tool_arguments,
                        );
                    }
                    eprintln!(
                        "{}",
                        end_sentence(&format!("koshi: {tool_name}: {cli_error}"))
                    );
                    ExitCode::from(1)
                }
            }
        }
    }
}

/// Whether a refusal means no receiving terminal handled the request, so the
/// stand-in may run the real tool.
fn should_run_real_tool_after(refusal: &ViewerOpenRefusal) -> bool {
    matches!(
        refusal,
        ViewerOpenRefusal::HandledLocally
            | ViewerOpenRefusal::NoReceivingTerminal
            | ViewerOpenRefusal::AmbiguousReceivingTerminal { .. }
    )
}

/// Run the real `tool_name` in place of this process with `tool_arguments` and
/// program name `invoked_name`.
///
/// No real tool found prints a message and gives code 127. A real tool that
/// does not start prints the failure and gives code 126.
fn run_real_viewer_tool_in_place(
    tool_name: &str,
    invoked_name: &OsStr,
    tool_arguments: &[OsString],
) -> ExitCode {
    let Some(real_tool_path) =
        find_real_viewer_tool(tool_name, std::env::var_os("PATH").as_deref())
    else {
        eprintln!("koshi: no {tool_name} found on PATH outside koshi's stand-in folder.");
        return ExitCode::from(MISSING_CLIPBOARD_TOOL_EXIT_CODE);
    };
    let mut real_tool_command = Command::new(&real_tool_path);
    real_tool_command.arg0(invoked_name).args(tool_arguments);
    let exec_error = exec_and_keep_ignoring_sigpipe(&mut real_tool_command);
    eprintln!(
        "{}",
        end_sentence(&format!(
            "koshi: {}: {exec_error}",
            real_tool_path.display()
        ))
    );
    ExitCode::from(UNSTARTABLE_CLIPBOARD_TOOL_EXIT_CODE)
}
