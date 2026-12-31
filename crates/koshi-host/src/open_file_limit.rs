//! The number of files and sockets this process may hold open at once: the
//! soft `RLIMIT_NOFILE` of a Unix process.
//!
//! [`raise_open_file_limit`] raises the limit of this process, and
//! [`restore_open_file_limit_in_child`] gives a program this process starts the
//! limit from before the raise. Windows has no such limit, and there both do
//! nothing.

use std::process::Command;
#[cfg(unix)]
use std::sync::OnceLock;

/// The limit [`raise_open_file_limit`] raises this process to.
#[cfg(unix)]
const RAISED_OPEN_FILE_LIMIT: u64 = 32_768;

/// The limit from before the first raise of this process.
#[cfg(unix)]
static ORIGINAL_OPEN_FILE_LIMIT: OnceLock<u64> = OnceLock::new();

/// The soft and the hard limit of this process, or `None` when the kernel gives
/// none.
#[cfg(unix)]
fn read_resource_limit() -> Option<libc::rlimit> {
    let mut resource_limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `getrlimit` writes one `rlimit` to `resource_limit`, which lives
    // for the call.
    let read_status = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut resource_limit) };
    (read_status == 0).then_some(resource_limit)
}

/// The soft limit of this process now, or `None` when the kernel gives none.
#[cfg(unix)]
#[must_use]
pub fn read_open_file_limit() -> Option<u64> {
    read_resource_limit().map(|resource_limit| resource_limit.rlim_cur)
}

/// Raise the soft limit of this process to 32768, or to its hard limit when that
/// is lower. A limit that is already as high stays.
///
/// The first call records the limit from before the raise, for the programs this
/// process starts. `handed_over_limit` is recorded in its place: the limit that
/// the previous program of this process recorded.
///
/// Example: with a soft limit of 1024 and a hard limit of 524288, the soft limit
/// becomes 32768, and a program this process starts gets 1024.
pub fn raise_open_file_limit(handed_over_limit: Option<u64>) {
    #[cfg(unix)]
    {
        let Some(mut resource_limit) = read_resource_limit() else {
            return;
        };
        ORIGINAL_OPEN_FILE_LIMIT
            .get_or_init(|| handed_over_limit.unwrap_or(resource_limit.rlim_cur));
        let raised_limit = RAISED_OPEN_FILE_LIMIT.min(resource_limit.rlim_max);
        if resource_limit.rlim_cur < raised_limit {
            resource_limit.rlim_cur = raised_limit;
            // SAFETY: `setrlimit` reads one `rlimit`, which lives for the call.
            // A refused raise leaves the limit as it was.
            let _ = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &resource_limit) };
        }
    }
    #[cfg(not(unix))]
    let _ = handed_over_limit;
}

/// The limit from before the first [`raise_open_file_limit`] of this process, or
/// `None` when it raised none.
#[must_use]
pub fn get_original_open_file_limit() -> Option<u64> {
    #[cfg(unix)]
    {
        ORIGINAL_OPEN_FILE_LIMIT.get().copied()
    }
    #[cfg(not(unix))]
    None
}

/// Set `command` to start its program with the limit from before the first
/// [`raise_open_file_limit`] of this process. Does nothing when this process
/// raised none.
///
/// Hands back the same `command` for the caller to spawn.
pub fn restore_open_file_limit_in_child(command: &mut Command) -> &mut Command {
    #[cfg(unix)]
    if let Some(original_limit) = get_original_open_file_limit() {
        use std::os::unix::process::CommandExt;
        // SAFETY: the hook runs in the child between fork and exec. It reads its
        // captured value and calls `getrlimit` and `setrlimit` alone.
        unsafe {
            command.pre_exec(move || {
                let Some(mut resource_limit) = read_resource_limit() else {
                    return Err(std::io::Error::last_os_error());
                };
                resource_limit.rlim_cur = original_limit;
                if libc::setrlimit(libc::RLIMIT_NOFILE, &resource_limit) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    command
}

#[cfg(all(test, unix))]
mod tests;
