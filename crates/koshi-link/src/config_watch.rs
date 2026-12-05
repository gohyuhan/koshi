//! Watching the config files a process reads, and reading them again each time
//! one changes.
//!
//! [`ConfigFileWatch::start`] starts the thread `koshi-config-watch`. The
//! thread places a watch on each file that [`WatchedConfigFiles`] lists when
//! it exists, and on the nearest folder at or above its parent that exists.
//! On Windows, `notify` places a watch on a file on the file's folder, and
//! reports the events of that file alone.
//!
//! An event counts when it is not an access, and one of its paths is a listed
//! file or a folder above one. An event with no path, and an error the watch
//! reports, count too. Example: with `/home/user/.config/koshi/koshi.kdl`
//! listed, a write to `/home/user/.config/koshi/logs/koshi.log` does not
//! count, and the creation of `/home/user/.config/koshi` counts.
//!
//! After an event that counts, the thread waits until
//! [`CONFIG_CHANGE_SETTLE_DURATION`] passes with no other event that counts.
//! Then it places every watch again and calls
//! [`WatchedConfigFiles::reload_config_files`]. When the list of files then
//! differs, the thread places the watches on the new list and calls it again,
//! until the list stays the same. The thread also does this once when it
//! starts.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::{Duration, Instant};

use notify::event::{MetadataKind, ModifyKind};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

#[cfg(test)]
mod tests;

/// How long the watch thread waits with no event that counts before it reads
/// the files.
pub const CONFIG_CHANGE_SETTLE_DURATION: Duration = Duration::from_millis(100);

/// The config files one process reads, and what it does with a new reading of
/// them.
pub trait WatchedConfigFiles: Send + 'static {
    /// The paths of the files the process reads now.
    fn list_watched_file_paths(&self) -> Vec<PathBuf>;

    /// Read the files again, and hand the process what the read changed.
    ///
    /// `watch_failure_texts` holds one text per watch that could not be
    /// placed, such as `could not watch /home/user/.config/koshi for changes:
    /// No space left on device (os error 28)`. Returns `false` when the
    /// process takes no more readings, and the watch thread then ends.
    fn reload_config_files(&mut self, watch_failure_texts: Vec<String>) -> bool;
}

/// The entries of `config_warnings` that `previous_config_warnings` does not
/// hold, in order. Example: `["a", "b"]` after `["a"]` gives `["b"]`.
#[must_use]
pub fn list_new_config_warnings(
    previous_config_warnings: &[String],
    config_warnings: &[String],
) -> Vec<String> {
    config_warnings
        .iter()
        .filter(|config_warning| !previous_config_warnings.contains(config_warning))
        .cloned()
        .collect()
}

/// One message to the watch thread.
enum WatchMessage {
    /// An event, or an error, that a placed watch reported.
    FileEvent(notify::Result<Event>),
    /// The [`ConfigFileWatch`] was dropped.
    Stop,
}

/// The running `koshi-config-watch` thread. Dropping it ends the thread and
/// removes every watch the thread placed.
pub struct ConfigFileWatch {
    /// The channel the thread reads its messages from.
    watch_message_sender: Sender<WatchMessage>,
}

impl ConfigFileWatch {
    /// Start the `koshi-config-watch` thread on `watched_config_files`, as the
    /// [module documentation](self) states.
    ///
    /// # Errors
    /// The error of a thread that could not be started.
    pub fn start(watched_config_files: impl WatchedConfigFiles) -> io::Result<Self> {
        let (watch_message_sender, watch_message_receiver) = mpsc::channel();
        let event_sender = watch_message_sender.clone();
        thread::Builder::new()
            .name("koshi-config-watch".to_string())
            .spawn(move || {
                run_config_watch(watched_config_files, &event_sender, &watch_message_receiver);
            })?;
        Ok(ConfigFileWatch {
            watch_message_sender,
        })
    }
}

impl Drop for ConfigFileWatch {
    fn drop(&mut self) {
        let _ = self.watch_message_sender.send(WatchMessage::Stop);
    }
}

/// The body of the watch thread, as the [module documentation](self) states.
/// Returns on [`WatchMessage::Stop`], and when
/// [`WatchedConfigFiles::reload_config_files`] returns `false`.
fn run_config_watch(
    mut watched_config_files: impl WatchedConfigFiles,
    event_sender: &Sender<WatchMessage>,
    watch_message_receiver: &Receiver<WatchMessage>,
) {
    let mut watched_file_paths = watched_config_files.list_watched_file_paths();
    let mut placed_watches = None;
    let mut counted_paths = Vec::new();
    loop {
        let is_taking_readings = place_watches_and_reload(
            &mut watched_config_files,
            &mut watched_file_paths,
            &mut placed_watches,
            &mut counted_paths,
            event_sender,
        );
        if !is_taking_readings {
            return;
        }
        if !wait_for_counted_event(watch_message_receiver, &counted_paths) {
            return;
        }
        if !wait_for_settle(watch_message_receiver, &counted_paths) {
            return;
        }
    }
}

/// Place the watches on `watched_file_paths` and read the files, until the
/// read leaves the list of files the same. `placed_watches` and
/// `counted_paths` hold the watches and the paths an event counts for. Returns
/// what the last [`WatchedConfigFiles::reload_config_files`] returned.
fn place_watches_and_reload(
    watched_config_files: &mut impl WatchedConfigFiles,
    watched_file_paths: &mut Vec<PathBuf>,
    placed_watches: &mut Option<RecommendedWatcher>,
    counted_paths: &mut Vec<PathBuf>,
    event_sender: &Sender<WatchMessage>,
) -> bool {
    loop {
        let (next_placed_watches, watch_failure_texts) =
            place_watches(watched_file_paths, event_sender);
        *placed_watches = next_placed_watches;
        *counted_paths = list_counted_paths(watched_file_paths);
        if !watched_config_files.reload_config_files(watch_failure_texts) {
            return false;
        }
        let next_watched_file_paths = watched_config_files.list_watched_file_paths();
        if next_watched_file_paths == *watched_file_paths {
            return true;
        }
        *watched_file_paths = next_watched_file_paths;
    }
}

/// Wait for a message that counts ([`is_counted_event`]). Returns `false` on
/// [`WatchMessage::Stop`].
fn wait_for_counted_event(
    watch_message_receiver: &Receiver<WatchMessage>,
    counted_paths: &[PathBuf],
) -> bool {
    loop {
        match watch_message_receiver.recv() {
            Ok(WatchMessage::FileEvent(event_result)) => {
                if is_counted_event_result(&event_result, counted_paths) {
                    return true;
                }
            }
            Ok(WatchMessage::Stop) | Err(_) => return false,
        }
    }
}

/// Wait until [`CONFIG_CHANGE_SETTLE_DURATION`] passes with no message that
/// counts. A message that does not count leaves the wait as it is. Returns
/// `false` on [`WatchMessage::Stop`].
fn wait_for_settle(
    watch_message_receiver: &Receiver<WatchMessage>,
    counted_paths: &[PathBuf],
) -> bool {
    let mut settled_at = Instant::now() + CONFIG_CHANGE_SETTLE_DURATION;
    loop {
        let remaining_duration = settled_at.saturating_duration_since(Instant::now());
        match watch_message_receiver.recv_timeout(remaining_duration) {
            Ok(WatchMessage::FileEvent(event_result)) => {
                if is_counted_event_result(&event_result, counted_paths) {
                    settled_at = Instant::now() + CONFIG_CHANGE_SETTLE_DURATION;
                }
            }
            Err(RecvTimeoutError::Timeout) => return true,
            Ok(WatchMessage::Stop) | Err(RecvTimeoutError::Disconnected) => return false,
        }
    }
}

/// Whether `event_result` counts: an error the watch reported, written to
/// the log at warn level, or an event [`is_counted_event`] counts.
fn is_counted_event_result(
    event_result: &notify::Result<Event>,
    counted_paths: &[PathBuf],
) -> bool {
    match event_result {
        Ok(event) => is_counted_event(event, counted_paths),
        Err(watch_error) => {
            tracing::warn!(%watch_error, "the config watch reported an error; the config files are read again");
            true
        }
    }
}

/// Whether `event` counts: it is not an access and not an access-time
/// change, and it has no path, or one of its paths is one of `counted_paths`
/// or a folder above one.
fn is_counted_event(event: &Event, counted_paths: &[PathBuf]) -> bool {
    if event.kind.is_access() {
        return false;
    }
    if event.kind == EventKind::Modify(ModifyKind::Metadata(MetadataKind::AccessTime)) {
        return false;
    }
    if event.paths.is_empty() {
        return true;
    }
    event.paths.iter().any(|event_path| {
        counted_paths
            .iter()
            .any(|counted_path| counted_path.starts_with(event_path))
    })
}

/// The paths an event counts for: each of `watched_file_paths`, and the same
/// path with its nearest existing folder resolved through every symbolic link
/// ([`resolve_real_path`]) when that differs.
fn list_counted_paths(watched_file_paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut counted_paths = Vec::new();
    for watched_file_path in watched_file_paths {
        counted_paths.push(watched_file_path.clone());
        if let Some(real_path) = resolve_real_path(watched_file_path) {
            if real_path != *watched_file_path {
                counted_paths.push(real_path);
            }
        }
    }
    counted_paths
}

/// `config_file_path` with the file, or the nearest folder above it that
/// exists, resolved through every symbolic link, and the parts below that
/// folder joined back on. Example: with `/var` a link to `/private/var`,
/// `/var/koshi/koshi.kdl` with no `koshi` folder gives
/// `/private/var/koshi/koshi.kdl`. `None` when no part of the path exists.
fn resolve_real_path(config_file_path: &Path) -> Option<PathBuf> {
    for existing_path in config_file_path.ancestors() {
        let Ok(real_existing_path) = fs::canonicalize(existing_path) else {
            continue;
        };
        let missing_part = config_file_path.strip_prefix(existing_path).ok()?;
        return Some(real_existing_path.join(missing_part));
    }
    None
}

/// A new watcher that sends its events to `event_sender`, with one watch on
/// the [`find_watch_target`] of each of `watched_file_paths`, and one text per
/// watch that could not be placed. The watcher is `None` when it could not
/// be made.
fn place_watches(
    watched_file_paths: &[PathBuf],
    event_sender: &Sender<WatchMessage>,
) -> (Option<RecommendedWatcher>, Vec<String>) {
    let watcher_event_sender = event_sender.clone();
    let watcher_result = notify::recommended_watcher(move |event_result| {
        let _ = watcher_event_sender.send(WatchMessage::FileEvent(event_result));
    });
    let mut watcher = match watcher_result {
        Ok(watcher) => watcher,
        Err(watcher_error) => {
            return (
                None,
                vec![format!(
                    "could not watch the config files for changes: {watcher_error}"
                )],
            );
        }
    };
    let watch_targets: BTreeSet<PathBuf> = watched_file_paths
        .iter()
        .flat_map(|watched_file_path| list_watch_targets(watched_file_path))
        .collect();
    let mut watch_failure_texts = Vec::new();
    for watch_target in &watch_targets {
        if let Err(watch_error) = watcher.watch(watch_target, RecursiveMode::NonRecursive) {
            watch_failure_texts.push(format!(
                "could not watch {} for changes: {watch_error}",
                watch_target.display()
            ));
        }
    }
    (Some(watcher), watch_failure_texts)
}

/// Where the watches for `config_file_path` go: the file when it exists, the
/// nearest folder at or above its parent that exists, and, when that folder is
/// the file's own parent, the folder above it, in that order. Empty when no
/// folder at or above its parent exists.
fn list_watch_targets(config_file_path: &Path) -> Vec<PathBuf> {
    let mut watch_targets = Vec::new();
    if config_file_path.is_file() {
        watch_targets.push(config_file_path.to_path_buf());
    }
    let Some(parent_path) = config_file_path.parent() else {
        return watch_targets;
    };
    let Some(folder_path) = parent_path
        .ancestors()
        .find(|folder_path| folder_path.is_dir())
    else {
        return watch_targets;
    };
    watch_targets.push(folder_path.to_path_buf());
    // The folder above the config folder reports a move or a delete of it.
    if folder_path == parent_path {
        if let Some(grandparent_path) = folder_path.parent().filter(|path| path.is_dir()) {
            watch_targets.push(grandparent_path.to_path_buf());
        }
    }
    watch_targets
}
