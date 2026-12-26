//! The question whether the server of a remote attachment may act on this
//! machine.
//!
//! 1. An attachment to a server with no answer in `koshi.kdl` posts one
//!    question with `Allow` and `Deny`.
//! 2. `Allow` writes `allow-remote-actions #true` and `auto-forward-ports
//!    #true` to the server's `remote-server` block. `Deny` writes
//!    `allow-remote-actions #false`. The config watch reads the file again, and
//!    the session gets the new permission then.
//! 3. A question with no answer writes nothing, and the next attachment asks
//!    again.
//! 4. An answer that `koshi.kdl` gains another way removes the question.

use std::num::NonZeroU32;
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::SystemTime;

use koshi_core::client::ClientOrigin;
use koshi_core::notification::NotificationSeverity;
use koshi_ipc::remote_servers::SavedServer;

use super::{find_remote_server_config, resolve_config_server_reference, Home, Incoming};
use crate::notification_history::format_waiting_questions_text;
use crate::Client;

#[cfg(test)]
mod tests;

/// Post the question whether `saved_server`, the server of this attachment,
/// may act on this machine. Posts it only when all of these hold:
///
/// - `saved_server` is known, which no local attachment has;
/// - `client_origin`, the session's record of this client, says the client's
///   secret opens the whole machine;
/// - `should_read_input`: this terminal reads keys;
/// - `has_config_directory`: this machine has a config folder;
/// - no `remote-server` block of the running config holds an answer for the
///   server.
///
/// A question that finds no place posts a `Warning` that koshi could not ask.
pub(super) fn ask_remote_action_question(
    client: &mut Client,
    saved_server: Option<&SavedServer>,
    client_origin: ClientOrigin,
    should_read_input: bool,
    has_config_directory: bool,
) {
    if !client_origin.has_whole_machine_grant() || !should_read_input || !has_config_directory {
        return;
    }
    let Some(saved_server) = saved_server else {
        return;
    };
    let remote_server_config = find_remote_server_config(
        &client.get_client_config().remote_servers,
        saved_server.server_name.as_deref(),
        &saved_server.server_addresses,
    );
    if remote_server_config.is_some_and(|config| config.can_server_act_on_viewer.is_some()) {
        return;
    }
    let server_reference = resolve_config_server_reference(remote_server_config, saved_server);
    let is_question_posted =
        client.post_remote_action_request_notification(&server_reference, SystemTime::now());
    if !is_question_posted {
        client.post_core_notification(
            NotificationSeverity::Warning,
            &format!(
                "could not ask whether {server_reference} may act on this machine: {}; koshi asks \
                 again at the next join",
                format_waiting_questions_text()
            ),
            NonZeroU32::MIN,
            SystemTime::now(),
        );
    }
}

/// Take the answer `client` gave since the last call, and start the thread
/// that writes it to the `koshi.kdl` of `config_directory`, in the block of
/// `home`'s server
/// ([`save_remote_action_answer_to_config`](koshi_link::config::save_remote_action_answer_to_config)).
/// Returns that thread, or `None` when no answer waits. A write that fails
/// sends [`Incoming::RemoteActionSaveFailed`] to `incoming_sender`. A server
/// that the store does not give, and a thread that does not start, post the
/// failure on `client` ([`post_remote_action_save_failure`]) and return
/// `None`.
pub(super) fn start_remote_action_save(
    client: &mut Client,
    home: &Home,
    config_directory: Option<&Path>,
    incoming_sender: &mpsc::SyncSender<Incoming>,
) -> Option<thread::JoinHandle<()>> {
    let can_server_act_on_viewer = client.take_remote_action_answer()?;
    let (
        Home::Remote {
            saved_server_handle,
        },
        Some(config_directory),
    ) = (home, config_directory)
    else {
        return None;
    };
    let saved_server = match saved_server_handle.refresh_saved_server() {
        Ok(saved_server) => saved_server,
        Err(lookup_error) => {
            post_remote_action_save_failure(client, &lookup_error.to_string());
            return None;
        }
    };
    let remote_server_config = find_remote_server_config(
        &client.get_client_config().remote_servers,
        saved_server.server_name.as_deref(),
        &saved_server.server_addresses,
    );
    let server_reference = resolve_config_server_reference(remote_server_config, &saved_server);
    let config_directory = config_directory.to_path_buf();
    let incoming_sender = incoming_sender.clone();
    let spawn_result = thread::Builder::new()
        .name("koshi-remote-action-save".to_string())
        .spawn(move || {
            if let Err(config_error) = koshi_link::config::save_remote_action_answer_to_config(
                &config_directory,
                &server_reference,
                can_server_act_on_viewer,
            ) {
                tracing::warn!(%config_error, "the answer about this server was not saved");
                let _ = incoming_sender.send(Incoming::RemoteActionSaveFailed {
                    remote_action_save_failure_detail: config_error.to_string(),
                });
            }
        });
    match spawn_result {
        Ok(save_thread) => Some(save_thread),
        Err(spawn_error) => {
            post_remote_action_save_failure(client, &spawn_error.to_string());
            None
        }
    }
}

/// Post `remote_action_save_failure_detail` on `client` as a `Warning`
/// `allow-remote-actions was not saved: <detail>; koshi asks again at the next
/// join`.
pub(super) fn post_remote_action_save_failure(
    client: &mut Client,
    remote_action_save_failure_detail: &str,
) {
    client.post_core_notification(
        NotificationSeverity::Warning,
        &format!(
            "allow-remote-actions was not saved: {remote_action_save_failure_detail}; koshi asks \
             again at the next join"
        ),
        NonZeroU32::MIN,
        SystemTime::now(),
    );
}
