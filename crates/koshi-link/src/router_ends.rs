//! The ends of the router of one runtime directory, and the lock a process
//! holds while it starts a router in the place of one that ended.
//!
//! The ends are in `router.ends` ([`resolve_router_end_log_path`]). A process
//! that holds [`RouterEndLog`] holds the exclusive lock of that file, so one
//! process at a time counts an end and starts a router. An end older than
//! [`ROUTER_END_WINDOW_DURATION`] does not count.
//!
//! Example: 20 sessions see the router end. Each one opens the log. The first
//! one counts the end and starts a router. The other 19 then find that router.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use koshi_core::compat::ROUTER_END_LOG_FORMAT;
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_tokens::hash_connection_token;
use koshi_ipc::router::resolve_router_end_log_path;

#[cfg(test)]
mod tests;

/// How long an end of the router counts: 5 minutes.
pub const ROUTER_END_WINDOW_DURATION: Duration = Duration::from_secs(5 * 60);

/// The number of counted ends at which no session starts the router again: 3.
pub const MAX_ROUTER_END_COUNT: usize = 3;

/// What a line names in the place of a token hash for a router that ended
/// before it answered.
const UNNAMED_ROUTER: &str = "-";

/// One end of the router.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RouterEnd {
    /// When a process counted the end, in milliseconds after the Unix epoch.
    ended_at_ms: u64,
    /// The hash of the connection token of the router that ended, or
    /// [`UNNAMED_ROUTER`].
    router_name: String,
}

/// The open end log of one runtime directory, locked exclusively. Dropping it
/// unlocks it.
#[derive(Debug)]
pub struct RouterEndLog {
    /// The open log file.
    log_file: File,
}

impl RouterEndLog {
    /// Open the end log of `runtime_directory`, creating it with mode `0600`
    /// when it is missing, and lock it. Blocks while another open file holds
    /// the lock.
    ///
    /// # Errors
    /// The [`io::Error`] of a file that could not be opened or locked.
    pub fn lock(runtime_directory: &Path) -> io::Result<RouterEndLog> {
        let mut open_options = OpenOptions::new();
        open_options
            .read(true)
            .write(true)
            .create(true)
            .truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut open_options, 0o600);
        let log_file = open_options.open(resolve_router_end_log_path(runtime_directory))?;
        wait_for_exclusive_lock(&log_file)?;
        Ok(RouterEndLog { log_file })
    }

    /// Count one end of the router at `now`, and say whether a router may be
    /// started in its place: `true` while fewer than
    /// [`MAX_ROUTER_END_COUNT`] ends count.
    ///
    /// `ended_router_token` is the connection token of the router that ended.
    /// An end of the same router that already counts is not counted again.
    /// `None` is a router that ended before it answered, and counts each time.
    /// Ends older than [`ROUTER_END_WINDOW_DURATION`], and ends after `now`,
    /// leave the log.
    ///
    /// # Errors
    /// The [`io::Error`] of a log that could not be read or written.
    pub fn count_router_end(
        &mut self,
        ended_router_token: Option<&ConnectionToken>,
        now: SystemTime,
    ) -> io::Result<bool> {
        let now_ms = compute_epoch_milliseconds(now);
        let mut log_bytes = Vec::new();
        self.log_file.seek(SeekFrom::Start(0))?;
        self.log_file.read_to_end(&mut log_bytes)?;
        let mut router_ends = parse_router_ends(&String::from_utf8_lossy(&log_bytes));
        router_ends.retain(|router_end| {
            now_ms
                .checked_sub(router_end.ended_at_ms)
                .is_some_and(|age_ms| u128::from(age_ms) < ROUTER_END_WINDOW_DURATION.as_millis())
        });
        let router_name = match ended_router_token {
            Some(ended_router_token) => hash_connection_token(ended_router_token),
            None => UNNAMED_ROUTER.to_string(),
        };
        let is_counted = router_name != UNNAMED_ROUTER
            && router_ends
                .iter()
                .any(|router_end| router_end.router_name == router_name);
        if !is_counted {
            router_ends.push(RouterEnd {
                ended_at_ms: now_ms,
                router_name,
            });
        }
        self.log_file.set_len(0)?;
        self.log_file.seek(SeekFrom::Start(0))?;
        self.log_file
            .write_all(format_router_ends(&router_ends).as_bytes())?;
        Ok(router_ends.len() < MAX_ROUTER_END_COUNT)
    }
}

/// Take the exclusive lock of `lock_file`. Blocks while another open file
/// holds it. A take that a signal interrupts is made again.
///
/// # Errors
/// The [`io::Error`] of a lock that could not be taken for another reason.
pub(crate) fn wait_for_exclusive_lock(lock_file: &File) -> io::Result<()> {
    loop {
        match lock_file.lock() {
            Err(lock_error) if lock_error.kind() == io::ErrorKind::Interrupted => {}
            lock_outcome => return lock_outcome,
        }
    }
}

/// `moment` in milliseconds after the Unix epoch. `0` for a moment before it.
fn compute_epoch_milliseconds(moment: SystemTime) -> u64 {
    moment
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|since_epoch| u64::try_from(since_epoch.as_millis()).ok())
        .unwrap_or(0)
}

/// The ends `log_text` holds, in file order. Empty for an empty text and for a
/// format number this build does not read. A line that is not a number and one
/// word is left out.
fn parse_router_ends(log_text: &str) -> Vec<RouterEnd> {
    let mut log_lines = log_text.lines();
    let format_number = log_lines.next().and_then(|line| line.parse::<u32>().ok());
    if format_number != Some(ROUTER_END_LOG_FORMAT.maximum_version) {
        return Vec::new();
    }
    log_lines
        .filter_map(|log_line| {
            let (ended_at_ms, router_name) = log_line.split_once(' ')?;
            Some(RouterEnd {
                ended_at_ms: ended_at_ms.parse().ok()?,
                router_name: router_name.to_string(),
            })
        })
        .collect()
}

/// The text of a log that holds `router_ends`, as
/// [`ROUTER_END_LOG_FORMAT`] states. Example: one end at `0` of a router that
/// did not answer gives `1\n0 -\n`.
fn format_router_ends(router_ends: &[RouterEnd]) -> String {
    let mut log_text = format!("{}\n", ROUTER_END_LOG_FORMAT.maximum_version);
    for router_end in router_ends {
        log_text.push_str(&format!(
            "{} {}\n",
            router_end.ended_at_ms, router_end.router_name
        ));
    }
    log_text
}
