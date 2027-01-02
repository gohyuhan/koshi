//! The signals that ask a command which runs until it is stopped to end:
//! `koshi forward` and `koshi forward ssh-agent`.
//!
//! - On Linux and macOS: `SIGHUP` (the terminal closed), `SIGTERM`, `SIGINT`
//!   (Ctrl+C) and `SIGQUIT`. One that this process ignores, as `nohup` makes it
//!   ignore `SIGHUP`, stays ignored.
//! - On Windows: Ctrl+C, Ctrl+Break and the close of the console window.
//!
//! The first one ends the wait of [`CommandEndWatch::wait`]. The next one ends the
//! process at once. A sender from [`CommandEndWatch::clone_end_sender`] ends the
//! wait too.

use std::sync::mpsc;

use koshi_link::error::CliError;

/// A watch for the first signal that asks this process to end. One process starts
/// one watch.
pub(crate) struct CommandEndWatch {
    end_sender: mpsc::Sender<()>,
    end_receiver: mpsc::Receiver<()>,
}

impl CommandEndWatch {
    /// Start the watch.
    ///
    /// # Errors
    /// [`CliError::IpcUnavailable`] when the watch cannot be installed.
    pub(crate) fn start() -> Result<CommandEndWatch, CliError> {
        let (end_sender, end_receiver) = mpsc::channel();
        watch_end_signals(end_sender.clone()).map_err(|watch_error| CliError::IpcUnavailable {
            detail: format!("could not watch for Ctrl+C: {watch_error}"),
        })?;
        Ok(CommandEndWatch {
            end_sender,
            end_receiver,
        })
    }

    /// A sender whose first send ends [`wait`](Self::wait). A send after the
    /// end of the wait fails.
    pub(crate) fn clone_end_sender(&self) -> mpsc::Sender<()> {
        self.end_sender.clone()
    }

    /// Block until a signal asked this process to end since the start of the
    /// watch, or a sender from [`clone_end_sender`](Self::clone_end_sender) sent.
    pub(crate) fn wait(self) {
        let _ = self.end_receiver.recv();
    }
}

/// Send on `end_sender` at the first signal.
#[cfg(unix)]
fn watch_end_signals(end_sender: mpsc::Sender<()>) -> std::io::Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    use koshi_client::attach::{is_signal_ignored, TERMINATION_SIGNALS};

    let should_run_default_action = Arc::new(AtomicBool::new(false));
    let mut watched_signals = Vec::new();
    for termination_signal in TERMINATION_SIGNALS {
        if is_signal_ignored(termination_signal)? {
            continue;
        }
        signal_hook::flag::register_conditional_default(
            termination_signal,
            Arc::clone(&should_run_default_action),
        )?;
        watched_signals.push(termination_signal);
    }
    let mut end_signals = signal_hook::iterator::Signals::new(&watched_signals)?;
    std::thread::Builder::new()
        .name("koshi-command-end".to_string())
        .spawn(move || {
            if end_signals.forever().next().is_some() {
                should_run_default_action.store(true, Ordering::SeqCst);
                let _ = end_sender.send(());
            }
        })?;
    Ok(())
}

/// Where [`handle_console_control_event`] sends.
#[cfg(windows)]
static END_SENDER: std::sync::OnceLock<mpsc::Sender<()>> = std::sync::OnceLock::new();

/// How long the console close waits for this process to end by itself. Windows
/// ends the process when the wait is over.
#[cfg(windows)]
const CONSOLE_CLOSE_WAIT_DURATION: std::time::Duration = std::time::Duration::from_secs(3);

/// Send on `end_sender` at the first console control event.
#[cfg(windows)]
fn watch_end_signals(end_sender: mpsc::Sender<()>) -> std::io::Result<()> {
    if END_SENDER.set(end_sender).is_err() {
        return Err(std::io::Error::other("a watch already runs"));
    }
    // SAFETY: `handle_console_control_event` has the signature
    // `SetConsoleCtrlHandler` calls, and stays loaded for the whole process.
    let is_added = unsafe {
        windows_sys::Win32::System::Console::SetConsoleCtrlHandler(
            Some(handle_console_control_event),
            1,
        )
    };
    if is_added == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Answer a console control event on the thread Windows starts for it. A Ctrl+C,
/// a Ctrl+Break and a console close reach the watch. An event after the end of
/// [`CommandEndWatch::wait`], and every other event, returns `0`, and the next
/// handler takes it.
#[cfg(windows)]
unsafe extern "system" fn handle_console_control_event(control_event: u32) -> i32 {
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_CLOSE_EVENT, CTRL_C_EVENT};

    if ![CTRL_C_EVENT, CTRL_BREAK_EVENT, CTRL_CLOSE_EVENT].contains(&control_event) {
        return 0;
    }
    let is_end_taken = END_SENDER
        .get()
        .is_some_and(|end_sender| end_sender.send(()).is_ok());
    if !is_end_taken {
        return 0;
    }
    if control_event == CTRL_CLOSE_EVENT {
        std::thread::sleep(CONSOLE_CLOSE_WAIT_DURATION);
    }
    1
}
