//! Watching the config files a process reads, and reading them again each time
//! one changes.
//!
//! [`ConfigFileWatch::start`] starts the thread `koshi-config-watch`. The
//! thread places a watch on each file that [`WatchedConfigFiles`] lists when
//! it exists, and on the nearest folder at or above its parent that exists.
//! On Windows, `notify` places a watch on a file on the file's folder, and
//! reports the events of that file alone. On macOS, a watch follows the file by
//! its name in its folder, and the folder by its name in the folder above it.
//! No watch takes in what is below a subfolder.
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
#[cfg(target_os = "macos")]
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use notify::event::{MetadataKind, ModifyKind};
use notify::{Event, EventKind};
#[cfg(not(target_os = "macos"))]
use notify::{PathOp, Watcher};

#[cfg(target_os = "macos")]
use crate::folder_watcher::{FolderWatcher, FollowedNames, OpenedEntries, OTHER_NAMES_CHANGED};

#[cfg(test)]
mod tests;

/// How long the watch thread waits with no event that counts before it reads
/// the files.
pub const CONFIG_CHANGE_SETTLE_DURATION: Duration = Duration::from_millis(100);

/// The watches that the watch thread placed. Dropping it removes them.
#[cfg(target_os = "macos")]
type PlacedWatches = FolderWatcher;
/// The watches that the watch thread placed. Dropping it removes them.
#[cfg(not(target_os = "macos"))]
type PlacedWatches = notify::RecommendedWatcher;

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

/// What the watch thread waits for. However many events count while the thread
/// is busy, they leave one mark.
#[derive(Default)]
struct WatchSignal {
    signal_state: Mutex<WatchSignalState>,
    signal_changed: Condvar,
}

#[derive(Default)]
struct WatchSignalState {
    /// The paths an event counts for ([`list_counted_paths`]).
    counted_paths: Vec<PathBuf>,
    /// Whether an event counted since the thread last took the mark.
    has_counted_event: bool,
    /// Whether the [`ConfigFileWatch`] was dropped.
    is_stopped: bool,
}

impl WatchSignalState {
    /// Whether the thread has nothing to act on.
    fn is_quiet(&mut self) -> bool {
        !self.has_counted_event && !self.is_stopped
    }
}

impl WatchSignal {
    fn lock_state(&self) -> MutexGuard<'_, WatchSignalState> {
        self.signal_state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn set_counted_paths(&self, counted_paths: Vec<PathBuf>) {
        self.lock_state().counted_paths = counted_paths;
    }

    /// Mark `event_result`, which a placed watch reported, when it counts.
    fn note_event_result(&self, event_result: &notify::Result<Event>) {
        let mut signal_state = self.lock_state();
        if is_counted_event_result(event_result, &signal_state.counted_paths) {
            signal_state.has_counted_event = true;
            self.signal_changed.notify_one();
        }
    }

    /// End each wait of the thread from now on.
    fn stop(&self) {
        self.lock_state().is_stopped = true;
        self.signal_changed.notify_one();
    }

    /// Wait for an event that counts, and take its mark. Returns `false` after
    /// [`Self::stop`].
    fn wait_for_counted_event(&self) -> bool {
        let mut signal_state = self
            .signal_changed
            .wait_while(self.lock_state(), WatchSignalState::is_quiet)
            .unwrap_or_else(PoisonError::into_inner);
        signal_state.has_counted_event = false;
        !signal_state.is_stopped
    }

    /// Wait until [`CONFIG_CHANGE_SETTLE_DURATION`] passes with no event that
    /// counts. Returns `false` after [`Self::stop`].
    fn wait_for_settle(&self) -> bool {
        let mut signal_state = self.lock_state();
        loop {
            let (next_signal_state, wait_result) = self
                .signal_changed
                .wait_timeout_while(
                    signal_state,
                    CONFIG_CHANGE_SETTLE_DURATION,
                    WatchSignalState::is_quiet,
                )
                .unwrap_or_else(PoisonError::into_inner);
            signal_state = next_signal_state;
            if signal_state.is_stopped {
                return false;
            }
            if wait_result.timed_out() {
                return true;
            }
            signal_state.has_counted_event = false;
        }
    }
}

/// The running `koshi-config-watch` thread. Dropping it ends the thread and
/// removes every watch the thread placed.
pub struct ConfigFileWatch {
    /// Shared with the thread and the watches it places.
    watch_signal: Arc<WatchSignal>,
}

impl ConfigFileWatch {
    /// Start the `koshi-config-watch` thread on `watched_config_files`, as the
    /// [module documentation](self) states.
    ///
    /// # Errors
    /// The error of a thread that could not be started.
    pub fn start(watched_config_files: impl WatchedConfigFiles) -> io::Result<Self> {
        let watch_signal = Arc::new(WatchSignal::default());
        let thread_watch_signal = Arc::clone(&watch_signal);
        thread::Builder::new()
            .name("koshi-config-watch".to_string())
            .spawn(move || run_config_watch(watched_config_files, &thread_watch_signal))?;
        Ok(ConfigFileWatch { watch_signal })
    }
}

impl Drop for ConfigFileWatch {
    fn drop(&mut self) {
        self.watch_signal.stop();
    }
}

/// The body of the watch thread, as the [module documentation](self) states.
/// Returns once the [`ConfigFileWatch`] is dropped, and when
/// [`WatchedConfigFiles::reload_config_files`] returns `false`.
fn run_config_watch(
    mut watched_config_files: impl WatchedConfigFiles,
    watch_signal: &Arc<WatchSignal>,
) {
    let mut watched_file_paths = watched_config_files.list_watched_file_paths();
    let mut placed_watches = None;
    loop {
        let is_taking_readings = place_watches_and_reload(
            &mut watched_config_files,
            &mut watched_file_paths,
            &mut placed_watches,
            watch_signal,
        );
        if !is_taking_readings {
            return;
        }
        if !watch_signal.wait_for_counted_event() {
            return;
        }
        if !watch_signal.wait_for_settle() {
            return;
        }
    }
}

/// Place the watches on `watched_file_paths` and read the files, until the
/// read leaves the list of files the same. `placed_watches` holds the watches,
/// and `watch_signal` the paths an event counts for. The paths are set before
/// each read. Returns what the last
/// [`WatchedConfigFiles::reload_config_files`] returned.
fn place_watches_and_reload(
    watched_config_files: &mut impl WatchedConfigFiles,
    watched_file_paths: &mut Vec<PathBuf>,
    placed_watches: &mut Option<PlacedWatches>,
    watch_signal: &Arc<WatchSignal>,
) -> bool {
    loop {
        let (next_placed_watches, watch_failure_texts) =
            place_watches(watched_file_paths, watch_signal);
        *placed_watches = next_placed_watches;
        watch_signal.set_counted_paths(list_counted_paths(watched_file_paths));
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

/// A new watcher that notes its events in `watch_signal`, with one watch on
/// the [`find_watch_target`] of each of `watched_file_paths`, and one text per
/// watch that could not be placed. The watcher is `None` when it could not be
/// made.
#[cfg(not(target_os = "macos"))]
fn place_watches(
    watched_file_paths: &[PathBuf],
    watch_signal: &Arc<WatchSignal>,
) -> (Option<PlacedWatches>, Vec<String>) {
    let watcher_watch_signal = Arc::clone(watch_signal);
    let watcher_result = notify::recommended_watcher(move |event_result| {
        watcher_watch_signal.note_event_result(&event_result);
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
    let mut waiting_watch_operations: Vec<PathOp> = watch_targets
        .into_iter()
        .map(PathOp::watch_non_recursive)
        .collect();
    // An update ends at the first watch that fails. The next update places the
    // ones after it.
    while let Err(update_error) = watcher.update_paths(waiting_watch_operations) {
        let failed_target_text = match &update_error.origin {
            Some(failed_operation) => failed_operation.as_path().display().to_string(),
            None => "the config files".to_string(),
        };
        watch_failure_texts.push(format!(
            "could not watch {failed_target_text} for changes: {}",
            update_error.source
        ));
        if update_error.remaining.is_empty() {
            break;
        }
        waiting_watch_operations = update_error.remaining;
    }
    (Some(watcher), watch_failure_texts)
}

/// A new watcher that notes its events in `watch_signal`, with the watches that
/// [`list_followed_names`] gives for each of the [`list_counted_paths`] of
/// `watched_file_paths`, and one text per watch that could not be placed. The
/// watcher is `None` when it could not be made.
#[cfg(target_os = "macos")]
fn place_watches(
    watched_file_paths: &[PathBuf],
    watch_signal: &Arc<WatchSignal>,
) -> (Option<PlacedWatches>, Vec<String>) {
    let watcher_watch_signal = Arc::clone(watch_signal);
    let watcher_result = FolderWatcher::start(usize::MAX, move |event| {
        if event.kind != OTHER_NAMES_CHANGED {
            watcher_watch_signal.note_event_result(&Ok(event));
        }
    });
    let folder_watcher = match watcher_result {
        Ok(folder_watcher) => folder_watcher,
        Err(watcher_error) => {
            return (
                None,
                vec![format!(
                    "could not watch the config files for changes: {watcher_error}"
                )],
            );
        }
    };
    let followed_names: BTreeSet<(PathBuf, OsString)> = list_counted_paths(watched_file_paths)
        .iter()
        .flat_map(|counted_path| list_followed_names(counted_path))
        .collect();
    let mut watch_failure_texts = Vec::new();
    for (folder_path, entry_name) in followed_names {
        let watch_result = folder_watcher.watch(
            &folder_path,
            &FollowedNames::Named(BTreeSet::from([entry_name.clone()])),
            &mut OpenedEntries::default(),
        );
        if let Err(watch_error) = watch_result {
            watch_failure_texts.push(format!(
                "could not watch {} for changes: {watch_error}",
                folder_path.join(entry_name).display()
            ));
        }
    }
    (Some(folder_watcher), watch_failure_texts)
}

/// The names to follow for `config_file_path`, each with its folder: the next name
/// of the path in the nearest folder at or above its parent that exists, and,
/// when that folder is the file's own parent, the name of that folder in the
/// folder above it. Empty when no folder at or above its parent exists. Example:
/// `koshi.kdl` in `/home/user/.config/koshi`, and `koshi` in
/// `/home/user/.config`.
#[cfg(target_os = "macos")]
fn list_followed_names(config_file_path: &Path) -> Vec<(PathBuf, OsString)> {
    let mut followed_names = Vec::new();
    // The path of a name, and the folder that holds the name.
    let mut named_paths = config_file_path
        .ancestors()
        .filter_map(|named_path| Some((named_path.parent()?, named_path.file_name()?)));
    let nearest_name = named_paths.find(|(folder_path, _)| folder_path.is_dir());
    if let Some((folder_path, entry_name)) = nearest_name {
        followed_names.push((folder_path.to_path_buf(), entry_name.to_os_string()));
        // The folder above the config folder reports a move or a delete of it.
        if config_file_path.parent() == Some(folder_path) {
            followed_names.extend(named_paths.next().map(|(folder_path, entry_name)| {
                (folder_path.to_path_buf(), entry_name.to_os_string())
            }));
        }
    }
    followed_names
}

/// Where the watches for `config_file_path` go: the file when it exists, the
/// nearest folder at or above its parent that exists, and, when that folder is
/// the file's own parent, the folder above it, in that order. Empty when no
/// folder at or above its parent exists.
#[cfg(not(target_os = "macos"))]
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
