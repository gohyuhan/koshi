//! The program that `koshi autostart on` registers with the system:
//! `koshi serve-router --autostart`.
//!
//! On Linux and macOS the program becomes the router, and the system starts it
//! again after a failure
//! ([`serve_autostarted_router`](crate::autostart::serve_autostarted_router)). While another router
//! runs, it waits for the end of that router process. On Windows, the system
//! starts no program again, so the program stays beside the router and starts
//! the next one ([`supervise_router`](crate::autostart::supervise_router)).
//!
//! Both count the ends of the router in the
//! [`RouterEndLog`](koshi_link::router_ends::RouterEndLog) that the sessions
//! use. At [`MAX_ROUTER_END_COUNT`](koshi_link::router_ends::MAX_ROUTER_END_COUNT)
//! ends the program returns with no failure, and the system starts no other
//! one. A program whose registration file is gone returns at the next end of
//! the router.

use std::io;
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;

use koshi_host::process_tree::find_process_record;
use koshi_ipc::endpoint::EndpointFile;
use koshi_ipc::router::resolve_router_endpoint_path;
use koshi_link::router_client::{is_router_listening, is_router_running};

use crate::router_watch::{start_router_after_end, wait_for_router_end};

#[cfg(test)]
mod tests;

/// What [`serve_autostarted_router`] asks its caller to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutostartOutcome {
    /// End the process with no failure.
    End,
    /// The router this process waited for ended. Start the program again. The
    /// new process runs the program file that is on disk.
    StartProgramAgain,
}

/// Run the router of `runtime_directory` through `serve_router` when no other
/// one runs, and wait while one does.
///
/// `registration_file` is the file that registers this program, or `None` for a
/// program that another init system runs. `serve_router` runs the router and
/// returns when it ends; it returns `Ok` at once when another router holds the
/// router lock.
///
/// # Errors
/// The failure of `serve_router` while fewer than 3 ends count, a panic in it
/// included, and the failure of a router process or an end log that cannot be
/// read.
pub fn serve_autostarted_router(
    runtime_directory: &Path,
    registration_file: Option<&Path>,
    mut serve_router: impl FnMut() -> Result<(), String>,
) -> Result<AutostartOutcome, String> {
    loop {
        if !is_still_registered(registration_file) {
            return Ok(AutostartOutcome::End);
        }
        if let Some(router_endpoint) = load_other_router_endpoint(runtime_directory) {
            if find_process_record(router_endpoint.process_id).is_some()
                || is_router_listening(&router_endpoint)
            {
                let mut last_router_token = Some(router_endpoint.connection_token);
                let Some(ended_router_token) =
                    wait_for_router_end(runtime_directory, &mut last_router_token)
                        .map_err(|watch_error| watch_error.to_string())?
                else {
                    return Ok(AutostartOutcome::End);
                };
                if !count_end(runtime_directory, Some(&ended_router_token))? {
                    return Ok(AutostartOutcome::End);
                }
                match load_other_router_endpoint(runtime_directory) {
                    Some(next_router) if find_process_record(next_router.process_id).is_some() => {
                        if is_router_listening(&next_router) {
                            continue;
                        }
                        // The process id names a process that is no router.
                    }
                    _ => return Ok(AutostartOutcome::StartProgramAgain),
                }
            } else if !count_end(runtime_directory, Some(&router_endpoint.connection_token))? {
                return Ok(AutostartOutcome::End);
            }
        }

        let served = panic::catch_unwind(AssertUnwindSafe(&mut serve_router))
            .unwrap_or_else(|_| Err("the router panicked".to_string()));
        match served {
            // Another router holds the lock: wait for it.
            Ok(()) if is_router_running(runtime_directory) => {}
            Ok(()) => return Ok(AutostartOutcome::End),
            Err(router_error) => {
                // A router that wrote its endpoint file is counted by the next
                // start, which reads that file.
                let is_file_left =
                    EndpointFile::load_from_path(&resolve_router_endpoint_path(runtime_directory))
                        .is_ok_and(|router_endpoint| {
                            router_endpoint.process_id == std::process::id()
                        });
                if !is_file_left && !count_end(runtime_directory, None)? {
                    return Ok(AutostartOutcome::End);
                }
                return Err(router_error);
            }
        }
    }
}

/// Keep a router running for `runtime_directory`, from a process that is not
/// the router. `start_next_router` starts a router and returns once it answers.
/// `registration_file` is as in [`serve_autostarted_router`].
///
/// Returns when a router ended on purpose with no router after it, when the
/// ends reach the limit, and when the registration file is gone at the end of
/// a router.
///
/// # Errors
/// The failure of a router process or an end log that cannot be read.
pub fn supervise_router(
    runtime_directory: &Path,
    registration_file: Option<&Path>,
    mut start_next_router: impl FnMut() -> io::Result<()>,
) -> io::Result<()> {
    if !is_still_registered(registration_file) {
        return Ok(());
    }
    if !is_router_running(runtime_directory)
        && start_next_router().is_err()
        && !start_router_after_end(runtime_directory, None, &mut start_next_router)?
    {
        return Ok(());
    }
    let mut last_router_token = None;
    loop {
        let Some(ended_router_token) =
            wait_for_router_end(runtime_directory, &mut last_router_token)?
        else {
            return Ok(());
        };
        if !is_still_registered(registration_file)
            || !start_router_after_end(
                runtime_directory,
                Some(&ended_router_token),
                &mut start_next_router,
            )?
        {
            return Ok(());
        }
    }
}

/// Whether `registration_file` is still there. `true` for `None`.
fn is_still_registered(registration_file: Option<&Path>) -> bool {
    registration_file.is_none_or(Path::exists)
}

/// The endpoint file of `runtime_directory` when it names a router in another
/// process than this one.
fn load_other_router_endpoint(runtime_directory: &Path) -> Option<EndpointFile> {
    EndpointFile::load_from_path(&resolve_router_endpoint_path(runtime_directory))
        .ok()
        .filter(|router_endpoint| router_endpoint.process_id != std::process::id())
}

/// Count one end of the router, as [`start_router_after_end`] does with no
/// router to start. `false` when the ends reach the limit.
///
/// # Errors
/// The failure of the end log.
fn count_end(
    runtime_directory: &Path,
    ended_router_token: Option<&koshi_ipc::protocol::ConnectionToken>,
) -> Result<bool, String> {
    start_router_after_end(runtime_directory, ended_router_token, &mut || Ok(()))
        .map_err(|log_error| format!("the router end log cannot be used: {log_error}"))
}
