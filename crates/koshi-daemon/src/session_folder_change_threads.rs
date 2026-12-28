//! The threads of a mounted session folder that run each change of an entry on
//! the server, and each request about an entry that a rename or a delete holds.
//! At most `MAX_CHANGE_THREAD_COUNT` of them run at one time.
//!
//! Example: 300 programs each rename a file whose edit is on its way to the
//! server. 256 renames wait, each on a thread of its own. Each of the other 44
//! runs on the thread that took its request, waits for no send and no change,
//! and ends at once.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::session_folder::running_changes::run_without_change_wait;

#[cfg(test)]
mod tests;

/// The most change threads that run at one time for one mounted folder.
pub(crate) const MAX_CHANGE_THREAD_COUNT: usize = 256;

/// The change threads of one mounted session folder.
#[derive(Default)]
pub(crate) struct ChangeThreads {
    running_thread_count: Arc<AtomicUsize>,
}

/// The place of one change thread. Dropping it frees the place.
struct ChangeThreadPlace {
    running_thread_count: Arc<AtomicUsize>,
}

impl Drop for ChangeThreadPlace {
    fn drop(&mut self) {
        self.running_thread_count.fetch_sub(1, Ordering::SeqCst);
    }
}

impl ChangeThreads {
    /// Run `change` with `send_wait_limit` on a thread of its own. While
    /// [`MAX_CHANGE_THREAD_COUNT`] run, and when the thread does not start, run
    /// it on this thread with a limit of 0, as [`run_without_change_wait`]
    /// states. `change` takes the limit of its wait for the send of an edit and
    /// for an earlier change, `None` for no limit.
    pub(crate) fn run(
        &self,
        send_wait_limit: Option<Duration>,
        change: impl FnOnce(Option<Duration>) + Send + 'static,
    ) {
        let Some(thread_place) = self.take_place() else {
            run_without_change_wait(|| change(Some(Duration::ZERO)));
            return;
        };
        let change_slot = Arc::new(Mutex::new(Some(change)));
        let thread_change_slot = Arc::clone(&change_slot);
        let spawn_result = std::thread::Builder::new()
            .name("koshi-session-folder-change".to_string())
            .spawn(move || {
                let _thread_place = thread_place;
                if let Some(change) = take_change(&thread_change_slot) {
                    change(send_wait_limit);
                }
            });
        if let Err(spawn_error) = spawn_result {
            tracing::warn!(%spawn_error, "a session folder change runs on the thread of its request");
            if let Some(change) = take_change(&change_slot) {
                run_without_change_wait(|| change(Some(Duration::ZERO)));
            }
        }
    }

    /// Take the place of one thread, or `None` while every place is taken.
    fn take_place(&self) -> Option<ChangeThreadPlace> {
        self.running_thread_count
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |thread_count| {
                (thread_count < MAX_CHANGE_THREAD_COUNT).then_some(thread_count + 1)
            })
            .ok()?;
        Some(ChangeThreadPlace {
            running_thread_count: Arc::clone(&self.running_thread_count),
        })
    }
}

/// Take the change out of `change_slot`.
fn take_change<Change>(change_slot: &Mutex<Option<Change>>) -> Option<Change> {
    change_slot
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
}
