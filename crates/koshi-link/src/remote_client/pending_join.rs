//! Finishing a join: a server that `koshi join --invite` saved gets the invite code's
//! one-time secret and the hash of the lasting secret this machine made, and
//! the saved-server store gets the answer.
//!
//! A code stays pending in the store until its answer arrives. Every code and
//! every send of one join names the same lasting secret. A link that drops at
//! any point leaves a join that the next connection to that server finishes. A
//! refusal drops the one code it answers, and the other codes stay pending.

use std::time::{Duration, Instant, SystemTime};

use koshi_core::text::sanitize_reported_text;
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_invites::InviteRefusal;
use koshi_ipc::remote_servers::{InviteAnswer, JoinSettlement, PendingJoin, SavedServer};
use koshi_ipc::remote_tokens::hash_connection_token;
use koshi_ipc::remote_wire::{
    self, RemoteClientFrame, RemoteServerFrame, MIN_REMOTE_PROTOCOL_VERSION,
    REMOTE_PROTOCOL_VERSION,
};
use koshi_pty::working_directory::get_local_hostname;

use super::{
    build_missing_fingerprint_error, classify_dial_failure, format_saved_server_label,
    format_unexpected_remote_answer, resolve_private_data_directory,
    update_saved_server_store_in_directory, validate_remote_server_answer, DialError,
    DIAL_TIMEOUT_DURATION, STORE_LOCK_TIMEOUT_DURATION,
};
use crate::error::CliError;

/// Why a pending join did not give this machine a new secret.
#[derive(Debug)]
pub enum PendingJoinError {
    /// No answer to the join arrived, and the join is still pending.
    Unanswered(DialError),
    /// The server answered, and this machine got no new secret.
    Refused {
        /// What happened and what to do next.
        refusal: CliError,
        /// The saved server, when it still holds the secret of an earlier
        /// grant. `None` for a server that holds no other secret.
        earlier_server: Option<Box<SavedServer>>,
    },
}

/// [`PendingJoinError::Unanswered`] is its [`DialError`], and
/// [`PendingJoinError::Refused`] is [`DialError::Refused`] with the refusal.
impl From<PendingJoinError> for DialError {
    fn from(pending_join_error: PendingJoinError) -> Self {
        match pending_join_error {
            PendingJoinError::Unanswered(dial_error) => dial_error,
            PendingJoinError::Refused { refusal, .. } => DialError::Refused(refusal),
        }
    }
}

/// Why the codes of a join gave this machine no secret.
#[derive(Debug)]
pub(super) enum JoinRequestError {
    /// A code got no answer.
    Unanswered(DialError),
    /// The server refused every code, or could not save the grant.
    Refused(CliError),
}

/// What sending the codes of a pending join gave.
#[derive(Debug)]
pub(super) struct JoinRequestOutcome {
    /// The answer to each code the server answered, in the order they were sent.
    pub(super) invite_answers: Vec<InviteAnswer>,
    /// `None` when the server admits this machine.
    pub(super) join_error: Option<JoinRequestError>,
}

/// Finish the join that is pending in `saved_server`, and give the saved server
/// as the store holds it then. A server with no pending join comes back as it
/// is, with nothing dialled.
///
/// The codes are sent one after another, the newest one first, until the server
/// gives a grant. Their answers go to the store in one write
/// ([`settle_pending_join`](koshi_ipc::remote_servers::ServerStore::settle_pending_join)).
/// A join whose last code is refused removes the server it saved.
///
/// All the codes are answered within [`DIAL_TIMEOUT_DURATION`], and the store's
/// lock is waited for within [`STORE_LOCK_TIMEOUT_DURATION`]. With a `deadline`,
/// neither wait goes past it. An answer that does not reach the store leaves its
/// code pending.
///
/// # Errors
/// [`PendingJoinError::Unanswered`] when a dial gave no answer, or an answer
/// that is none to a join, and when the store could not be updated.
/// [`PendingJoinError::Refused`] for a refusal of every code, and when the
/// server could not save the grant.
pub fn complete_pending_join(
    saved_server: &SavedServer,
    deadline: Option<Instant>,
) -> Result<SavedServer, PendingJoinError> {
    let Some(pending_join) = &saved_server.pending_join else {
        return Ok(saved_server.clone());
    };
    let JoinRequestOutcome {
        invite_answers,
        join_error,
    } = request_join(
        saved_server,
        pending_join,
        compute_wait_until(deadline, DIAL_TIMEOUT_DURATION),
    );
    let settled_server = if invite_answers.is_empty() {
        Some(saved_server.clone())
    } else {
        save_invite_answers(&pending_join.granted_token, invite_answers, deadline)
            .map_err(|store_error| PendingJoinError::Unanswered(DialError::Refused(store_error)))?
    };
    match join_error {
        None => settled_server.ok_or_else(|| {
            PendingJoinError::Unanswered(DialError::Refused(CliError::Runtime {
                detail: format!(
                    "{} was forgotten or changed while it let this machine in; run `koshi invite` \
                     there again, then `koshi join --invite` here",
                    format_saved_server_label(saved_server)
                ),
            }))
        }),
        Some(JoinRequestError::Unanswered(dial_error)) => {
            Err(PendingJoinError::Unanswered(dial_error))
        }
        Some(JoinRequestError::Refused(refusal)) => Err(PendingJoinError::Refused {
            refusal,
            earlier_server: settled_server
                .filter(|settled_server| !settled_server.is_saved_by_pending_join())
                .map(Box::new),
        }),
    }
}

/// Put `invite_answers`, the answers to the join that asks for `granted_token`,
/// in the saved-server store in one write, and give the record as it is after
/// the last one. The wait for the store's lock ends at `deadline`.
///
/// # Errors
/// What [`update_saved_server_store_in_directory`] gives.
fn save_invite_answers(
    granted_token: &ConnectionToken,
    invite_answers: Vec<InviteAnswer>,
    deadline: Option<Instant>,
) -> Result<Option<SavedServer>, CliError> {
    update_saved_server_store_in_directory(
        &resolve_private_data_directory()?,
        compute_wait_until(deadline, STORE_LOCK_TIMEOUT_DURATION),
        |saved_server_store| {
            let mut settled_server = None;
            for invite_answer in invite_answers {
                settled_server =
                    saved_server_store.settle_pending_join(granted_token, invite_answer);
            }
            Ok(settled_server)
        },
    )
}

/// How long a wait of at most `longest_wait_duration` can take from this moment
/// without going past `deadline`: [`Duration::ZERO`] once `deadline` passed, and
/// `longest_wait_duration` with no `deadline`.
fn compute_wait_until(deadline: Option<Instant>, longest_wait_duration: Duration) -> Duration {
    match deadline {
        Some(deadline) => deadline
            .saturating_duration_since(Instant::now())
            .min(longest_wait_duration),
        None => longest_wait_duration,
    }
}

/// The server to dial for `saved_server`: the one [`complete_pending_join`]
/// gives within `deadline`, or, after a refused join, the server with the secret
/// of its earlier grant.
///
/// # Errors
/// [`DialError`] of [`complete_pending_join`] when no answer arrived, and when
/// the join was refused and the server holds no other secret.
pub fn prepare_saved_server(
    saved_server: &SavedServer,
    deadline: Option<Instant>,
) -> Result<SavedServer, DialError> {
    match complete_pending_join(saved_server, deadline) {
        Ok(joined_server) => Ok(joined_server),
        Err(PendingJoinError::Refused {
            refusal,
            earlier_server: Some(earlier_server),
        }) => {
            tracing::warn!(%refusal, "a pending join was refused; the earlier secret is used");
            Ok(*earlier_server)
        }
        Err(pending_join_error) => Err(pending_join_error.into()),
    }
}

/// Send the codes of `pending_join` to `saved_server`, the newest one first, each
/// on a connection of its own, until the server gives a grant. Reads and writes
/// no file.
///
/// After a refused code, and after one whose earlier secret stands, the next code
/// is sent. A code with no answer, and a grant the server could not save, end the
/// sends.
///
/// `dial_timeout` bounds all the connections together.
///
/// The error for refused codes is the refusal of the newest one. There is no
/// error when a code gave a grant, and when every code was answered and the
/// earlier secret stands for one of them.
pub(super) fn request_join(
    saved_server: &SavedServer,
    pending_join: &PendingJoin,
    dial_timeout: Duration,
) -> JoinRequestOutcome {
    let dial_deadline = Instant::now() + dial_timeout;
    let mut invite_answers = Vec::new();
    let mut newest_refusal = None;
    let mut has_standing_secret = false;
    for invite_secret in pending_join.list_invite_secrets() {
        let invite_answer = match send_invite_secret(
            saved_server,
            pending_join,
            invite_secret,
            dial_deadline.saturating_duration_since(Instant::now()),
        ) {
            Ok(invite_answer) => invite_answer,
            Err(InviteRequestError::CodeRefused {
                reached_address,
                refusal,
            }) => {
                newest_refusal.get_or_insert(refusal);
                InviteAnswer {
                    invite_secret: invite_secret.clone(),
                    reached_address,
                    join_settlement: JoinSettlement::Refused,
                }
            }
            Err(InviteRequestError::JoinFailed(join_error)) => {
                return JoinRequestOutcome {
                    invite_answers,
                    join_error: Some(join_error),
                }
            }
        };
        let is_granted = matches!(
            invite_answer.join_settlement,
            JoinSettlement::Granted { .. }
        );
        has_standing_secret |= invite_answer.join_settlement == JoinSettlement::EarlierSecretStands;
        invite_answers.push(invite_answer);
        if is_granted {
            return JoinRequestOutcome {
                invite_answers,
                join_error: None,
            };
        }
    }
    JoinRequestOutcome {
        invite_answers,
        join_error: newest_refusal
            .filter(|_| !has_standing_secret)
            .map(JoinRequestError::Refused),
    }
}

/// Why one send of one code gave this machine nothing.
enum InviteRequestError {
    /// The code lets this machine in no more.
    CodeRefused {
        /// The address the refusal came from.
        reached_address: String,
        /// What a person reads for it.
        refusal: CliError,
    },
    /// The code can still work, and no other code is sent.
    JoinFailed(JoinRequestError),
}

/// Send the code with `invite_secret` to `saved_server` once and read the answer.
/// `dial_timeout` bounds the connection.
///
/// # Errors
/// [`InviteRequestError`] as its variants state.
fn send_invite_secret(
    saved_server: &SavedServer,
    pending_join: &PendingJoin,
    invite_secret: &ConnectionToken,
    dial_timeout: Duration,
) -> Result<InviteAnswer, InviteRequestError> {
    let build_unanswered_error = |dial_error: DialError| {
        InviteRequestError::JoinFailed(JoinRequestError::Unanswered(dial_error))
    };
    let server_label = format_saved_server_label(saved_server);
    let Some(certificate_fingerprint) = saved_server.certificate_fingerprint.as_deref() else {
        return Err(build_unanswered_error(DialError::Refused(
            build_missing_fingerprint_error(&server_label),
        )));
    };
    let dial_addresses = saved_server.list_addresses_in_dial_order();
    let opened_connection = remote_wire::open_remote_connection(
        &dial_addresses,
        certificate_fingerprint,
        &RemoteClientFrame::RedeemInvite {
            minimum_remote_version: MIN_REMOTE_PROTOCOL_VERSION,
            maximum_remote_version: REMOTE_PROTOCOL_VERSION,
            invite_secret: invite_secret.clone(),
            device_name: get_local_hostname().unwrap_or_default(),
            granted_token_hash: hash_connection_token(&pending_join.granted_token),
            previous_token_hash: (!saved_server.is_saved_by_pending_join())
                .then(|| hash_connection_token(&saved_server.connection_token)),
        },
        dial_timeout,
        None,
        None,
        || {},
    )
    .map_err(|ipc_error| build_unanswered_error(classify_dial_failure(ipc_error, &server_label)))?;
    let reached_address = opened_connection.reached_address;
    let join_settlement = match opened_connection.opening_answer {
        RemoteServerFrame::InviteRedeemed { .. } => JoinSettlement::Granted {
            granted_at: SystemTime::now(),
        },
        RemoteServerFrame::InviteRefused {
            invite_refusal: InviteRefusal::EarlierGrantStands,
        } => JoinSettlement::EarlierSecretStands,
        RemoteServerFrame::InviteRefused {
            invite_refusal: InviteRefusal::JoinNotSaved,
        } => {
            return Err(InviteRequestError::JoinFailed(JoinRequestError::Refused(
                build_join_refusal(&InviteRefusal::JoinNotSaved, &server_label),
            )))
        }
        RemoteServerFrame::InviteRefused { invite_refusal } => {
            return Err(InviteRequestError::CodeRefused {
                reached_address,
                refusal: build_join_refusal(&invite_refusal, &server_label),
            })
        }
        unexpected_answer => {
            let dial_error =
                match validate_remote_server_answer(&reached_address, &unexpected_answer) {
                    Err(dial_error) => dial_error,
                    Ok(()) => DialError::Refused(CliError::Runtime {
                        detail: format_unexpected_remote_answer(&reached_address, "Welcome"),
                    }),
                };
            return Err(build_unanswered_error(dial_error));
        }
    };
    Ok(InviteAnswer {
        invite_secret: invite_secret.clone(),
        reached_address,
        join_settlement,
    })
}

/// What a person reads for `invite_refusal` from the server `server_label`.
///
/// Example — `UsedByOtherDevice` with `phone` from `desk` reads `phone used this
/// code; run \`koshi invite\` on desk again`.
fn build_join_refusal(invite_refusal: &InviteRefusal, server_label: &str) -> CliError {
    let refusal_cause = match invite_refusal {
        InviteRefusal::UnknownCode => format!("{server_label} does not know this code"),
        InviteRefusal::CodeEnded => "this code ended".to_string(),
        InviteRefusal::UsedByOtherDevice { device_name } => {
            format!("{} used this code", sanitize_reported_text(device_name))
        }
        InviteRefusal::GrantEnded | InviteRefusal::EarlierGrantStands => {
            "the access that this code gave has ended".to_string()
        }
        InviteRefusal::JoinNotSaved => {
            return CliError::Runtime {
                detail: format!(
                    "{server_label} could not save the access of this machine. The code still \
                     works for 10 minutes after it was made: run `koshi join --invite` with it again"
                ),
            }
        }
    };
    CliError::AccessRefused {
        detail: format!("{refusal_cause}; run `koshi invite` on {server_label} again"),
    }
}

#[cfg(test)]
mod tests;
