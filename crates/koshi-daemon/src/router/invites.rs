//! The router's half of an invite: make one, cancel the ones that wait, and turn
//! one into a grant for the device that uses it.
//!
//! Each change holds the token store lock from the read to the write.
//!
//! The end time of an invite is in the store, and the clock of this machine
//! decides when it has passed. [`InviteRunClock`] adds a second limit that no
//! clock change moves: an invite also ends after
//! [`INVITE_LIFETIME_DURATION`] of router run time.

use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

use koshi_ipc::remote_invites::{
    InviteRedeemOutcome, InviteRedeemRequest, InviteRefusal, INVITE_LIFETIME_DURATION,
    MAX_WAITING_INVITE_COUNT,
};
use koshi_ipc::remote_tokens::{
    hash_connection_token, TokenScope, TokenStore, MAX_TOKEN_LIFETIME_DURATION,
    TOKEN_LIFETIME_TOO_LONG_MESSAGE,
};
use koshi_ipc::router::RouterResult;

use super::{
    build_refused_result, load_locked_token_store, start_remote_grant_end_notice, RemoteState,
    GRANT_END_NOT_REPRESENTABLE_MESSAGE,
};

/// How long each waiting invite has waited, in router run time.
pub(super) struct InviteRunClock {
    /// When this router started. An invite with no entry in
    /// `created_at_by_secret_hash` counts from here.
    router_started_at: Instant,
    /// When this router made each invite, by the hash of its secret.
    created_at_by_secret_hash: HashMap<String, Instant>,
}

impl InviteRunClock {
    /// A clock for a router that started at `router_started_at` and has made no
    /// invite.
    pub(super) fn from_router_start(router_started_at: Instant) -> InviteRunClock {
        InviteRunClock {
            router_started_at,
            created_at_by_secret_hash: HashMap::new(),
        }
    }

    /// End each invite of `token_store` that waits at `current_time` and has
    /// waited [`INVITE_LIFETIME_DURATION`] of run time at `now`: its end time
    /// becomes `current_time`.
    fn end_invites_past_run_time(
        &self,
        token_store: &mut TokenStore,
        now: Instant,
        current_time: SystemTime,
    ) {
        for invite_record in &mut token_store.invite_records {
            let created_at = self
                .created_at_by_secret_hash
                .get(&invite_record.secret_hash)
                .unwrap_or(&self.router_started_at);
            if invite_record.is_waiting_at(current_time)
                && now.saturating_duration_since(*created_at) >= INVITE_LIFETIME_DURATION
            {
                invite_record.expires_at = current_time;
            }
        }
    }

    /// Count the invite whose secret hashes to `secret_hash` from `now`, and
    /// forget each invite that `token_store` no longer holds.
    fn record_creation(&mut self, secret_hash: String, now: Instant, token_store: &TokenStore) {
        self.created_at_by_secret_hash.insert(secret_hash, now);
        self.created_at_by_secret_hash
            .retain(|counted_secret_hash, _| {
                token_store
                    .invite_records
                    .iter()
                    .any(|invite_record| invite_record.secret_hash == *counted_secret_hash)
            });
    }
}

/// Add an invite to the store and give its one-time secret.
///
/// `read_current_time` is called once, after the lock is taken. The router
/// passes [`SystemTime::now`], and `now` is the run time at the same moment.
///
/// Refused, with the store unchanged: a `grant_lifetime_duration` longer than
/// [`MAX_TOKEN_LIFETIME_DURATION`], an end of the invite or of its grant that
/// the clock cannot represent, a store that cannot be locked, read or written,
/// and a store in which [`MAX_WAITING_INVITE_COUNT`] invites wait.
pub(super) fn create_invite(
    token_store_path: Option<&Path>,
    invite_run_clock: &mut InviteRunClock,
    invited_identity: Option<String>,
    scope: TokenScope,
    grant_lifetime_duration: Option<Duration>,
    read_current_time: fn() -> SystemTime,
    now: Instant,
) -> RouterResult {
    if grant_lifetime_duration.is_some_and(|lifetime| lifetime > MAX_TOKEN_LIFETIME_DURATION) {
        return build_refused_result(TOKEN_LIFETIME_TOO_LONG_MESSAGE.to_string());
    }
    let (token_store_path, _store_lock_file, mut token_store) =
        match load_locked_token_store(token_store_path) {
            Ok(locked_token_store) => locked_token_store,
            Err(refusal_result) => return refusal_result,
        };
    let current_time = read_current_time();
    let Some(expires_at) =
        current_time
            .checked_add(INVITE_LIFETIME_DURATION)
            .filter(|expires_at| {
                expires_at
                    .checked_add(grant_lifetime_duration.unwrap_or_default())
                    .is_some()
            })
    else {
        return build_refused_result(GRANT_END_NOT_REPRESENTABLE_MESSAGE.to_string());
    };
    invite_run_clock.end_invites_past_run_time(&mut token_store, now, current_time);
    let Some(invite_secret) = token_store.add_invite(
        invited_identity,
        scope,
        grant_lifetime_duration,
        current_time,
        expires_at,
    ) else {
        return build_refused_result(format!(
            "{MAX_WAITING_INVITE_COUNT} invites wait for a device, and that is the most at once; \
             run `koshi invite --cancel` to end them all"
        ));
    };
    if let Err(token_store_write_error) = token_store.write_token_store_to_path(token_store_path) {
        return build_refused_result(token_store_write_error.to_string());
    }
    invite_run_clock.record_creation(hash_connection_token(&invite_secret), now, &token_store);
    RouterResult::InviteCreated { invite_secret }
}

/// Remove every invite that waits, and give how many there were. The store is
/// written only when there was one.
///
/// `read_current_time` and `now` are as in [`create_invite`].
pub(super) fn cancel_invites(
    token_store_path: Option<&Path>,
    invite_run_clock: &InviteRunClock,
    read_current_time: fn() -> SystemTime,
    now: Instant,
) -> RouterResult {
    let (token_store_path, _store_lock_file, mut token_store) =
        match load_locked_token_store(token_store_path) {
            Ok(locked_token_store) => locked_token_store,
            Err(refusal_result) => return refusal_result,
        };
    let current_time = read_current_time();
    invite_run_clock.end_invites_past_run_time(&mut token_store, now, current_time);
    let cancelled_invite_count = token_store.remove_waiting_invites(current_time);
    if cancelled_invite_count > 0 {
        if let Err(token_store_write_error) =
            token_store.write_token_store_to_path(token_store_path)
        {
            return build_refused_result(token_store_write_error.to_string());
        }
    }
    RouterResult::InvitesCancelled {
        cancelled_invite_count,
    }
}

/// Turn the invite `redeem_request` names into a grant for the device that sent
/// it ([`TokenStore::redeem_invite`]). The grant and the mark that the invite is
/// used reach the store in one write.
///
/// Every connection that a replaced grant admitted ends once the store is
/// written, and every session of this user's in `runtime_directory` is told the
/// replaced hashes ([`start_remote_grant_end_notice`]).
///
/// `read_current_time` and `now` are as in [`create_invite`].
///
/// # Errors
/// What [`TokenStore::redeem_invite`] refuses, and
/// [`InviteRefusal::JoinNotSaved`] for a store that cannot be locked, read or
/// written. The log gets the reason, and the device does not.
pub(super) fn redeem_invite(
    runtime_directory: &Path,
    token_store_path: Option<&Path>,
    remote_state: &mut RemoteState,
    redeem_request: &InviteRedeemRequest,
    read_current_time: fn() -> SystemTime,
    now: Instant,
) -> Result<(), InviteRefusal> {
    let (token_store_path, _store_lock_file, mut token_store) =
        load_locked_token_store(token_store_path).map_err(|refusal_result| {
            tracing::warn!(?refusal_result, "a device could not use an invite");
            InviteRefusal::JoinNotSaved
        })?;
    let current_time = read_current_time();
    remote_state
        .invite_run_clock
        .end_invites_past_run_time(&mut token_store, now, current_time);
    let replaced_token_hashes = match token_store.redeem_invite(redeem_request, current_time)? {
        InviteRedeemOutcome::AlreadyRedeemed => return Ok(()),
        InviteRedeemOutcome::Granted {
            replaced_token_hashes,
        } => replaced_token_hashes,
    };
    if let Err(token_store_write_error) = token_store.write_token_store_to_path(token_store_path) {
        tracing::warn!(%token_store_write_error, "a device could not use an invite");
        return Err(InviteRefusal::JoinNotSaved);
    }
    if !replaced_token_hashes.is_empty() {
        remote_state.close_connections_for_token_hashes(&replaced_token_hashes);
        start_remote_grant_end_notice(runtime_directory, replaced_token_hashes);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
