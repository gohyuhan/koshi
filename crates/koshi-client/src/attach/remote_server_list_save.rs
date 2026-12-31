//! Writes the values that an `Always` answer adds to a list of a server's
//! `remote-server` block in `koshi.kdl`: `share-sockets` and
//! `allow-forward-targets`.
//!
//! One worker thread per [`RemoteServerListSaver`] writes one value at a time.
//! It starts at the first save. A failed write posts `<key> was not saved:
//! <detail>` and leaves the file as it is.

use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::SystemTime;

use koshi_core::notification::NotificationSeverity;

use super::Incoming;
use crate::Client;

/// The most saves the worker queues.
const REMOTE_SERVER_LIST_SAVE_QUEUE_LIMIT: usize = 16;

/// One list of a `remote-server` block that an `Always` answer adds to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RemoteServerListKey {
    /// `share-sockets`: an environment variable name.
    ShareSockets,
    /// `allow-forward-targets`: a `<host>:<port>` text.
    AllowForwardTargets,
}

impl RemoteServerListKey {
    /// The key as `koshi.kdl` writes it.
    fn get_key_text(self) -> &'static str {
        match self {
            RemoteServerListKey::ShareSockets => "share-sockets",
            RemoteServerListKey::AllowForwardTargets => "allow-forward-targets",
        }
    }
}

/// One value to add to a list of a server's block.
struct RemoteServerListSaveJob {
    /// The server whose block receives the value.
    server_reference: String,
    /// The list that receives the value.
    list_key: RemoteServerListKey,
    /// The added value.
    added_value: String,
}

/// Queues the saves of one attachment onto its save worker.
pub(super) struct RemoteServerListSaver {
    /// The viewer's config folder, or `None` when this machine has none.
    config_directory: Option<PathBuf>,
    /// The attach loop's incoming channel, for the result of each save.
    incoming_sender: mpsc::SyncSender<Incoming>,
    /// The worker's queue, or `None` before the first save.
    save_sender: Option<mpsc::SyncSender<RemoteServerListSaveJob>>,
}

impl RemoteServerListSaver {
    /// A saver that writes into `config_directory` and has no worker yet.
    pub(super) fn new(
        config_directory: Option<PathBuf>,
        incoming_sender: mpsc::SyncSender<Incoming>,
    ) -> Self {
        RemoteServerListSaver {
            config_directory,
            incoming_sender,
            save_sender: None,
        }
    }

    /// Queue the save of `added_value` into `list_key` of the block for
    /// `server_reference`. The result arrives as
    /// [`Incoming::RemoteServerListSaveFinished`]. A full queue, and a worker
    /// that did not start, post the failure on `client`.
    pub(super) fn queue_save(
        &mut self,
        client: &mut Client,
        server_reference: &str,
        list_key: RemoteServerListKey,
        added_value: &str,
    ) {
        let save_sender = self.save_sender.get_or_insert_with(|| {
            start_save_worker(self.config_directory.clone(), self.incoming_sender.clone())
        });
        let save_job = RemoteServerListSaveJob {
            server_reference: server_reference.to_string(),
            list_key,
            added_value: added_value.to_string(),
        };
        if save_sender.try_send(save_job).is_err() {
            tracing::warn!(
                server = %server_reference,
                list_key = list_key.get_key_text(),
                "the save worker queue refused a save"
            );
            post_remote_server_list_save_failure(
                client,
                list_key,
                Some("the save queue refused the request"),
            );
        }
    }
}

/// Start the worker that writes each queued value into the `koshi.kdl` of
/// `config_directory`, and return its queue. The worker ends when the queue's
/// sender is dropped.
fn start_save_worker(
    config_directory: Option<PathBuf>,
    incoming_sender: mpsc::SyncSender<Incoming>,
) -> mpsc::SyncSender<RemoteServerListSaveJob> {
    let (save_sender, save_receiver) =
        mpsc::sync_channel::<RemoteServerListSaveJob>(REMOTE_SERVER_LIST_SAVE_QUEUE_LIMIT);
    let spawn_result = thread::Builder::new()
        .name("koshi-remote-server-list-save".to_string())
        .spawn(move || {
            while let Ok(save_job) = save_receiver.recv() {
                let save_failure_detail = save_list_value(config_directory.as_deref(), &save_job);
                let _ = incoming_sender.send(Incoming::RemoteServerListSaveFinished {
                    list_key: save_job.list_key,
                    save_failure_detail,
                });
            }
        });
    if let Err(spawn_error) = spawn_result {
        tracing::warn!(%spawn_error, "could not start the save worker");
    }
    save_sender
}

/// Write the value of `save_job` into the `koshi.kdl` of `config_directory`,
/// and return the failure text, or `None` once the list holds it.
fn save_list_value(
    config_directory: Option<&Path>,
    save_job: &RemoteServerListSaveJob,
) -> Option<String> {
    let Some(config_directory) = config_directory else {
        return Some("this machine has no config folder".to_string());
    };
    let save_result = match save_job.list_key {
        RemoteServerListKey::ShareSockets => koshi_link::config::add_share_socket_to_config(
            config_directory,
            &save_job.server_reference,
            &save_job.added_value,
        ),
        RemoteServerListKey::AllowForwardTargets => {
            koshi_link::config::add_allowed_forward_target_to_config(
                config_directory,
                &save_job.server_reference,
                &save_job.added_value,
            )
        }
    };
    save_result
        .err()
        .map(|config_error| config_error.to_string())
}

/// Post `save_failure_detail` on `client` as a `Warning` `<key> was not saved:
/// <detail>`. Posts nothing for `None`.
pub(super) fn post_remote_server_list_save_failure(
    client: &mut Client,
    list_key: RemoteServerListKey,
    save_failure_detail: Option<&str>,
) {
    if let Some(save_failure_detail) = save_failure_detail {
        client.post_core_notification(
            NotificationSeverity::Warning,
            &format!(
                "{} was not saved: {save_failure_detail}.",
                list_key.get_key_text()
            ),
            NonZeroU32::MIN,
            SystemTime::now(),
        );
    }
}
