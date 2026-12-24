//! Finishing a join: a server that `koshi join --invite` saved gets the invite code's
//! one-time secret and the hash of the lasting secret this machine made, and
//! the saved-server store gets the answer.
//!
//! The join stays pending in the store until an answer arrives. Every send of
//! one join names the same lasting secret, and the server gives the same answer
//! to each of them. A link that drops at any point leaves a join that the next
//! connection to that server finishes.

use std::time::{Duration, Instant, SystemTime};

use koshi_core::text::sanitize_reported_text;
use koshi_ipc::remote_invites::InviteRefusal;
use koshi_ipc::remote_servers::{JoinSettlement, PendingJoin, SavedServer};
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

/// Why one send of a join settled nothing or was refused.
#[derive(Debug)]
pub(super) enum JoinRequestError {
    /// No answer arrived.
    Unanswered(DialError),
    /// The server could not save the grant. The code still works.
    NotSaved(CliError),
    /// The code lets this machine in no more.
    Refused(CliError),
}

/// Finish the join that is pending in `saved_server`, and give the saved server
/// as the store holds it then. A server with no pending join comes back as it
/// is, with nothing dialled.
///
/// The answer goes to the store in one write
/// ([`settle_pending_join`](koshi_ipc::remote_servers::ServerStore::settle_pending_join)).
/// A refused join that saved the server removes the server.
///
/// The connection opens and answers within [`DIAL_TIMEOUT_DURATION`], and the
/// store's lock is waited for within [`STORE_LOCK_TIMEOUT_DURATION`]. With a
/// `deadline`, neither wait goes past it. An answer that does not reach the
/// store leaves the join pending.
///
/// # Errors
/// [`PendingJoinError::Unanswered`] when the dial gave no answer, or an answer
/// that is none to a join, and when the store could not be updated.
/// [`PendingJoinError::Refused`] for a refusal of the code, and when the server
/// could not save the grant.
pub fn complete_pending_join(
    saved_server: &SavedServer,
    deadline: Option<Instant>,
) -> Result<SavedServer, PendingJoinError> {
    let Some(pending_join) = &saved_server.pending_join else {
        return Ok(saved_server.clone());
    };
    let (join_settlement, join_refusal) = match request_join(
        saved_server,
        pending_join,
        compute_wait_until(deadline, DIAL_TIMEOUT_DURATION),
    ) {
        Ok(join_settlement) => (join_settlement, None),
        Err(JoinRequestError::Refused(refusal)) => (JoinSettlement::Refused, Some(refusal)),
        Err(JoinRequestError::Unanswered(dial_error)) => {
            return Err(PendingJoinError::Unanswered(dial_error))
        }
        Err(JoinRequestError::NotSaved(refusal)) => {
            return Err(PendingJoinError::Refused {
                refusal,
                earlier_server: (!saved_server.is_saved_by_pending_join())
                    .then(|| Box::new(saved_server.clone())),
            })
        }
    };
    let settled_server = resolve_private_data_directory()
        .and_then(|private_data_directory| {
            update_saved_server_store_in_directory(
                &private_data_directory,
                compute_wait_until(deadline, STORE_LOCK_TIMEOUT_DURATION),
                |saved_server_store| {
                    Ok(saved_server_store.settle_pending_join(pending_join, join_settlement))
                },
            )
        })
        .map_err(|store_error| PendingJoinError::Unanswered(DialError::Refused(store_error)))?;
    match (join_refusal, settled_server) {
        (None, Some(settled_server)) => Ok(settled_server),
        (None, None) => Err(PendingJoinError::Unanswered(DialError::Refused(
            CliError::Runtime {
                detail: format!(
                    "{} was forgotten or changed while it let this machine in; run `koshi invite` \
                     there again, then `koshi join --invite` here",
                    format_saved_server_label(saved_server)
                ),
            },
        ))),
        (Some(refusal), settled_server) => Err(PendingJoinError::Refused {
            refusal,
            earlier_server: settled_server.map(Box::new),
        }),
    }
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

/// Send `pending_join` to `saved_server` once and read the answer. Reads and
/// writes no file.
///
/// `dial_timeout` bounds the connection.
///
/// # Errors
/// [`JoinRequestError`] as its variants state.
pub(super) fn request_join(
    saved_server: &SavedServer,
    pending_join: &PendingJoin,
    dial_timeout: Duration,
) -> Result<JoinSettlement, JoinRequestError> {
    let server_label = format_saved_server_label(saved_server);
    let Some(certificate_fingerprint) = saved_server.certificate_fingerprint.as_deref() else {
        return Err(JoinRequestError::Unanswered(DialError::Refused(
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
            invite_secret: pending_join.invite_secret.clone(),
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
    .map_err(|ipc_error| {
        JoinRequestError::Unanswered(classify_dial_failure(ipc_error, &server_label))
    })?;
    match opened_connection.opening_answer {
        RemoteServerFrame::InviteRedeemed { .. } => Ok(JoinSettlement::Granted {
            reached_address: opened_connection.reached_address,
            granted_at: SystemTime::now(),
        }),
        RemoteServerFrame::InviteRefused {
            invite_refusal: InviteRefusal::EarlierGrantStands,
        } => Ok(JoinSettlement::EarlierSecretStands),
        RemoteServerFrame::InviteRefused {
            invite_refusal: InviteRefusal::JoinNotSaved,
        } => Err(JoinRequestError::NotSaved(build_join_refusal(
            &InviteRefusal::JoinNotSaved,
            &server_label,
        ))),
        RemoteServerFrame::InviteRefused { invite_refusal } => Err(JoinRequestError::Refused(
            build_join_refusal(&invite_refusal, &server_label),
        )),
        unexpected_answer => {
            let dial_error = match validate_remote_server_answer(
                &opened_connection.reached_address,
                &unexpected_answer,
            ) {
                Err(dial_error) => dial_error,
                Ok(()) => DialError::Refused(CliError::Runtime {
                    detail: format_unexpected_remote_answer(
                        &opened_connection.reached_address,
                        "Welcome",
                    ),
                }),
            };
            Err(JoinRequestError::Unanswered(dial_error))
        }
    }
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
    CliError::Runtime {
        detail: format!("{refusal_cause}; run `koshi invite` on {server_label} again"),
    }
}

#[cfg(test)]
mod tests;
