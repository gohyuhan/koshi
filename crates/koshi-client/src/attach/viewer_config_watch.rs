//! The viewer's config watch. `koshi.kdl`, the color theme it selects, and
//! `keybinding.kdl` are read again each time one of them changes
//! ([`koshi_link::config_watch`]). Each reading that differs from the one
//! before it reaches the attach loop as [`Incoming::ConfigFilesRead`], and
//! applies to the viewer there ([`apply_config_files_read`]).

use std::path::{Path, PathBuf};
use std::sync::mpsc::SyncSender;

use koshi_config::layer::ViewerConfigReading;
use koshi_link::config::{
    list_viewer_config_file_paths, load_app_config_file, read_viewer_config_files,
};
use koshi_link::config_watch::{list_new_config_warnings, ConfigFileWatch, WatchedConfigFiles};

use super::Incoming;
use crate::{terminal, Client};

#[cfg(test)]
mod tests;

/// One reading of the viewer's config files, as the attach loop takes it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ConfigFilesRead {
    /// The reading.
    pub(crate) viewer_config_reading: ViewerConfigReading,
    /// The warnings of the reading that the reading before it did not give,
    /// in the reading's order.
    pub(crate) new_config_warnings: Vec<String>,
}

/// The viewer's config files in one config directory, and the last reading
/// of them.
struct ViewerConfigFiles {
    /// The folder that holds the files.
    config_directory: PathBuf,
    /// The reading the viewer runs on.
    last_viewer_config_reading: ViewerConfigReading,
    /// The attach loop's channel.
    incoming_sender: SyncSender<Incoming>,
}

impl ViewerConfigFiles {
    /// Record `viewer_config_reading` as the last reading, and give what the
    /// attach loop takes for it. `None` when it equals the last reading.
    fn record_reading(
        &mut self,
        viewer_config_reading: ViewerConfigReading,
    ) -> Option<ConfigFilesRead> {
        if viewer_config_reading == self.last_viewer_config_reading {
            return None;
        }
        let new_config_warnings = list_new_config_warnings(
            &self.last_viewer_config_reading.config_warnings,
            &viewer_config_reading.config_warnings,
        );
        self.last_viewer_config_reading = viewer_config_reading.clone();
        Some(ConfigFilesRead {
            viewer_config_reading,
            new_config_warnings,
        })
    }
}

impl WatchedConfigFiles for ViewerConfigFiles {
    fn list_watched_file_paths(&self) -> Vec<PathBuf> {
        list_viewer_config_file_paths(
            &self.config_directory,
            self.last_viewer_config_reading
                .selected_theme_name
                .as_deref(),
        )
    }

    fn reload_config_files(&mut self, watch_failure_texts: Vec<String>) -> bool {
        let mut viewer_config_reading = read_viewer_config_files(
            Some(&self.config_directory),
            load_app_config_file(Some(&self.config_directory)),
            self.last_viewer_config_reading.selected_theme_name.clone(),
        );
        viewer_config_reading
            .config_warnings
            .extend(watch_failure_texts);
        let Some(config_files_read) = self.record_reading(viewer_config_reading) else {
            return true;
        };
        self.incoming_sender
            .send(Incoming::ConfigFilesRead(Box::new(config_files_read)))
            .is_ok()
    }
}

/// Start the config watch of a viewer that runs on `startup_reading`, the
/// reading of its files in `config_directory` it started with. Each later
/// reading that differs goes to `incoming_sender`.
///
/// # Errors
/// The text `could not start the config watch: <error>; config changes apply
/// at the next attach` when the watch thread cannot start.
pub(super) fn start_viewer_config_watch(
    config_directory: &Path,
    startup_reading: ViewerConfigReading,
    incoming_sender: SyncSender<Incoming>,
) -> Result<ConfigFileWatch, String> {
    ConfigFileWatch::start(ViewerConfigFiles {
        config_directory: config_directory.to_path_buf(),
        last_viewer_config_reading: startup_reading,
        incoming_sender,
    })
    .map_err(|watch_start_error| {
        format!(
            "could not start the config watch: {watch_start_error}; config changes apply at the \
             next attach"
        )
    })
}

/// Apply `config_files_read` to `client`
/// ([`Client::apply_reloaded_config_reading`]), write each new warning to the
/// log at warn level, and post the new warnings and the keymap's outcome
/// ([`terminal::post_config_findings`]).
pub(super) fn apply_config_files_read(client: &mut Client, config_files_read: ConfigFilesRead) {
    let ConfigFilesRead {
        viewer_config_reading,
        new_config_warnings,
    } = config_files_read;
    tracing::info!("the config files changed and were read again");
    for config_warning in &new_config_warnings {
        tracing::warn!("{config_warning}");
    }
    let conflict_report = client.apply_reloaded_config_reading(viewer_config_reading);
    terminal::post_config_findings(client, &new_config_warnings, conflict_report.as_ref());
}
