//! The forwards that a pane asks this terminal to carry
//! (`SessionEvent::ForwardStartRequested`): the rule for each forward, and the
//! question the person answers.
//!
//! | Forward | Rule |
//! | --- | --- |
//! | `-L` on a loopback address | starts |
//! | `-L` on another address | asks, with `Allow once` and `Deny` |
//! | `-L` on a Unix socket or a named pipe | asks, with `Allow once` and `Deny` |
//! | `-R` to a TCP port that `allow-forward-targets` lists | starts |
//! | `-R` to another TCP port | asks, with `Allow once`, `Always` and `Deny` |
//! | `-R` to the ssh agent of this machine | is refused |
//! | `-R` to a Unix socket in a session folder | is refused |
//! | `-R` to another Unix socket or named pipe | asks, with `Allow once` and `Deny` |
//!
//! A `-R` forward to a Unix socket connects to the path that its symbolic links
//! lead to when the request arrives. The question shows that path.
//!
//! `Always` adds the target to `allow-forward-targets` of the server. Every
//! forward is refused while `allow-remote-actions` is off for the server.
//!
//! A question with no answer after 30 seconds refuses its forward. A question
//! belongs to the connection its request arrived on, and goes with it. It goes
//! too when the `koshi forward` that asked ends.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

use koshi_config::types::format_forward_target;
use koshi_core::forward::{ForwardConnectEnd, ForwardDirection, ForwardListenEnd};
use koshi_core::ids::PaneId;
use koshi_core::text::is_refused_character;
use koshi_ipc::event::ViewerRequest;
use koshi_ipc::protocol::{ForwardStartOutcome, IpcRequestKind};

use super::remote_server_list_save::{RemoteServerListKey, RemoteServerListSaver};
use super::{find_remote_server_config, resolve_config_server_reference, Home, Incoming, Uplink};
use crate::{Client, ForwardStartAnswer};

/// The time a forward question waits for an answer.
const FORWARD_START_ANSWER_TIMEOUT: Duration = Duration::from_secs(30);

/// The refusal of a forward while `allow-remote-actions` is off.
pub(super) const REMOTE_ACTIONS_OFF_TEXT: &str = "allow-remote-actions is off for this server";

/// One forward that a pane asks this terminal to carry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RequestedForward {
    /// The number the answer carries.
    pub(super) forward_start_request_id: u64,
    /// The pane that asks.
    pub(super) pane_id: PaneId,
    /// Which machine listens.
    pub(super) direction: ForwardDirection,
    /// The listen end to start.
    pub(super) listen_end: ForwardListenEnd,
    /// The end a connection through the forward connects to.
    pub(super) connect_end: ForwardConnectEnd,
}

/// What this terminal does with one requested forward.
#[derive(Debug, PartialEq, Eq)]
enum ForwardStartRule {
    /// Start it with no question.
    Start,
    /// Ask the person.
    Ask {
        /// What the pane asks, after `<pane> on <server> `.
        request_text: String,
        /// The target that `Always` allows from then on, or `None` for a
        /// question with no `Always`.
        rememberable_target: Option<String>,
    },
    /// Refuse it with this sentence.
    Refuse {
        /// The sentence the pane's command prints.
        message: String,
    },
}

/// One forward whose question waits for the person's answer.
struct WaitingForwardStart {
    /// The forward to start.
    requested_forward: RequestedForward,
    /// The server whose `allow-forward-targets` an `Always` answer changes.
    server_reference: String,
    /// The target that `Always` allows from then on.
    rememberable_target: Option<String>,
    /// The instant the question removes itself.
    question_deadline: Instant,
}

/// The forward questions of one attachment.
pub(super) struct ForwardStartRequests {
    /// Writes the target of an `Always` answer into `allow-forward-targets`.
    remote_server_list_saver: RemoteServerListSaver,
    /// The forwards whose questions wait, by request number.
    waiting_by_request_id: BTreeMap<u64, WaitingForwardStart>,
}

impl ForwardStartRequests {
    /// No question yet. `Always` answers go into the `koshi.kdl` of
    /// `config_directory`.
    pub(super) fn new(
        config_directory: Option<PathBuf>,
        incoming_sender: mpsc::SyncSender<Incoming>,
    ) -> Self {
        ForwardStartRequests {
            remote_server_list_saver: RemoteServerListSaver::new(config_directory, incoming_sender),
            waiting_by_request_id: BTreeMap::new(),
        }
    }

    /// Start, ask about or refuse `requested_forward` of the attachment to
    /// `home`. A request number that waits already changes nothing. A server
    /// that the saved-server store does not give, and a question that finds no
    /// place, refuse the forward.
    pub(super) fn take_forward_start_request(
        &mut self,
        uplink: &mut Uplink,
        client: &mut Client,
        home: &Home,
        requested_forward: RequestedForward,
    ) {
        let forward_start_request_id = requested_forward.forward_start_request_id;
        if self
            .waiting_by_request_id
            .contains_key(&forward_start_request_id)
        {
            return;
        }
        if !uplink.sent_viewer_consent.can_server_act_on_viewer {
            refuse_forward_start(uplink, forward_start_request_id, REMOTE_ACTIONS_OFF_TEXT);
            return;
        }
        let Home::Remote {
            saved_server_handle,
        } = home
        else {
            refuse_forward_start(
                uplink,
                forward_start_request_id,
                "the terminal has no server to forward to",
            );
            return;
        };
        let saved_server = match saved_server_handle.refresh_saved_server() {
            Ok(saved_server) => saved_server,
            Err(lookup_error) => {
                refuse_forward_start(uplink, forward_start_request_id, &lookup_error.to_string());
                return;
            }
        };
        let remote_server_config =
            find_remote_server_config(&client.get_client_config().remote_servers, &saved_server);
        let allowed_forward_targets = remote_server_config
            .map(|remote_server_config| remote_server_config.allowed_forward_targets.as_slice())
            .unwrap_or_default();
        let server_reference = resolve_config_server_reference(remote_server_config, &saved_server);
        let requested_forward = match resolve_connect_socket_path(requested_forward) {
            Ok(requested_forward) => requested_forward,
            Err(message) => {
                refuse_forward_start(uplink, forward_start_request_id, &message);
                return;
            }
        };
        let (request_text, rememberable_target) = match resolve_forward_start_rule(
            &requested_forward,
            &server_reference,
            allowed_forward_targets,
        ) {
            ForwardStartRule::Start => {
                start_forward(uplink, home, requested_forward);
                return;
            }
            ForwardStartRule::Refuse { message } => {
                refuse_forward_start(uplink, forward_start_request_id, &message);
                return;
            }
            ForwardStartRule::Ask {
                request_text,
                rememberable_target,
            } => (request_text, rememberable_target),
        };
        let question_text = format!(
            "{} on {server_reference} {request_text}",
            requested_forward.pane_id.format_short_label()
        );
        if !client.post_forward_start_request_notification(
            &question_text,
            forward_start_request_id,
            rememberable_target.is_some(),
            SystemTime::now(),
        ) {
            refuse_forward_start(
                uplink,
                forward_start_request_id,
                "too many questions wait in the terminal of the person who typed here",
            );
            return;
        }
        self.waiting_by_request_id.insert(
            forward_start_request_id,
            WaitingForwardStart {
                requested_forward,
                server_reference,
                rememberable_target,
                question_deadline: Instant::now() + FORWARD_START_ANSWER_TIMEOUT,
            },
        );
    }

    /// Apply the answers `client` queued since the last call, oldest first.
    /// An allowed forward is checked against the ssh agent again before it
    /// starts.
    pub(super) fn apply_forward_start_answers(
        &mut self,
        uplink: &mut Uplink,
        client: &mut Client,
        home: &Home,
    ) {
        for (forward_start_request_id, forward_start_answer) in client.take_forward_start_answers()
        {
            let Some(waiting) = self.waiting_by_request_id.remove(&forward_start_request_id) else {
                continue;
            };
            if forward_start_answer == ForwardStartAnswer::Deny {
                refuse_forward_start(
                    uplink,
                    forward_start_request_id,
                    "the person at that terminal denied the forward",
                );
                continue;
            }
            if let Some(message) =
                find_forward_refusal(&waiting.requested_forward, &waiting.server_reference)
            {
                refuse_forward_start(uplink, forward_start_request_id, &message);
                continue;
            }
            if let (ForwardStartAnswer::AlwaysAllowTarget, Some(forward_target)) =
                (forward_start_answer, &waiting.rememberable_target)
            {
                self.remote_server_list_saver.queue_save(
                    client,
                    &waiting.server_reference,
                    RemoteServerListKey::AllowForwardTargets,
                    forward_target,
                );
                client.record_allowed_forward_target(&waiting.server_reference, forward_target);
            }
            start_forward(uplink, home, waiting.requested_forward);
        }
    }

    /// Refuse every forward whose question waits, and remove the questions,
    /// while `uplink` last said that the server may not act on this machine.
    pub(super) fn refuse_without_permission(&mut self, uplink: &mut Uplink, client: &mut Client) {
        if uplink.sent_viewer_consent.can_server_act_on_viewer {
            return;
        }
        for forward_start_request_id in std::mem::take(&mut self.waiting_by_request_id).into_keys()
        {
            client.remove_forward_start_request_notification(forward_start_request_id);
            refuse_forward_start(uplink, forward_start_request_id, REMOTE_ACTIONS_OFF_TEXT);
        }
    }

    /// Refuse every forward whose question reached its deadline at `now`, and
    /// remove the question.
    pub(super) fn expire_forward_start_questions(
        &mut self,
        uplink: &mut Uplink,
        client: &mut Client,
        now: Instant,
    ) {
        let expired_forward_starts = self
            .waiting_by_request_id
            .extract_if(.., |_, waiting| waiting.question_deadline <= now);
        for (forward_start_request_id, _) in expired_forward_starts {
            client.remove_forward_start_request_notification(forward_start_request_id);
            refuse_forward_start(
                uplink,
                forward_start_request_id,
                &format!(
                    "nobody answered the question in {} seconds",
                    FORWARD_START_ANSWER_TIMEOUT.as_secs()
                ),
            );
        }
    }

    /// Remove the question of the request `forward_start_request_id`: the pane
    /// command that made it ended. A request that asks no question changes
    /// nothing.
    pub(super) fn withdraw_forward_start(
        &mut self,
        client: &mut Client,
        forward_start_request_id: u64,
    ) {
        if self
            .waiting_by_request_id
            .remove(&forward_start_request_id)
            .is_some()
        {
            client.remove_forward_start_request_notification(forward_start_request_id);
        }
    }

    /// Withdraw every request that `waiting_viewer_requests`, the requests
    /// that wait in the session, does not name.
    pub(super) fn withdraw_unlisted_forward_starts(
        &mut self,
        client: &mut Client,
        waiting_viewer_requests: &[ViewerRequest],
    ) {
        let held_request_ids: Vec<u64> = self.waiting_by_request_id.keys().copied().collect();
        for forward_start_request_id in held_request_ids {
            let viewer_request = ViewerRequest::ForwardStart {
                forward_start_request_id,
            };
            if !waiting_viewer_requests.contains(&viewer_request) {
                self.withdraw_forward_start(client, forward_start_request_id);
            }
        }
    }

    /// How long from `now` until the next question reaches its deadline, or
    /// `None` while none waits.
    pub(super) fn compute_next_wakeup(&self, now: Instant) -> Option<Duration> {
        self.waiting_by_request_id
            .values()
            .map(|waiting| waiting.question_deadline.saturating_duration_since(now))
            .min()
    }

    /// Remove every question and every answer that no call took, and send
    /// nothing: the connection the requests arrived on ended.
    pub(super) fn drop_forward_start_questions(&mut self, client: &mut Client) {
        for forward_start_request_id in std::mem::take(&mut self.waiting_by_request_id).into_keys()
        {
            client.remove_forward_start_request_notification(forward_start_request_id);
        }
        client.take_forward_start_answers();
    }
}

/// Start `requested_forward` on the forward worker. A start that ends before
/// the worker has it answers at once.
fn start_forward(uplink: &mut Uplink, home: &Home, requested_forward: RequestedForward) {
    let forward_start_request_id = requested_forward.forward_start_request_id;
    if let Some(outcome) = uplink.take_forward_start(
        home,
        forward_start_request_id,
        requested_forward.direction,
        requested_forward.listen_end,
        requested_forward.connect_end,
    ) {
        uplink.send_request(IpcRequestKind::ForwardStartAnswer {
            forward_start_request_id,
            outcome,
        });
    }
}

/// Answer the request `forward_start_request_id` with the refusal `message`.
fn refuse_forward_start(uplink: &mut Uplink, forward_start_request_id: u64, message: &str) {
    uplink.send_request(IpcRequestKind::ForwardStartAnswer {
        forward_start_request_id,
        outcome: ForwardStartOutcome::Refused {
            message: message.to_string(),
        },
    });
}

/// `requested_forward` with each symbolic link resolved in the path of the Unix
/// socket it connects to on this machine. Every other forward comes back
/// unchanged.
///
/// Example: with `/tmp` a link to `/private/tmp`, a forward to `/tmp/app.sock`
/// gives one to `/private/tmp/app.sock`.
///
/// # Errors
/// What [`list_real_path_names`] gives for the folder of the session folders.
#[cfg(unix)]
fn resolve_connect_socket_path(
    mut requested_forward: RequestedForward,
) -> Result<RequestedForward, String> {
    let (ForwardDirection::RouterListen, ForwardConnectEnd::UnixSocket { socket_path_names }) = (
        requested_forward.direction,
        &mut requested_forward.connect_end,
    ) else {
        return Ok(requested_forward);
    };
    *socket_path_names = list_real_path_names(
        &format_socket_path(socket_path_names),
        &koshi_paths::resolve_session_folders_directory()?,
    )?;
    Ok(requested_forward)
}

/// The names from the root of the path that the symbolic links of `socket_path`
/// lead to.
///
/// # Errors
/// The refusal sentence for a path that cannot be read, a resolved path that is
/// not UTF-8, and a resolved path in `session_folders_directory`.
#[cfg(unix)]
fn list_real_path_names(
    socket_path: &str,
    session_folders_directory: &std::path::Path,
) -> Result<Vec<String>, String> {
    let real_path = std::fs::canonicalize(socket_path)
        .map_err(|read_error| format_unreadable_path_refusal(socket_path, &read_error))?;
    if real_path.starts_with(session_folders_directory) {
        return Err(format!(
            "{socket_path} is in a session folder; a forward connects only to a socket that a \
             program on the machine of that terminal made"
        ));
    }
    let Some(real_path) = real_path.to_str() else {
        return Err(UNSHOWN_NAME_TEXT.to_string());
    };
    Ok(real_path
        .split('/')
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect())
}

/// `requested_forward` unchanged: Windows connects a forward to no Unix socket.
#[cfg(windows)]
fn resolve_connect_socket_path(
    requested_forward: RequestedForward,
) -> Result<RequestedForward, String> {
    Ok(requested_forward)
}

/// The refusal of a forward for `path`, whose read failed with `read_error`.
#[cfg(unix)]
fn format_unreadable_path_refusal(path: &str, read_error: &std::io::Error) -> String {
    format!("{path} on the machine of that terminal cannot be read: {read_error}")
}

/// The rule for `requested_forward` from the server `server_reference`, whose
/// block allows `allowed_forward_targets`, as the table of this module states.
/// A forward that [`find_forward_refusal`] refuses is refused.
fn resolve_forward_start_rule(
    requested_forward: &RequestedForward,
    server_reference: &str,
    allowed_forward_targets: &[String],
) -> ForwardStartRule {
    if let Some(message) = find_forward_refusal(requested_forward, server_reference) {
        return ForwardStartRule::Refuse { message };
    }
    let ask = |request_text: String| ForwardStartRule::Ask {
        request_text,
        rememberable_target: None,
    };
    match requested_forward.direction {
        ForwardDirection::ViewerListen => match &requested_forward.listen_end {
            listen_end @ ForwardListenEnd::Tcp { bind_address, port } => {
                if !koshi_ipc::forward_listen::is_reachable_from_other_machines(listen_end) {
                    return ForwardStartRule::Start;
                }
                ask(format!(
                    "asks to open port {port} of this machine to the whole network, on address {}",
                    bind_address.as_deref().unwrap_or_default()
                ))
            }
            ForwardListenEnd::UnixSocket { socket_path_names } => ask(format!(
                "asks to make the socket {} on this machine",
                format_socket_path(socket_path_names)
            )),
            ForwardListenEnd::NamedPipe { pipe_name } => ask(format!(
                "asks to make the pipe {} on this machine",
                format_pipe_path(pipe_name)
            )),
        },
        ForwardDirection::RouterListen => match &requested_forward.connect_end {
            ForwardConnectEnd::Tcp { host, port } => {
                let Some(forward_target) = format_forward_target(host, *port) else {
                    return ForwardStartRule::Refuse {
                        message: UNSHOWN_NAME_TEXT.to_string(),
                    };
                };
                if allowed_forward_targets.contains(&forward_target) {
                    return ForwardStartRule::Start;
                }
                ForwardStartRule::Ask {
                    request_text: format!("asks to connect to {forward_target} from this machine"),
                    rememberable_target: Some(forward_target),
                }
            }
            ForwardConnectEnd::UnixSocket { socket_path_names } => ask(format!(
                "asks to connect to the socket {} on this machine",
                format_socket_path(socket_path_names)
            )),
            ForwardConnectEnd::NamedPipe { pipe_name } => ask(format!(
                "asks to connect to the pipe {} on this machine",
                format_pipe_path(pipe_name)
            )),
        },
    }
}

/// The refusal of a forward whose viewer end has a name the question cannot
/// show.
const UNSHOWN_NAME_TEXT: &str =
    "the forward names an address or a path with a character that a question cannot show";

/// Why this terminal never carries `requested_forward`, or `None` when a rule
/// or the person decides:
///
/// - it listens on an address with a character other than printable ASCII, or
///   its socket or pipe on this machine has a name with a control character or
///   a hidden direction mark;
/// - it connects to the ssh agent of this machine
///   ([`find_ssh_agent_refusal`]).
fn find_forward_refusal(
    requested_forward: &RequestedForward,
    server_reference: &str,
) -> Option<String> {
    let is_name_shown = |name: &str| !name.is_empty() && !name.contains(is_refused_character);
    let is_end_shown = match requested_forward.direction {
        ForwardDirection::ViewerListen => match &requested_forward.listen_end {
            ForwardListenEnd::Tcp { bind_address, .. } => {
                bind_address.as_ref().is_none_or(|bind_address| {
                    !bind_address.is_empty()
                        && bind_address
                            .bytes()
                            .all(|address_byte| address_byte.is_ascii_graphic())
                })
            }
            ForwardListenEnd::UnixSocket { socket_path_names } => {
                socket_path_names.iter().all(|name| is_name_shown(name))
            }
            ForwardListenEnd::NamedPipe { pipe_name } => is_name_shown(pipe_name),
        },
        ForwardDirection::RouterListen => match &requested_forward.connect_end {
            // `resolve_forward_start_rule` refuses the host it cannot show.
            ForwardConnectEnd::Tcp { .. } => true,
            ForwardConnectEnd::UnixSocket { socket_path_names } => {
                socket_path_names.iter().all(|name| is_name_shown(name))
            }
            ForwardConnectEnd::NamedPipe { pipe_name } => is_name_shown(pipe_name),
        },
    };
    if !is_end_shown {
        return Some(UNSHOWN_NAME_TEXT.to_string());
    }
    if requested_forward.direction == ForwardDirection::ViewerListen {
        return None;
    }
    find_ssh_agent_refusal(
        &requested_forward.connect_end,
        koshi_ipc::endpoint::find_local_viewer_socket_address("SSH_AUTH_SOCK").as_deref(),
        server_reference,
    )
}

/// Why a forward does not connect to `connect_end` on this machine, whose ssh
/// agent answers at `agent_address`, or `None` when `connect_end` is not the
/// agent.
///
/// A Unix socket is the agent when both paths lead to one file: a link to the
/// agent is the agent. A path that cannot be read is refused, because it can
/// be the agent.
#[cfg(unix)]
fn find_ssh_agent_refusal(
    connect_end: &ForwardConnectEnd,
    agent_address: Option<&str>,
    server_reference: &str,
) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    let socket_path_names = match connect_end {
        ForwardConnectEnd::Tcp { .. } => return None,
        ForwardConnectEnd::UnixSocket { socket_path_names } => socket_path_names,
        ForwardConnectEnd::NamedPipe { .. } => {
            return Some("the machine of that terminal has no named pipes".to_string());
        }
    };
    let socket_path = format_socket_path(socket_path_names);
    let socket_metadata = match std::fs::metadata(&socket_path) {
        Ok(socket_metadata) => socket_metadata,
        Err(read_error) => {
            return Some(format_unreadable_path_refusal(&socket_path, &read_error));
        }
    };
    let agent_address = agent_address?;
    match std::fs::metadata(agent_address) {
        Ok(agent_metadata) => ((socket_metadata.dev(), socket_metadata.ino())
            == (agent_metadata.dev(), agent_metadata.ino()))
            .then(|| format_ssh_agent_refusal(server_reference)),
        Err(read_error) if read_error.kind() == std::io::ErrorKind::NotFound => None,
        Err(read_error) => Some(format_unreadable_path_refusal(agent_address, &read_error)),
    }
}

/// Why a forward does not connect to `connect_end` on this machine, whose ssh
/// agent answers at `agent_address`, or `None` when `connect_end` is not the
/// agent.
///
/// A named pipe is the agent when its name is the one of `agent_address` or
/// `openssh-ssh-agent`, in any case.
#[cfg(windows)]
fn find_ssh_agent_refusal(
    connect_end: &ForwardConnectEnd,
    agent_address: Option<&str>,
    server_reference: &str,
) -> Option<String> {
    let pipe_name = match connect_end {
        ForwardConnectEnd::Tcp { .. } => return None,
        ForwardConnectEnd::NamedPipe { pipe_name } => pipe_name.to_lowercase(),
        ForwardConnectEnd::UnixSocket { .. } => {
            return Some("the machine of that terminal has no Unix sockets".to_string());
        }
    };
    let agent_pipe_name = agent_address.map(|agent_address| {
        let agent_path = agent_address.replace('/', "\\").to_lowercase();
        agent_path
            .strip_prefix(r"\\.\pipe\")
            .unwrap_or(&agent_path)
            .to_string()
    });
    let is_ssh_agent =
        pipe_name == "openssh-ssh-agent" || agent_pipe_name.as_deref() == Some(pipe_name.as_str());
    is_ssh_agent.then(|| format_ssh_agent_refusal(server_reference))
}

/// The refusal of a forward to the ssh agent, for a pane of
/// `server_reference`.
fn format_ssh_agent_refusal(server_reference: &str) -> String {
    format!(
        "a forward never connects to the ssh agent; run koshi forward ssh-agent --remote \
         {server_reference} on the machine of that terminal to share it"
    )
}

/// The path of the socket `socket_path_names` names from the root:
/// `["run", "app.sock"]` gives `/run/app.sock`.
fn format_socket_path(socket_path_names: &[String]) -> String {
    format!("/{}", socket_path_names.join("/"))
}

/// The path of the named pipe `pipe_name`: `app` gives `\\.\pipe\app`.
fn format_pipe_path(pipe_name: &str) -> String {
    format!(r"\\.\pipe\{pipe_name}")
}

#[cfg(test)]
mod tests;
