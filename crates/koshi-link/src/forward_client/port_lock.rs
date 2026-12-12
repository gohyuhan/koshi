//! The lock a koshi forward holds on a loopback port of this machine while
//! it listens there, and the wait for that lock's release.
//!
//! Each port has one lock file, `<port>.lock` in the port lock folder. A
//! holder takes an exclusive lock on it before it binds the port, writes its
//! holder line, and keeps the lock while it listens. When it lets go, it
//! closes its sockets, empties the file, then unlocks it. A holder that ends
//! without letting go leaves its holder line behind; the system unlocks the
//! file when the process ends.
//!
//! Example: viewer A holds port 5173, and viewer B's start of 5173 finds the
//! lock held. B waits on the lock. When A stops its forward, B's wait returns
//! and B starts 5173.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use koshi_core::compat::FORWARD_PORT_LOCK_FORMAT;

#[cfg(test)]
mod tests;

/// The lock on one loopback port this process listens on. Dropping it
/// empties the lock file, then unlocks it.
#[derive(Debug)]
pub struct ForwardPortLock {
    /// The open lock file, locked exclusively.
    lock_file: File,
}

impl ForwardPortLock {
    /// Take the lock of `port` in `port_lock_directory`, creating the folder
    /// and the file when they are missing, and write this process's holder
    /// line. `Ok(None)` when another open file holds the lock, or when the
    /// holder line names another process that still runs: that holder's
    /// exit closed its lock file, and its sockets may still be open.
    ///
    /// # Errors
    /// The [`io::Error`] of a folder or file that could not be created,
    /// opened, locked, read or written.
    pub fn try_take(port_lock_directory: &Path, port: u16) -> io::Result<Option<ForwardPortLock>> {
        let mut lock_file = open_lock_file(port_lock_directory, port)?;
        match lock_file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(lock_error)) => return Err(lock_error),
        }
        let mut previous_holder_text = String::new();
        lock_file.read_to_string(&mut previous_holder_text)?;
        if let Some((process_id, started_at)) = parse_holder_line(&previous_holder_text) {
            let is_other_holder_running = process_id != std::process::id()
                && koshi_host::process_tree::find_process_record(process_id)
                    .is_some_and(|process_record| process_record.started_at == started_at);
            if is_other_holder_running {
                return Ok(None);
            }
        }
        lock_file.set_len(0)?;
        lock_file.seek(SeekFrom::Start(0))?;
        lock_file.write_all(
            format_holder_line(std::process::id(), find_own_process_start()).as_bytes(),
        )?;
        Ok(Some(ForwardPortLock { lock_file }))
    }
}

impl Drop for ForwardPortLock {
    fn drop(&mut self) {
        let _ = self.lock_file.set_len(0);
        let _ = self.lock_file.unlock();
    }
}

/// Block until no holder holds the lock of `port` in `port_lock_directory`
/// and the port is free of it.
///
/// 1. Take the lock, waiting while another open file holds it.
/// 2. Read the holder line the file holds, and unlock it. The line stays
///    in the file for every other waiter.
/// 3. When the line names another process, that holder ended without
///    letting go: wait until its process has ended, which is after the
///    system closed its sockets. An empty file, a line that names this
///    process, or a line that does not read as a holder line waits for
///    nothing more.
///
/// # Errors
/// The [`io::Error`] of a file that could not be created, opened, locked or
/// read, or of a process end that could not be waited on.
pub fn wait_for_forward_port_release(port_lock_directory: &Path, port: u16) -> io::Result<()> {
    let mut lock_file = open_lock_file(port_lock_directory, port)?;
    loop {
        match lock_file.lock() {
            Ok(()) => break,
            Err(lock_error) if lock_error.kind() == io::ErrorKind::Interrupted => {}
            Err(lock_error) => return Err(lock_error),
        }
    }
    let mut holder_text = String::new();
    let read_outcome = lock_file.read_to_string(&mut holder_text);
    lock_file.unlock()?;
    read_outcome?;
    match parse_holder_line(&holder_text) {
        Some((process_id, started_at)) if process_id != std::process::id() => {
            koshi_host::process_tree::wait_for_process_end(process_id, started_at)
        }
        _ => Ok(()),
    }
}

/// The port lock folder of this user on this machine: `forward-ports`
/// under the per-user state folder, such as
/// `~/.local/state/koshi/forward-ports` on Linux. `None` when the state
/// folder cannot be resolved.
#[must_use]
pub fn resolve_forward_port_lock_directory() -> Option<PathBuf> {
    koshi_paths::resolve_state_directory()
        .map(|state_directory| state_directory.join("forward-ports"))
}

/// The lock file of `port` in `port_lock_directory`: `<port>.lock`.
#[must_use]
pub fn resolve_forward_port_lock_path(port_lock_directory: &Path, port: u16) -> PathBuf {
    port_lock_directory.join(format!("{port}.lock"))
}

/// Open the lock file of `port` for reading and writing, creating it and
/// its folder when they are missing. On Unix a created folder gets mode
/// `0700` and a created file mode `0600`.
fn open_lock_file(port_lock_directory: &Path, port: u16) -> io::Result<File> {
    let mut directory_builder = std::fs::DirBuilder::new();
    directory_builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut directory_builder, 0o700);
    directory_builder.create(port_lock_directory)?;
    let mut open_options = OpenOptions::new();
    open_options
        .read(true)
        .write(true)
        .create(true)
        .truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut open_options, 0o600);
    open_options.open(resolve_forward_port_lock_path(port_lock_directory, port))
}

/// The start time of this process, read once. `None` when the system does
/// not tell it.
fn find_own_process_start() -> Option<SystemTime> {
    static OWN_PROCESS_START: OnceLock<Option<SystemTime>> = OnceLock::new();
    *OWN_PROCESS_START.get_or_init(|| {
        koshi_host::process_tree::find_process_record(std::process::id())
            .map(|process_record| process_record.started_at)
    })
}

/// The holder line of the process `process_id` that started at
/// `started_at`: the format number, the process id and the start time in
/// nanoseconds after the Unix epoch, then a newline. A start time the system
/// did not tell is written as `0`. Example: `1 5000 1700000000000000000\n`.
fn format_holder_line(process_id: u32, started_at: Option<SystemTime>) -> String {
    let started_at_nanos = started_at
        .and_then(|started_at| started_at.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |since_epoch| since_epoch.as_nanos());
    format!(
        "{} {process_id} {started_at_nanos}\n",
        FORWARD_PORT_LOCK_FORMAT.maximum_version
    )
}

/// The process id and the start time a holder line names. `None` for an
/// empty text, a format number this build does not read, and a line that
/// does not hold exactly three numbers.
fn parse_holder_line(holder_text: &str) -> Option<(u32, SystemTime)> {
    let mut holder_fields = holder_text.split_ascii_whitespace();
    let format_number: u32 = holder_fields.next()?.parse().ok()?;
    if format_number != FORWARD_PORT_LOCK_FORMAT.maximum_version {
        return None;
    }
    let process_id: u32 = holder_fields.next()?.parse().ok()?;
    let started_at_nanos: u64 = holder_fields.next()?.parse().ok()?;
    if holder_fields.next().is_some() {
        return None;
    }
    Some((
        process_id,
        UNIX_EPOCH + Duration::from_nanos(started_at_nanos),
    ))
}
