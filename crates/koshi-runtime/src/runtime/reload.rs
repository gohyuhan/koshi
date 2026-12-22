//! The `koshi.kdl` app-settings transaction: swapping a changed app config
//! into the running session.
//!
//! Config lives in separate files in the koshi config directory —
//! `koshi.kdl` (app settings), a `themes/<name>.kdl` color theme,
//! `keybinding.kdl` (key bindings) — and each file is read on its own.
//! `koshi.kdl` is the only one carrying session-owned settings, and the only
//! one the session stores. Each viewer reads and validates the colors and the
//! bindings for itself. A file arrives here already deserialized into its
//! partial config layer; discovering, reading, and deserializing the files is
//! the config loader's job.
//!
//! App settings are typed values and always apply. The transaction solves
//! every tab of every live session again with the new pane sizing, resizes
//! each PTY whose content rect changed, and yields one
//! [`Event::ConfigReloaded`] per live session.

use koshi_config::layer::{merge_client, merge_server, ConfigFileReading, PartialKoshiConfig};
use koshi_config::types::{ClientConfig, ServerConfig};
use koshi_core::event::{ConfigReloaded, Event};
use koshi_core::notification::NotificationSeverity;

use crate::server::Server;

impl Server {
    /// Swap in a reloaded `koshi.kdl`: replace the app-settings layer with
    /// `reloaded_app_config` and recompute both effective configs from it, the session's
    /// own and the viewer copy. `koshi.kdl` carries sections both sides own.
    /// The next pane spawns with the new shell and scrollback limits. Every
    /// tab of every live session is solved again with the new pane size floor
    /// and gap, in session-id order, and each PTY whose content rect changed
    /// is resized (`reflow_every_session`). A
    /// changed `pane-clipboard-writes` sets the `OSC 52` reading of every
    /// running pane
    /// (`find_maximum_pane_copy_byte_count`).
    ///
    /// `reloaded_app_config.theme` and `reloaded_app_config.keybindings` are set to `None` before
    /// the swap: the colors come from the theme file and the bindings from
    /// `keybinding.kdl`. Parsing `koshi.kdl` fills neither section; only a
    /// hand-built candidate carries one. The config loader resolves the theme
    /// `koshi.kdl` names and hands that file to the viewer.
    ///
    /// Returns the events of those solves and resizes, then one
    /// [`Event::ConfigReloaded`] per live session, both in session-id order.
    pub fn reload_app_config(&mut self, mut reloaded_app_config: PartialKoshiConfig) -> Vec<Event> {
        reloaded_app_config.theme = None;
        reloaded_app_config.keybindings = None;
        let previous_pane_clipboard_writes = self.config.pane_clipboard_writes;
        self.app_layer = reloaded_app_config;
        self.config = merge_app_layer_into_server_config(&self.app_layer);
        self.client_config = merge_app_layer_into_client_config(&self.app_layer);
        self.update_viewer_socket_variables();
        if self.config.pane_clipboard_writes != previous_pane_clipboard_writes {
            let pane_clipboard_writes = self.config.pane_clipboard_writes;
            self.kept_clipboard_text_by_session_id
                .retain(|_, clipboard_text| {
                    pane_clipboard_writes.should_allow_writes
                        && clipboard_text.len() <= pane_clipboard_writes.maximum_copy_byte_count
                });
            let maximum_pane_copy_byte_count = self.find_maximum_pane_copy_byte_count();
            for terminal_engine in self.terminal_engine_by_pane_id.values_mut() {
                terminal_engine.update_clipboard_copy_limit(maximum_pane_copy_byte_count);
            }
        }
        let mut emitted_events = self.update_every_session_pane_sizing();
        self.reflow_every_session(&mut emitted_events);
        emitted_events.extend(self.build_config_reloaded_events());
        emitted_events
    }

    /// Apply a read of `koshi.kdl` made after the file changed.
    ///
    /// Each of `new_config_warnings` posts one `Warning` with its own text to
    /// every live session's notification queue, in order
    /// ([`post_session_notification`](Self::post_session_notification)).
    /// Then the reading resolves against the running app-settings layer
    /// ([`ConfigFileReading::resolve_running_layer`]): a parsed file gives its
    /// layer, an absent file gives the built-in defaults, and a refused file
    /// keeps the running layer. A layer that differs from the running one
    /// applies through [`reload_app_config`](Self::reload_app_config), whose
    /// events are returned. A layer equal to the running one returns no event.
    pub fn apply_app_config_reading(
        &mut self,
        app_config_reading: ConfigFileReading<PartialKoshiConfig>,
        new_config_warnings: &[String],
    ) -> Vec<Event> {
        for session_id in self.list_session_ids() {
            for config_warning in new_config_warnings {
                self.post_session_notification(
                    session_id,
                    NotificationSeverity::Warning,
                    config_warning,
                    None,
                    None,
                );
            }
        }
        let mut next_app_layer = app_config_reading
            .resolve_running_layer(Some(self.app_layer.clone()))
            .unwrap_or_default();
        next_app_layer.theme = None;
        next_app_layer.keybindings = None;
        if next_app_layer == self.app_layer {
            return Vec::new();
        }
        self.reload_app_config(next_app_layer)
    }

    /// Apply the `koshi.kdl` settings read at startup, before any session
    /// exists.
    ///
    /// `startup_app_config` is `None` when the file is absent or failed to load; the built-in
    /// defaults then stand. No session exists yet, so the events
    /// [`reload_app_config`](Self::reload_app_config) returns are dropped.
    pub fn load_startup_config(&mut self, startup_app_config: Option<PartialKoshiConfig>) {
        if let Some(startup_app_config) = startup_app_config {
            let _ = self.reload_app_config(startup_app_config);
        }
    }

    /// One [`Event::ConfigReloaded`] per live session, in session-id order.
    fn build_config_reloaded_events(&self) -> Vec<Event> {
        self.list_session_ids()
            .into_iter()
            .map(|session_id| Event::ConfigReloaded(ConfigReloaded { session_id }))
            .collect()
    }
}

/// Merge the stored `koshi.kdl` layer onto the built-in defaults, keeping the
/// sections the session owns.
pub(crate) fn merge_app_layer_into_server_config(app_layer: &PartialKoshiConfig) -> ServerConfig {
    merge_server(ServerConfig::default(), vec![app_layer.clone()])
}

/// Merge the stored `koshi.kdl` layer onto the built-in defaults, keeping the
/// sections one viewer owns. This is the copy the session itself reads; each
/// viewer folds its own from its own files.
pub(crate) fn merge_app_layer_into_client_config(app_layer: &PartialKoshiConfig) -> ClientConfig {
    merge_client(ClientConfig::default(), vec![app_layer.clone()])
}

#[cfg(test)]
mod tests;
