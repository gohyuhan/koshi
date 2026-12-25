//! A `koshi` command on a Windows pseudoconsole, the way a user runs it in a
//! console window.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::os::windows::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;

use koshi_core::ids::PaneId;
use koshi_core::process::{
    ExitStatus as PaneExitStatus, KillPolicy, PtySize, ShellKind, SpawnSpec,
};
use koshi_pty::backend::state::{PtyBackend, PtySink};
use koshi_pty::portable::PortablePtyBackend;

use super::{build_koshi_child_environment, TerminalOutput, WAIT_DURATION};

/// The size of the console: wide enough that no line a `koshi` command prints
/// wraps.
pub const TERMINAL_SIZE: PtySize = PtySize {
    column_count: 1000,
    row_count: 24,
};

/// Takes what the console reports: what the command printed, and how it ended.
struct ConsoleRecorder {
    /// What the console sent so far.
    terminal_output: Arc<TerminalOutput>,
    /// Sends how the command ended, once it has.
    exit_status_sender: Sender<PaneExitStatus>,
}

impl PtySink for ConsoleRecorder {
    fn accept_output_bytes(&self, _pane_id: PaneId, output_bytes: Vec<u8>) -> bool {
        self.terminal_output.append_output_bytes(&output_bytes);
        true
    }

    fn accept_exit_status(&self, _pane_id: PaneId, exit_status: PaneExitStatus) {
        // A test that ended before its command took down the receiver.
        let _ = self.exit_status_sender.send(exit_status);
    }
}

/// A `koshi` command on a pseudoconsole. Dropping it ends the command.
pub struct TerminalKoshiCommand {
    pty_backend: PortablePtyBackend,
    pane_id: PaneId,
    pub terminal_output: Arc<TerminalOutput>,
    /// Gives how the command ended, once it has.
    exit_status_receiver: Receiver<PaneExitStatus>,
}

impl TerminalKoshiCommand {
    /// Type `typed_text` in the console.
    ///
    /// # Panics
    /// When the console takes no bytes.
    pub fn type_text(&mut self, typed_text: &str) {
        self.pty_backend
            .write_pane_input(self.pane_id, typed_text.as_bytes())
            .expect("the console takes the typed text");
    }

    /// Everything the command wrote to its console so far, as text without
    /// escape sequences ([`remove_escape_sequences`]).
    pub fn read_terminal_text(&self) -> String {
        decode_terminal_text(&self.terminal_output.read_output_bytes())
    }

    /// Wait until [`read_terminal_text`](Self::read_terminal_text) holds
    /// `expected_text`, as [`TerminalOutput::wait_for_output_bytes`] waits.
    pub fn wait_for_terminal_text(&self, expected_text: &str) {
        self.terminal_output
            .wait_for_output_bytes(&format!("showed {expected_text:?}"), |output_bytes| {
                decode_terminal_text(output_bytes).contains(expected_text)
            });
    }

    /// Wait for the command to exit, for [`WAIT_DURATION`] at most.
    ///
    /// # Panics
    /// When [`WAIT_DURATION`] passes first, and when a signal ended the
    /// command.
    pub fn wait_for_exit(&mut self) -> ExitStatus {
        match self.exit_status_receiver.recv_timeout(WAIT_DURATION) {
            Ok(PaneExitStatus::ExitCode(exit_code)) => {
                ExitStatus::from_raw(exit_code.cast_unsigned())
            }
            Ok(unexpected_exit_status) => {
                panic!("the command ended with {unexpected_exit_status:?}")
            }
            Err(receive_error) => panic!(
                "the command kept running ({receive_error}); its console shows {:?}",
                self.read_terminal_text()
            ),
        }
    }
}

impl Drop for TerminalKoshiCommand {
    fn drop(&mut self) {
        let _ = self.pty_backend.kill_pane(self.pane_id, KillPolicy::Force);
    }
}

/// `output_bytes` as text without escape sequences.
fn decode_terminal_text(output_bytes: &[u8]) -> String {
    remove_escape_sequences(&String::from_utf8_lossy(output_bytes))
}

/// `console_text` without its CSI, OSC and two-character escape sequences. A
/// cursor move to the right by `n` cells, `ESC [ n C`, gives `n` spaces.
///
/// Example: `"\u{1b}[?25la\u{1b}[2Cb\u{1b}]0;title\u{7}"` gives `"a  b"`.
fn remove_escape_sequences(console_text: &str) -> String {
    let mut plain_text = String::new();
    let mut characters = console_text.chars().peekable();
    while let Some(character) = characters.next() {
        if character != '\u{1b}' {
            plain_text.push(character);
            continue;
        }
        match characters.next() {
            Some('[') => {
                let mut parameter_text = String::new();
                for sequence_character in characters.by_ref() {
                    if ('@'..='~').contains(&sequence_character) {
                        if sequence_character == 'C' {
                            let column_count = parameter_text.parse().unwrap_or(1);
                            plain_text.push_str(&" ".repeat(column_count));
                        }
                        break;
                    }
                    parameter_text.push(sequence_character);
                }
            }
            Some(']') => {
                while let Some(sequence_character) = characters.next() {
                    if sequence_character == '\u{7}' {
                        break;
                    }
                    if sequence_character == '\u{1b}' && characters.peek() == Some(&'\\') {
                        characters.next();
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    plain_text
}

/// Start `koshi <arguments>` on a pseudoconsole, the way a user types it in a
/// console window. Its environment is the one
/// [`build_koshi_child_environment`] gives, and then each of
/// `environment_variables`.
pub fn start_terminal_koshi_command(
    home_directory: &Path,
    arguments: &[&str],
    environment_variables: &[(&str, &OsStr)],
) -> TerminalKoshiCommand {
    let (child_environment_variables, removed_variable_names) =
        build_koshi_child_environment(home_directory);
    let environment_variables: BTreeMap<String, String> = child_environment_variables
        .iter()
        .map(|(variable_name, variable_value)| {
            (
                variable_name.to_string_lossy().into_owned(),
                variable_value.to_string_lossy().into_owned(),
            )
        })
        .chain(
            environment_variables
                .iter()
                .map(|(variable_name, variable_value)| {
                    (
                        (*variable_name).to_string(),
                        variable_value.to_string_lossy().into_owned(),
                    )
                }),
        )
        .collect();
    let terminal_output = Arc::new(TerminalOutput::default());
    let (exit_status_sender, exit_status_receiver) = mpsc::channel();
    let pty_backend = PortablePtyBackend::with_pty_sink(Arc::new(ConsoleRecorder {
        terminal_output: Arc::clone(&terminal_output),
        exit_status_sender,
    }));
    let pane_id = PaneId::new();
    pty_backend
        .spawn_pane(
            pane_id,
            SpawnSpec {
                program: PathBuf::from(env!("CARGO_BIN_EXE_koshi")),
                arguments: arguments
                    .iter()
                    .map(|argument| (*argument).to_string())
                    .collect(),
                working_directory: Some(home_directory.to_path_buf()),
                environment_variables,
                environment_variable_removals: removed_variable_names
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
                shell_kind: ShellKind::Other("koshi".to_string()),
            },
            TERMINAL_SIZE,
        )
        .expect("the koshi binary starts");
    TerminalKoshiCommand {
        pty_backend,
        pane_id,
        terminal_output,
        exit_status_receiver,
    }
}
