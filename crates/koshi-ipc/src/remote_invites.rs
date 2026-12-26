//! The invites this machine has made: what the token store keeps about each
//! one, and what happens when a device uses one.
//!
//! An invite is a one-time secret that turns into a grant. `koshi invite` puts
//! the secret in an [invite code](crate::invite_code), and the store keeps its
//! sha256. The device that uses the invite makes its own lasting secret and
//! sends the sha256 of it. The store gets the grant and the mark that the
//! invite is used in one write.
//!
//! An invite waits until a device uses it, it ends, or `koshi invite --cancel`
//! removes it. A used or ended invite stays for
//! [`INVITE_RECORD_RETENTION_DURATION`](crate::remote_invites::INVITE_RECORD_RETENTION_DURATION),
//! and a device that uses it then gets the reason. A cancel removes an ended
//! invite that no device used, and keeps a used one.
//!
//! An invite for one Tailscale device keeps the node id of that device. The
//! device collects it over the network, and each collect gives the invite a new
//! secret ([`renew_tailscale_invite`](crate::remote_tokens::TokenStore::renew_tailscale_invite)).

use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use koshi_core::client::{
    is_same_shown_label, resolve_free_client_label, sanitize_client_label,
    MAX_CLIENT_LABEL_CELL_COUNT,
};

use crate::protocol::ConnectionToken;
use crate::remote_tokens::{hash_connection_token, is_token_hash_matching, TokenScope, TokenStore};

/// How long an invite waits for a device: 10 minutes.
pub const INVITE_LIFETIME_DURATION: Duration = Duration::from_secs(10 * 60);

/// How long an invite stays in the store after its use or its end: 24 hours.
pub const INVITE_RECORD_RETENTION_DURATION: Duration = Duration::from_secs(24 * 60 * 60);

/// How many invites wait at once at most.
pub const MAX_WAITING_INVITE_COUNT: usize = 16;

/// The name of a device whose own name has no usable character.
const UNNAMED_DEVICE_NAME: &str = "device";

/// What the store keeps about one invite.
///
/// Decoding rejects any field it does not know; a misspelled field name is an
/// error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InviteRecord {
    /// The sha256 of the one-time secret, as 64 lowercase hex characters.
    pub secret_hash: String,
    /// The name of the grant the invite turns into, in the words the operator
    /// typed, or `None` to take the name of the device.
    pub invited_identity: Option<String>,
    /// How far that grant reaches.
    pub scope: TokenScope,
    /// How long that grant works, counted from the use of the invite, or
    /// `None` when it never stops working on its own.
    pub grant_lifetime_duration: Option<Duration>,
    /// The node id of the one Tailscale device that may collect the invite, or
    /// `None` for an invite that a code carries.
    pub tailscale_node_id: Option<String>,
    /// When the invite ends unless a device used it first.
    pub expires_at: SystemTime,
    /// The use of the invite, or `None` while no device has used it.
    pub redemption: Option<InviteRedemption>,
}

/// The one use of an invite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InviteRedemption {
    /// The name of the device, as [`clean_device_name`] gives it.
    pub device_name: String,
    /// The sha256 of the lasting secret the device made.
    pub token_hash: String,
    /// When the device used the invite.
    pub redeemed_at: SystemTime,
}

impl InviteRecord {
    /// Whether a device can still use the invite at `current_time`.
    #[must_use]
    pub fn is_waiting_at(&self, current_time: SystemTime) -> bool {
        self.redemption.is_none() && self.expires_at > current_time
    }
}

/// What an invite to make gives, and to whom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InviteRequest {
    /// As [`InviteRecord::invited_identity`].
    pub invited_identity: Option<String>,
    /// As [`InviteRecord::scope`].
    pub scope: TokenScope,
    /// As [`InviteRecord::grant_lifetime_duration`].
    pub grant_lifetime_duration: Option<Duration>,
    /// As [`InviteRecord::tailscale_node_id`].
    pub tailscale_node_id: Option<String>,
}

/// What a device sends to use an invite.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InviteRedeemRequest {
    /// The one-time secret of the invite code.
    pub invite_secret: ConnectionToken,
    /// The name of the device, in its own words.
    pub device_name: String,
    /// The sha256 of the lasting secret the device made, as 64 lowercase hex
    /// characters.
    pub granted_token_hash: String,
    /// The sha256 of the lasting secret the device held on this machine
    /// before, or `None` when it held none. The new grant takes the place of
    /// the grant that holds it.
    pub previous_token_hash: Option<String>,
}

/// What a use of an invite did to the store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InviteRedeemOutcome {
    /// A standing grant already holds the lasting secret of the device, and the
    /// invite gives no new one. The store is unchanged.
    AlreadyRedeemed,
    /// The store holds the new grant, and the invite is marked used.
    Granted {
        /// The hash of each standing grant the new one took the place of.
        replaced_token_hashes: Vec<String>,
    },
}

/// Why a device gets no grant for an invite. No standing grant holds the
/// lasting secret the device made, except with
/// [`JoinNotSaved`](Self::JoinNotSaved), which says nothing about it.
///
/// Decoding rejects a variant this build does not know.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum InviteRefusal {
    /// No invite holds the secret: this machine never made it, it was
    /// cancelled, or its use or end is
    /// [`INVITE_RECORD_RETENTION_DURATION`] ago or longer.
    UnknownCode,
    /// The invite ended before a device used it.
    CodeEnded,
    /// Another device used the invite.
    UsedByOtherDevice {
        /// The name of that device.
        device_name: String,
    },
    /// This device used the invite, and its grant was revoked, replaced or ran
    /// out since.
    GrantEnded,
    /// This device used the invite before, and the grant of that use stands. It
    /// holds the hash the device sent as
    /// [`previous_token_hash`](InviteRedeemRequest::previous_token_hash).
    EarlierGrantStands,
    /// The grant could not be saved. The invite still waits.
    JoinNotSaved,
}

/// Why a Tailscale device that asks for its invite gets none.
///
/// Decoding rejects a variant this build does not know.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CollectRefusal {
    /// No invite waits for the device. An invite for another device gives the
    /// same answer.
    NoInvite,
    /// The device used its invite, and the hash it sent is not the hash of that
    /// use.
    InviteUsed,
    /// This machine cannot read the status of its Tailscale, so it does not know
    /// which device asks.
    TailscaleNotReadable,
    /// The connection did not arrive at a Tailscale address of this machine from
    /// a device of its tailnet.
    NotOverTailscale,
    /// The code could not be made, the store could not be read or written, or the
    /// router restarts into a new build. An invite that waits keeps waiting.
    CodeNotMade,
}

/// An invite that got a new one-time secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenewedInvite {
    /// The new secret. The one before it admits nothing.
    pub invite_secret: ConnectionToken,
    /// The hash of the secret that the invite had before.
    pub replaced_secret_hash: String,
}

impl TokenStore {
    /// Add an invite that waits until `expires_at`, and give its one-time
    /// secret. An invite for a Tailscale device takes the place of each invite
    /// for that device that no device has used.
    ///
    /// `None`, with the store unchanged, when [`MAX_WAITING_INVITE_COUNT`] other
    /// invites wait at `current_time`. The store is not written; the caller does
    /// that.
    pub fn add_invite(
        &mut self,
        invite_request: InviteRequest,
        current_time: SystemTime,
        expires_at: SystemTime,
    ) -> Option<ConnectionToken> {
        let is_replaced = |invite_record: &InviteRecord| {
            invite_record.redemption.is_none()
                && invite_record.tailscale_node_id.is_some()
                && invite_record.tailscale_node_id == invite_request.tailscale_node_id
        };
        let waiting_invite_count = self
            .invite_records
            .iter()
            .filter(|invite_record| {
                invite_record.is_waiting_at(current_time) && !is_replaced(invite_record)
            })
            .count();
        if waiting_invite_count >= MAX_WAITING_INVITE_COUNT {
            return None;
        }
        self.invite_records
            .retain(|invite_record| !is_replaced(invite_record));
        let invite_secret = ConnectionToken::generate();
        self.invite_records.push(InviteRecord {
            secret_hash: hash_connection_token(&invite_secret),
            invited_identity: invite_request.invited_identity,
            scope: invite_request.scope,
            grant_lifetime_duration: invite_request.grant_lifetime_duration,
            tailscale_node_id: invite_request.tailscale_node_id,
            expires_at,
            redemption: None,
        });
        Some(invite_secret)
    }

    /// Whether an invite for a Tailscale device waits at `current_time`, or was
    /// used.
    #[must_use]
    pub fn has_tailscale_invite(&self, current_time: SystemTime) -> bool {
        self.invite_records.iter().any(|invite_record| {
            invite_record.tailscale_node_id.is_some()
                && (invite_record.redemption.is_some() || invite_record.is_waiting_at(current_time))
        })
    }

    /// Give the invite that waits for the Tailscale device `tailscale_node_id` at
    /// `current_time` a new one-time secret. Its end stays. The store is not
    /// written; the caller does that.
    ///
    /// `previous_token_hash` is the hash of the lasting secret that the device
    /// holds on this machine, or `None` when it holds none.
    ///
    /// # Errors
    /// With the store unchanged, [`CollectRefusal::InviteUsed`] when no invite
    /// waits for the device, it used one, and its last use has another hash than
    /// `previous_token_hash`. [`CollectRefusal::NoInvite`] for every other device
    /// for which no invite waits.
    pub fn renew_tailscale_invite(
        &mut self,
        tailscale_node_id: &str,
        previous_token_hash: Option<&str>,
        current_time: SystemTime,
    ) -> Result<RenewedInvite, CollectRefusal> {
        let is_for_device = |invite_record: &InviteRecord| {
            invite_record.tailscale_node_id.as_deref() == Some(tailscale_node_id)
        };
        if let Some(invite_record) = self.invite_records.iter_mut().find(|invite_record| {
            is_for_device(invite_record) && invite_record.is_waiting_at(current_time)
        }) {
            let invite_secret = ConnectionToken::generate();
            let replaced_secret_hash = std::mem::replace(
                &mut invite_record.secret_hash,
                hash_connection_token(&invite_secret),
            );
            return Ok(RenewedInvite {
                invite_secret,
                replaced_secret_hash,
            });
        }
        let last_redemption = self
            .invite_records
            .iter()
            .rev()
            .filter(|invite_record| is_for_device(invite_record))
            .find_map(|invite_record| invite_record.redemption.as_ref());
        let Some(last_redemption) = last_redemption else {
            return Err(CollectRefusal::NoInvite);
        };
        let is_own_use = previous_token_hash.is_some_and(|previous_token_hash| {
            is_token_hash_matching(&last_redemption.token_hash, previous_token_hash)
        });
        if is_own_use {
            Err(CollectRefusal::NoInvite)
        } else {
            Err(CollectRefusal::InviteUsed)
        }
    }

    /// Remove every invite that no device has used, those that ended included,
    /// and give how many there were. The store is not written; the caller does
    /// that.
    pub fn remove_unused_invites(&mut self) -> usize {
        let previous_invite_count = self.invite_records.len();
        self.invite_records
            .retain(|invite_record| invite_record.redemption.is_some());
        previous_invite_count - self.invite_records.len()
    }

    /// Drop every invite whose use or end is
    /// [`INVITE_RECORD_RETENTION_DURATION`] or longer before `current_time`.
    pub fn remove_ended_invite_records(&mut self, current_time: SystemTime) {
        self.invite_records.retain(|invite_record| {
            let ended_at = match &invite_record.redemption {
                Some(redemption) => redemption.redeemed_at,
                None => invite_record.expires_at,
            };
            current_time
                .duration_since(ended_at)
                .map_or(true, |ended_duration| {
                    ended_duration < INVITE_RECORD_RETENTION_DURATION
                })
        });
    }

    /// Turn the invite `redeem_request` names into a grant at `current_time`,
    /// and mark it used by that device.
    ///
    /// The grant takes the name the operator gave the invite, else the name of
    /// the device ([`clean_device_name`]). When a standing grant shows the same
    /// client label ([`sanitize_client_label`]), the new one gets the first free
    /// number from 2: `laptop-2` ([`resolve_free_client_label`]). A grant that
    /// holds `previous_token_hash` or `granted_token_hash` leaves the store
    /// first, and its name is free.
    ///
    /// An invite that is unknown, ended or used gives
    /// [`InviteRedeemOutcome::AlreadyRedeemed`] while a standing grant holds
    /// `granted_token_hash`, whichever invite made that grant. A device that
    /// asks again with a new `granted_token_hash`, and with the hash of its use
    /// of this invite as `previous_token_hash`, gets
    /// [`InviteRefusal::EarlierGrantStands`]. The store is not written; the
    /// caller does that.
    ///
    /// # Errors
    /// An [`InviteRefusal`], with the store unchanged.
    /// [`InviteRefusal::JoinNotSaved`] when the clock cannot represent the end
    /// of the grant.
    pub fn redeem_invite(
        &mut self,
        redeem_request: &InviteRedeemRequest,
        current_time: SystemTime,
    ) -> Result<InviteRedeemOutcome, InviteRefusal> {
        let invite_index = match self.find_waiting_invite_index(redeem_request, current_time) {
            Ok(invite_index) => invite_index,
            Err(_) if self.has_standing_grant(&redeem_request.granted_token_hash, current_time) => {
                return Ok(InviteRedeemOutcome::AlreadyRedeemed)
            }
            Err(invite_refusal) => return Err(invite_refusal),
        };
        let invite_record = &self.invite_records[invite_index];
        let grant_expires_at = match invite_record.grant_lifetime_duration {
            None => None,
            Some(grant_lifetime_duration) => Some(
                current_time
                    .checked_add(grant_lifetime_duration)
                    .ok_or(InviteRefusal::JoinNotSaved)?,
            ),
        };
        let device_name = clean_device_name(&redeem_request.device_name);
        let wanted_identity = invite_record
            .invited_identity
            .clone()
            .unwrap_or_else(|| device_name.clone());
        let scope = invite_record.scope.clone();

        let replaced_token_hashes = self.remove_grants_of_device(redeem_request, current_time);
        let identity = self.resolve_free_identity(wanted_identity, current_time);
        self.replace_token_record(
            identity,
            scope,
            redeem_request.granted_token_hash.clone(),
            current_time,
            grant_expires_at,
        );
        self.invite_records[invite_index].redemption = Some(InviteRedemption {
            device_name,
            token_hash: redeem_request.granted_token_hash.clone(),
            redeemed_at: current_time,
        });
        Ok(InviteRedeemOutcome::Granted {
            replaced_token_hashes,
        })
    }

    /// Where in `invite_records` the invite that `redeem_request` names sits,
    /// when a device can use it at `current_time`.
    ///
    /// # Errors
    /// Why the invite gives no grant: every [`InviteRefusal`] except
    /// [`InviteRefusal::JoinNotSaved`].
    fn find_waiting_invite_index(
        &self,
        redeem_request: &InviteRedeemRequest,
        current_time: SystemTime,
    ) -> Result<usize, InviteRefusal> {
        let presented_secret_hash = hash_connection_token(&redeem_request.invite_secret);
        let mut matching_invite_index = None;
        for (invite_index, invite_record) in self.invite_records.iter().enumerate() {
            if is_token_hash_matching(&invite_record.secret_hash, &presented_secret_hash) {
                matching_invite_index = Some(invite_index);
            }
        }
        let invite_index = matching_invite_index.ok_or(InviteRefusal::UnknownCode)?;
        let invite_record = &self.invite_records[invite_index];
        if let Some(redemption) = &invite_record.redemption {
            return Err(self.build_used_invite_refusal(redemption, redeem_request, current_time));
        }
        if !invite_record.is_waiting_at(current_time) {
            return Err(InviteRefusal::CodeEnded);
        }
        Ok(invite_index)
    }

    /// Whether a grant that stands at `current_time` holds `token_hash`.
    /// Compares the hash of every grant through its last byte.
    fn has_standing_grant(&self, token_hash: &str, current_time: SystemTime) -> bool {
        let mut has_matching_grant = false;
        for token_record in &self.token_records {
            if is_token_hash_matching(&token_record.token_hash, token_hash)
                && token_record.is_active_at(current_time)
            {
                has_matching_grant = true;
            }
        }
        has_matching_grant
    }

    /// Why an invite that `redemption` already used gives the device of
    /// `redeem_request` no grant.
    fn build_used_invite_refusal(
        &self,
        redemption: &InviteRedemption,
        redeem_request: &InviteRedeemRequest,
        current_time: SystemTime,
    ) -> InviteRefusal {
        let is_same_secret =
            is_token_hash_matching(&redemption.token_hash, &redeem_request.granted_token_hash);
        let is_earlier_secret =
            redeem_request
                .previous_token_hash
                .as_deref()
                .is_some_and(|previous_token_hash| {
                    is_token_hash_matching(&redemption.token_hash, previous_token_hash)
                });
        if !is_same_secret && !is_earlier_secret {
            return InviteRefusal::UsedByOtherDevice {
                device_name: redemption.device_name.clone(),
            };
        }
        if self.has_standing_grant(&redemption.token_hash, current_time) {
            InviteRefusal::EarlierGrantStands
        } else {
            InviteRefusal::GrantEnded
        }
    }

    /// Remove every grant that holds a hash the device of `redeem_request`
    /// sent, and give the hashes of those that stood at `current_time`.
    fn remove_grants_of_device(
        &mut self,
        redeem_request: &InviteRedeemRequest,
        current_time: SystemTime,
    ) -> Vec<String> {
        let mut replaced_token_hashes = Vec::new();
        self.token_records.retain(|token_record| {
            let is_grant_of_device = is_token_hash_matching(
                &token_record.token_hash,
                &redeem_request.granted_token_hash,
            ) || redeem_request
                .previous_token_hash
                .as_deref()
                .is_some_and(|previous_token_hash| {
                    is_token_hash_matching(&token_record.token_hash, previous_token_hash)
                });
            if is_grant_of_device && token_record.is_active_at(current_time) {
                replaced_token_hashes.push(token_record.token_hash.clone());
            }
            !is_grant_of_device
        });
        replaced_token_hashes
    }

    /// `wanted_identity` when no grant standing at `current_time`, on any
    /// scope, shows the same client label. Else that label with the first free
    /// number after it, in at most [`MAX_CLIENT_LABEL_CELL_COUNT`] cells.
    ///
    /// Example: with a standing grant named 32 `a`, another 32 `a` gives 30 `a`
    /// then `-2`.
    fn resolve_free_identity(&self, wanted_identity: String, current_time: SystemTime) -> String {
        let held_labels: Vec<String> = self
            .token_records
            .iter()
            .filter(|token_record| token_record.is_active_at(current_time))
            .map(|token_record| sanitize_client_label(&token_record.identity))
            .collect();
        let is_label_held = |candidate_label: &str| {
            held_labels
                .iter()
                .any(|held_label| is_same_shown_label(held_label, candidate_label))
        };
        let wanted_label = sanitize_client_label(&wanted_identity);
        if !is_label_held(&wanted_label) {
            return wanted_identity;
        }
        resolve_free_client_label(&wanted_label, is_label_held)
    }
}

/// `device_name` as a name a person can type after `koshi invite --revoke` with no
/// quotes: ASCII letters, digits, `.`, `-` and `_`, with a letter or digit at
/// both ends, and at most [`MAX_CLIENT_LABEL_CELL_COUNT`] characters. Each run
/// of other characters becomes one `-`. A name with no letter and no digit
/// becomes `device`.
///
/// Example: `Bob's laptop` gives `Bob-s-laptop`, `--session` gives `session`,
/// and `机` gives `device`.
#[must_use]
pub fn clean_device_name(device_name: &str) -> String {
    let mut cleaned_name = String::new();
    for character in device_name.chars() {
        if cleaned_name.len() == MAX_CLIENT_LABEL_CELL_COUNT {
            break;
        }
        if character.is_ascii_alphanumeric() {
            cleaned_name.push(character);
        } else if cleaned_name.is_empty() {
            continue;
        } else if matches!(character, '.' | '-' | '_') {
            cleaned_name.push(character);
        } else if !cleaned_name.ends_with('-') {
            cleaned_name.push('-');
        }
    }
    let cleaned_name = cleaned_name.trim_end_matches(['.', '-', '_']);
    if cleaned_name.is_empty() {
        UNNAMED_DEVICE_NAME.to_string()
    } else {
        cleaned_name.to_string()
    }
}

#[cfg(test)]
mod tests;
