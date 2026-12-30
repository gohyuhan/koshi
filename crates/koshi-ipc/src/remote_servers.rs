//! The servers a user has saved, on the dialling user's own machine.
//!
//! One [`SavedServer`](crate::remote_servers::SavedServer) holds the addresses
//! the server listens on, the secret the operator handed out, the fingerprint
//! of the certificate that server must present — or none, and a server holding
//! none is not dialled — and an optional name the user chose. The user types
//! the name or any one of the addresses.
//!
//! The certificate fingerprint tells two servers apart. Two machines on two
//! networks can have the same address, such as `192.0.2.20:7654`, so an
//! address can stand in the records of several servers.
//!
//! `koshi join --invite` saves a server before that server lets this machine in. The
//! record holds a [`PendingJoin`](crate::remote_servers::PendingJoin) until
//! the answer of the server arrives.
//!
//! The whole set lives in one JSON file —
//! [`resolve_server_store_path`](crate::remote_servers::resolve_server_store_path)
//! — inside the private koshi data directory. The file carries the format
//! number [`SERVER_STORE_FORMAT`](crate::remote_servers::SERVER_STORE_FORMAT).
//! The normal reader refuses another number;
//! [`remote_migration`](crate::remote_migration) converts format 1 and 2 saved
//! servers before they are loaded. Writes go through
//! [`koshi_storage::atomic::write_atomic`]: a reader finds the old content or
//! the new, never a half-written middle.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

use crate::error::{IpcError, RemoteFile};
use crate::invite_code::InviteCode;
use crate::protocol::ConnectionToken;
use crate::remote_state::{
    build_unreadable_remote_file_error, find_format_mismatch, write_remote_file,
};
use crate::remote_tokens::MAX_TOKEN_LIFETIME_DURATION;
use crate::remote_wire::AccessTerm;

/// The format number this build writes into every saved-server file, and the
/// only one it reads back.
///
/// The value and the rule it follows live in
/// [`koshi_core::compat::SAVED_SERVER_FORMAT`].
pub const SERVER_STORE_FORMAT: u32 = koshi_core::compat::SAVED_SERVER_FORMAT.maximum_version;

/// How many addresses one saved server holds at most.
pub const MAX_SERVER_ADDRESS_COUNT: usize = 16;

/// How many invite codes one pending join holds at most.
pub const MAX_PENDING_INVITE_COUNT: usize = 16;

/// The addresses one server listens on, each as `host:port`, in the order the
/// user gave them: 1 to [`MAX_SERVER_ADDRESS_COUNT`] of them, each one once.
///
/// In JSON it is an array of strings, and decoding refuses an array that
/// breaks one of those rules. `Display` writes the addresses with `, ` between
/// them, such as `192.0.2.20:7654, desk.local:7654`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Vec<String>", into = "Vec<String>")]
pub struct ServerAddresses(Vec<String>);

/// Why a list of addresses is not a [`ServerAddresses`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ServerAddressesError {
    /// The list is empty.
    #[error("a server needs at least one address")]
    NoAddress,
    /// The list holds more than [`MAX_SERVER_ADDRESS_COUNT`] addresses.
    #[error(
        "a server holds at most {MAX_SERVER_ADDRESS_COUNT} addresses, and {address_count} were given"
    )]
    TooManyAddresses {
        /// How many addresses the list holds.
        address_count: usize,
    },
    /// The list names one address twice.
    #[error("the address {server_address} is given twice")]
    RepeatedAddress {
        /// The address that comes again.
        server_address: String,
    },
}

impl ServerAddresses {
    /// The list that holds `server_address` alone.
    #[must_use]
    pub fn from_single_address(server_address: String) -> ServerAddresses {
        ServerAddresses(vec![server_address])
    }

    /// The first address the user gave.
    #[must_use]
    pub fn get_first_address(&self) -> &str {
        &self.0[0]
    }

    /// Every address, in the order the user gave them.
    #[must_use]
    pub fn list_addresses(&self) -> &[String] {
        &self.0
    }

    /// Whether `server_address` is one of the addresses, byte for byte.
    #[must_use]
    pub fn has_address(&self, server_address: &str) -> bool {
        self.0
            .iter()
            .any(|listed_address| listed_address == server_address)
    }

    /// Whether one address is in this list and in `other_addresses`.
    #[must_use]
    pub fn has_address_in_common(&self, other_addresses: &ServerAddresses) -> bool {
        self.0
            .iter()
            .any(|listed_address| other_addresses.has_address(listed_address))
    }
}

impl TryFrom<Vec<String>> for ServerAddresses {
    type Error = ServerAddressesError;

    fn try_from(server_addresses: Vec<String>) -> Result<Self, Self::Error> {
        if server_addresses.is_empty() {
            return Err(ServerAddressesError::NoAddress);
        }
        if server_addresses.len() > MAX_SERVER_ADDRESS_COUNT {
            return Err(ServerAddressesError::TooManyAddresses {
                address_count: server_addresses.len(),
            });
        }
        for (address_index, server_address) in server_addresses.iter().enumerate() {
            if server_addresses[..address_index].contains(server_address) {
                return Err(ServerAddressesError::RepeatedAddress {
                    server_address: server_address.clone(),
                });
            }
        }
        Ok(ServerAddresses(server_addresses))
    }
}

impl From<ServerAddresses> for Vec<String> {
    fn from(server_addresses: ServerAddresses) -> Self {
        server_addresses.0
    }
}

impl std::fmt::Display for ServerAddresses {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0.join(", "))
    }
}

/// One server this machine has saved.
///
/// Decoding rejects any field it does not know; a misspelled field name is an
/// error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SavedServer {
    /// The name the user chose for this server, or `None` when they chose
    /// none. The user types it in place of an address.
    pub server_name: Option<String>,
    /// Where the server listens.
    pub server_addresses: ServerAddresses,
    /// The address the last connection to this server opened on, or `None`
    /// when none has opened since the server was saved. A dial starts with it
    /// while `server_addresses` holds it. `None` leaves the file without this
    /// field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reached_address: Option<String>,
    /// The secret the operator handed out with a grant. `ConnectionToken`'s
    /// `Debug` and `Display` write it redacted.
    pub connection_token: ConnectionToken,
    /// The sha256 of the certificate this server must present, as 64
    /// lowercase hex characters. A connection to a server that presents
    /// another certificate ends before the secret is sent. A record holding
    /// `None` is not dialled until `koshi join --invite` gives it the
    /// fingerprint of a code. `None` leaves the file without this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certificate_fingerprint: Option<String>,
    /// When this server was first saved.
    pub added_at: SystemTime,
    /// When a connection to this server last opened, or `None` when none has
    /// since it was saved.
    pub last_used_at: Option<SystemTime>,
    /// When `connection_token` stops working, as the server said on the last
    /// connection it admitted with it, or `None` when none has opened with it.
    /// `None` leaves the file without this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_end: Option<AccessEnd>,
    /// The join whose answer has not arrived, or `None` when there is none.
    /// `None` leaves the file without this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_join: Option<PendingJoin>,
}

/// When the access of this machine to one server ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccessEnd {
    /// The access has no end. A revoke can still end it.
    Never,
    /// The access ends at this time, on the clock of this machine.
    At(SystemTime),
}

impl AccessEnd {
    /// The end of the access that a server admitted at `admitted_at` with
    /// `access_term`, `None` for a grant with no end. A term longer than
    /// [`MAX_TOKEN_LIFETIME_DURATION`] counts as that long.
    ///
    /// Example: 3 600 000 milliseconds left at 12:00 end at 13:00.
    #[must_use]
    pub fn from_access_term(access_term: Option<AccessTerm>, admitted_at: SystemTime) -> AccessEnd {
        match access_term {
            None => AccessEnd::Never,
            Some(access_term) => {
                let time_left_duration = Duration::from_millis(access_term.time_left_ms)
                    .min(MAX_TOKEN_LIFETIME_DURATION);
                AccessEnd::At(admitted_at + time_left_duration)
            }
        }
    }
}

/// The invite codes this machine used at one server and that the server has not
/// answered yet.
///
/// Every code of one pending join asks for the same `granted_token`. The server
/// admits that secret once it takes one of the codes, whichever one it is.
///
/// Decoding rejects any field it does not know; a misspelled field name is an
/// error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingJoin {
    /// The invite code used last.
    pub newest_invite: PendingInvite,
    /// The codes used before it that have no answer, the newest one first: at
    /// most [`MAX_PENDING_INVITE_COUNT`] less one.
    pub earlier_invites: Vec<PendingInvite>,
    /// The lasting secret this machine made for the join. The server gets its
    /// hash. Every send of this join names the same one.
    pub granted_token: ConnectionToken,
}

/// One invite code of a [`PendingJoin`].
///
/// Decoding rejects any field it does not know; a misspelled field name is an
/// error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingInvite {
    /// The one-time secret of the code.
    pub invite_secret: ConnectionToken,
    /// The addresses, each as `host:port`, that this code brings to the record:
    /// at most [`MAX_SERVER_ADDRESS_COUNT`]. A dial tries them while the code is
    /// pending. The record gets them once the server lets this machine in, and a
    /// refusal of the code drops them. Empty for a code that saved a new server,
    /// whose record holds the addresses of the code.
    pub invite_addresses: Vec<String>,
}

impl PendingJoin {
    /// The one-time secret of every code with no answer, the newest one first.
    pub fn list_invite_secrets(&self) -> impl Iterator<Item = &ConnectionToken> {
        self.list_invites()
            .map(|pending_invite| &pending_invite.invite_secret)
    }

    /// Every code with no answer, the newest one first.
    fn list_invites(&self) -> impl Iterator<Item = &PendingInvite> {
        std::iter::once(&self.newest_invite).chain(&self.earlier_invites)
    }

    /// Every code with no answer, the newest one first, taken out of the join.
    fn into_invites(self) -> impl Iterator<Item = PendingInvite> {
        std::iter::once(self.newest_invite).chain(self.earlier_invites)
    }
}

/// The answer of the server to one invite code of a [`PendingJoin`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InviteAnswer {
    /// The one-time secret of the code.
    pub invite_secret: ConnectionToken,
    /// The address the answer came from, one of the addresses that were dialled.
    pub reached_address: String,
    /// What the server answered.
    pub join_settlement: JoinSettlement,
}

/// What the server answered to one invite code of a [`PendingJoin`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JoinSettlement {
    /// The server admits `granted_token`.
    Granted {
        /// When the server answered.
        granted_at: SystemTime,
    },
    /// This machine used the code before, and the server still admits the
    /// secret that came from that use.
    EarlierSecretStands,
    /// The code lets this machine in no more.
    Refused,
}

impl SavedServer {
    /// Whether the pending join is what saved this server: it held no secret
    /// before, and `connection_token` is the `granted_token` of the join.
    /// `false` when no join is pending.
    #[must_use]
    pub fn is_saved_by_pending_join(&self) -> bool {
        self.pending_join
            .as_ref()
            .is_some_and(|pending_join| pending_join.granted_token == self.connection_token)
    }

    /// The addresses in the order a dial tries them, each one once:
    /// `last_reached_address` first while `server_addresses` holds it, then the
    /// `invite_addresses` of every code of a pending join, the newest code first,
    /// then the others as the user gave them. None is left out, so a server with
    /// a pending join can give more than [`MAX_SERVER_ADDRESS_COUNT`].
    ///
    /// Example — `192.0.2.20:7654` and `100.101.102.103:7654`, last reached at
    /// the second one, gives `100.101.102.103:7654`, then `192.0.2.20:7654`.
    #[must_use]
    pub fn list_addresses_in_dial_order(&self) -> Vec<String> {
        let invite_addresses = self
            .pending_join
            .iter()
            .flat_map(PendingJoin::list_invites)
            .flat_map(|pending_invite| &pending_invite.invite_addresses);
        list_different_addresses(
            self.find_held_reached_address()
                .into_iter()
                .chain(invite_addresses)
                .chain(self.server_addresses.list_addresses()),
        )
    }

    /// `last_reached_address` while `server_addresses` holds it.
    fn find_held_reached_address(&self) -> Option<&String> {
        self.last_reached_address
            .as_ref()
            .filter(|reached_address| self.server_addresses.has_address(reached_address))
    }

    /// Take the code with `invite_secret` out of the pending join, and give the
    /// addresses it brought. No join is pending once its last code is out. A code
    /// that is not pending takes nothing out and gives no address.
    fn remove_pending_invite(&mut self, invite_secret: &ConnectionToken) -> Vec<String> {
        let Some(pending_join) = self.pending_join.take() else {
            return Vec::new();
        };
        let granted_token = pending_join.granted_token.clone();
        let (removed_invites, mut waiting_invites): (Vec<PendingInvite>, Vec<PendingInvite>) =
            pending_join
                .into_invites()
                .partition(|pending_invite| pending_invite.invite_secret == *invite_secret);
        if !waiting_invites.is_empty() {
            self.pending_join = Some(PendingJoin {
                newest_invite: waiting_invites.remove(0),
                earlier_invites: waiting_invites,
                granted_token,
            });
        }
        removed_invites
            .into_iter()
            .flat_map(|removed_invite| removed_invite.invite_addresses)
            .collect()
    }

    /// Whether this server presents `certificate_fingerprint` and holds
    /// `server_address`.
    fn is_at_address(&self, certificate_fingerprint: &str, server_address: &str) -> bool {
        self.certificate_fingerprint.as_deref() == Some(certificate_fingerprint)
            && self.server_addresses.has_address(server_address)
    }

    /// Whether this server and `other_server` hold two different certificate
    /// fingerprints. `false` when one of them holds none.
    #[must_use]
    pub fn is_other_machine(&self, other_server: &SavedServer) -> bool {
        match (
            &self.certificate_fingerprint,
            &other_server.certificate_fingerprint,
        ) {
            (Some(certificate_fingerprint), Some(other_certificate_fingerprint)) => {
                certificate_fingerprint != other_certificate_fingerprint
            }
            _ => false,
        }
    }

    /// Whether `server_reference` is this server's name or one of its
    /// addresses.
    #[must_use]
    pub fn has_name_or_address(&self, server_reference: &str) -> bool {
        self.server_name.as_deref() == Some(server_reference)
            || self.server_addresses.has_address(server_reference)
    }

    /// The one word that stands for this server in a file name or a request:
    /// its name, else its first address.
    #[must_use]
    pub fn get_server_reference(&self) -> &str {
        self.server_name
            .as_deref()
            .unwrap_or_else(|| self.server_addresses.get_first_address())
    }
}

/// Every server this machine has saved.
///
/// Decoding rejects any field it does not know; a misspelled field name is an
/// error.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerStore {
    /// The format number of the file these records came from or go to.
    pub store_format: u32,
    /// One record per server, in the order they were saved. Saving a server
    /// again moves its record to the end.
    pub saved_servers: Vec<SavedServer>,
}

impl Default for ServerStore {
    fn default() -> Self {
        ServerStore::new()
    }
}

impl ServerStore {
    /// An empty store at the format number this build writes.
    #[must_use]
    pub fn new() -> ServerStore {
        ServerStore {
            store_format: SERVER_STORE_FORMAT,
            saved_servers: Vec::new(),
        }
    }

    /// Read the server store at `server_store_path`.
    ///
    /// A path with no file is an empty store: this machine has saved no
    /// server. A store whose format number is higher than
    /// [`SERVER_STORE_FORMAT`] is [`IpcError::RemoteFileFromNewerKoshi`]. A
    /// file that cannot be read, whose bytes are not a readable store, or
    /// whose format number is lower is [`IpcError::RemoteFileUnreadable`].
    pub fn load_server_store_from_path(server_store_path: &Path) -> Result<ServerStore, IpcError> {
        let build_unreadable_server_store_error = |error_detail: String| {
            build_unreadable_remote_file_error(
                RemoteFile::SavedServers,
                server_store_path,
                error_detail,
            )
        };
        let server_store_bytes = match std::fs::read(server_store_path) {
            Ok(server_store_bytes) => server_store_bytes,
            Err(io_error) if io_error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(ServerStore::new())
            }
            Err(io_error) => return Err(build_unreadable_server_store_error(io_error.to_string())),
        };
        refuse_newer_server_store(server_store_path, &server_store_bytes)?;
        let server_store: ServerStore =
            serde_json::from_slice(&server_store_bytes).map_err(|decode_error| {
                build_unreadable_server_store_error(decode_error.to_string())
            })?;
        if let Some(format_error) =
            find_format_mismatch(server_store.store_format, SERVER_STORE_FORMAT)
        {
            return Err(build_unreadable_server_store_error(format_error));
        }
        Ok(server_store)
    }

    /// Write this server store at `server_store_path`, replacing whatever is there, and create
    /// the directory holding it when it is missing.
    ///
    /// The file is restricted to the owning user: mode `0600` on Unix, set on
    /// an existing file before the replace; the new file carries it too. On
    /// Windows the file takes the data directory's owner-scoped ACLs. The
    /// directory itself gets mode `0700` on Unix.
    ///
    /// Any failure along the way is [`IpcError::RemoteFileWrite`].
    pub fn write_server_store_to_path(&self, server_store_path: &Path) -> Result<(), IpcError> {
        write_remote_file(RemoteFile::SavedServers, server_store_path, self)
    }

    /// The server `server_reference` names.
    ///
    /// A selector matching more than one record is [`SavedServerLookup::Ambiguous`], never
    /// [`SavedServerLookup::NotSaved`].
    #[must_use]
    pub fn find_saved_server(&self, server_reference: &str) -> SavedServerLookup<'_> {
        match self.find_saved_server_match(server_reference) {
            SavedServerMatch::One { saved_server_index } => {
                SavedServerLookup::Saved(&self.saved_servers[saved_server_index])
            }
            SavedServerMatch::None => SavedServerLookup::NotSaved,
            SavedServerMatch::Many => SavedServerLookup::Ambiguous,
        }
    }

    /// Save `saved_server` at the end of `saved_servers`, dropping every record
    /// with the same certificate fingerprint whose addresses are all addresses
    /// of `saved_server`.
    ///
    /// Keeps three rules:
    ///
    /// 1. one address appears once among the records of one certificate
    ///    fingerprint,
    /// 2. one name appears once,
    /// 3. no name is another record's address.
    ///
    /// A record that is not dropped and breaks a rule refuses the save, and the
    /// store stays as it was. A record with no fingerprint shares its addresses
    /// with no other record.
    ///
    /// Example — `desk` holds `192.0.2.20:7654` and `desk.local:7654`. Saving a
    /// server with both addresses and the fingerprint of `desk` replaces
    /// `desk`. Saving one with `desk.local:7654` alone and that fingerprint is
    /// refused. Saving one with `desk.local:7654` and another fingerprint keeps
    /// both.
    ///
    /// The store is not written; the caller does that.
    ///
    /// # Errors
    /// [`ServerNameTakenError`] carrying the word and the addresses of the record
    /// that already answers to it.
    pub fn save_server(&mut self, saved_server: SavedServer) -> Result<(), ServerNameTakenError> {
        let is_replaced_server = |existing_saved_server: &SavedServer| {
            existing_saved_server.certificate_fingerprint == saved_server.certificate_fingerprint
                && existing_saved_server
                    .server_addresses
                    .list_addresses()
                    .iter()
                    .all(|server_address| saved_server.server_addresses.has_address(server_address))
        };
        let new_server_words = saved_server
            .server_name
            .iter()
            .chain(saved_server.server_addresses.list_addresses());
        for new_server_word in new_server_words {
            let is_new_server_name = saved_server.server_name.as_ref() == Some(new_server_word);
            let word_holding_server = self.saved_servers.iter().find(|existing_saved_server| {
                if is_replaced_server(existing_saved_server) {
                    return false;
                }
                let is_name_involved = is_new_server_name
                    || existing_saved_server.server_name.as_ref() == Some(new_server_word);
                existing_saved_server.has_name_or_address(new_server_word)
                    && (is_name_involved || !existing_saved_server.is_other_machine(&saved_server))
            });
            if let Some(word_holding_server) = word_holding_server {
                return Err(ServerNameTakenError {
                    server_name: new_server_word.clone(),
                    server_addresses: word_holding_server.server_addresses.clone(),
                });
            }
        }
        self.saved_servers
            .retain(|existing_saved_server| !is_replaced_server(existing_saved_server));
        self.saved_servers.push(saved_server);
        Ok(())
    }

    /// Save the server that `invite_code` names at the end of `saved_servers`,
    /// with a join of that code pending, and give its record.
    ///
    /// A record that holds no certificate fingerprint and has `typed_address` or an
    /// address of the code first gets the fingerprint of the code.
    ///
    /// The server is the record with the certificate fingerprint of the code.
    /// When there are several, it is the one with a pending join, else the last
    /// used one. That record keeps its name, its secret and its addresses, and
    /// every other record stays as it is, until the server answers
    /// ([`settle_pending_join`](Self::settle_pending_join)). `typed_address`, an
    /// address of the server as `host:port`, and the addresses of the code wait in
    /// the `invite_addresses` of the code. A join that is pending in the record
    /// already keeps its `granted_token`, and its codes come behind the new one, cut
    /// to [`MAX_PENDING_INVITE_COUNT`] codes. Each code keeps its own addresses. A
    /// code that is pending already becomes the newest one, and the addresses it had
    /// come behind the ones given now.
    ///
    /// With no such record, a new one is added at `current_time`. Its name is the
    /// host name of the code, else the host part of its first address. When
    /// another record answers to that name in any letter case, the name gets the
    /// first free number from 2.
    ///
    /// Example — with another machine saved as `desk`, the code of a second
    /// `desk` saves `desk-2`.
    ///
    /// The store is not written; the caller does that.
    pub fn save_pending_join(
        &mut self,
        invite_code: &InviteCode,
        typed_address: Option<&str>,
        current_time: SystemTime,
    ) -> SavedServer {
        let mut invite_addresses: Vec<String> =
            typed_address.map(str::to_string).into_iter().collect();
        invite_addresses.extend(invite_code.list_server_addresses());
        for saved_server in &mut self.saved_servers {
            if saved_server.certificate_fingerprint.is_none()
                && invite_addresses
                    .iter()
                    .any(|invite_address| saved_server.server_addresses.has_address(invite_address))
            {
                saved_server.certificate_fingerprint =
                    Some(invite_code.certificate_fingerprint.clone());
            }
        }
        let invited_server_index = self
            .saved_servers
            .iter()
            .enumerate()
            .filter(|(_, saved_server)| {
                saved_server.certificate_fingerprint.as_ref()
                    == Some(&invite_code.certificate_fingerprint)
            })
            .max_by_key(|(_, saved_server)| {
                (
                    saved_server.pending_join.is_some(),
                    saved_server.last_used_at,
                )
            })
            .map(|(saved_server_index, _)| saved_server_index);
        let joining_server = match invited_server_index {
            Some(saved_server_index) => {
                let mut saved_server = self.saved_servers.remove(saved_server_index);
                saved_server.pending_join = Some(build_next_pending_join(
                    saved_server.pending_join,
                    &invite_code.invite_secret,
                    &invite_addresses,
                ));
                saved_server
            }
            None => {
                let pending_join = build_next_pending_join(None, &invite_code.invite_secret, &[]);
                SavedServer {
                    server_name: Some(
                        self.resolve_free_server_name(&invite_code.get_server_name()),
                    ),
                    server_addresses: ServerAddresses(merge_addresses(invite_addresses.iter())),
                    last_reached_address: None,
                    connection_token: pending_join.granted_token.clone(),
                    certificate_fingerprint: Some(invite_code.certificate_fingerprint.clone()),
                    added_at: current_time,
                    last_used_at: None,
                    access_end: None,
                    pending_join: Some(pending_join),
                }
            }
        };
        self.saved_servers.push(joining_server.clone());
        joining_server
    }

    /// `wanted_name` when no record answers to it in any letter case, else
    /// `wanted_name` with the first free number after it, from `-2`.
    fn resolve_free_server_name(&self, wanted_name: &str) -> String {
        let is_name_held = |candidate_name: &str| {
            self.saved_servers.iter().any(|saved_server| {
                saved_server
                    .server_name
                    .iter()
                    .chain(saved_server.server_addresses.list_addresses())
                    .any(|server_word| server_word.eq_ignore_ascii_case(candidate_name))
            })
        };
        let mut candidate_name = wanted_name.to_string();
        let mut name_number: u64 = 2;
        while is_name_held(&candidate_name) {
            candidate_name = format!("{wanted_name}-{name_number}");
            name_number += 1;
        }
        candidate_name
    }

    /// Apply `invite_answer`, the answer to one code of the join that asks for
    /// `granted_token`, and give the record as it is after it.
    ///
    /// - [`JoinSettlement::Granted`]: `granted_token` becomes the secret of the
    ///   record, the address and the time of the answer are stamped, and no code
    ///   is pending any more.
    /// - [`JoinSettlement::EarlierSecretStands`]: the record keeps its secret,
    ///   and the code is dropped.
    /// - [`JoinSettlement::Refused`]: the code is dropped with its addresses. When
    ///   the answer came from one of them, that address goes to the newest code that
    ///   is still pending. A record that the join saved leaves the store with its
    ///   last code. Every other record keeps its secret and its addresses.
    ///
    /// After the first two, the record holds these addresses, cut to
    /// [`MAX_SERVER_ADDRESS_COUNT`]:
    ///
    /// 1. its last reached address,
    /// 2. the addresses of the answered code,
    /// 3. its other addresses,
    /// 4. the addresses of every other record with its certificate fingerprint,
    /// 5. after a grant, the addresses of the codes that were still pending.
    ///
    /// The address the answer came from is always one of them, in the last place
    /// when the cut leaves it out. It is not added when neither the record nor a
    /// code that is pending holds it any more. The other records with the
    /// certificate fingerprint leave the store, and the record moves to the end.
    ///
    /// A record that already holds `granted_token` with no join pending was
    /// settled by another koshi: it is given as it is. `None` when the store
    /// holds neither, and for a record that left the store.
    ///
    /// The store is not written; the caller does that.
    pub fn settle_pending_join(
        &mut self,
        granted_token: &ConnectionToken,
        invite_answer: InviteAnswer,
    ) -> Option<SavedServer> {
        let pending_server_index = self.saved_servers.iter().position(|saved_server| {
            saved_server
                .pending_join
                .as_ref()
                .is_some_and(|pending_join| pending_join.granted_token == *granted_token)
        });
        let Some(saved_server_index) = pending_server_index else {
            return self
                .saved_servers
                .iter()
                .find(|saved_server| {
                    saved_server.pending_join.is_none()
                        && saved_server.connection_token == *granted_token
                })
                .cloned();
        };
        if invite_answer.join_settlement != JoinSettlement::Refused {
            return Some(self.merge_admitted_server(
                saved_server_index,
                granted_token,
                invite_answer,
            ));
        }
        let saved_server = &mut self.saved_servers[saved_server_index];
        let is_saved_by_join = saved_server.is_saved_by_pending_join();
        let refused_addresses = saved_server.remove_pending_invite(&invite_answer.invite_secret);
        match &mut saved_server.pending_join {
            Some(pending_join) if refused_addresses.contains(&invite_answer.reached_address) => {
                let waiting_addresses = &mut pending_join.newest_invite.invite_addresses;
                *waiting_addresses = merge_addresses(
                    std::iter::once(&invite_answer.reached_address).chain(&*waiting_addresses),
                );
            }
            None if is_saved_by_join => {
                self.saved_servers.remove(saved_server_index);
                return None;
            }
            _ => {}
        }
        Some(saved_server.clone())
    }

    /// Put `invite_answer`, which says that the server admits this machine, in
    /// the record at `saved_server_index`, and merge every other record with its
    /// certificate fingerprint into it, as
    /// [`settle_pending_join`](Self::settle_pending_join) states.
    fn merge_admitted_server(
        &mut self,
        saved_server_index: usize,
        granted_token: &ConnectionToken,
        invite_answer: InviteAnswer,
    ) -> SavedServer {
        let mut admitted_server = self.saved_servers.remove(saved_server_index);
        let reached_address = invite_answer.reached_address;
        let is_reached_address_held = admitted_server
            .list_addresses_in_dial_order()
            .contains(&reached_address);
        let mut machine_addresses: Vec<String> = admitted_server
            .find_held_reached_address()
            .cloned()
            .into_iter()
            .collect();
        machine_addresses
            .extend(admitted_server.remove_pending_invite(&invite_answer.invite_secret));
        machine_addresses.extend_from_slice(admitted_server.server_addresses.list_addresses());
        self.saved_servers.retain(|other_server| {
            let is_same_machine =
                other_server.certificate_fingerprint == admitted_server.certificate_fingerprint;
            if is_same_machine {
                machine_addresses.extend_from_slice(other_server.server_addresses.list_addresses());
            }
            !is_same_machine
        });
        if let JoinSettlement::Granted { granted_at } = invite_answer.join_settlement {
            let waiting_invites = admitted_server
                .pending_join
                .take()
                .into_iter()
                .flat_map(PendingJoin::into_invites);
            machine_addresses
                .extend(waiting_invites.flat_map(|pending_invite| pending_invite.invite_addresses));
            admitted_server.connection_token = granted_token.clone();
            admitted_server.last_reached_address = Some(reached_address.clone());
            admitted_server.last_used_at = Some(granted_at);
            admitted_server.access_end = None;
        }
        let mut server_addresses = merge_addresses(machine_addresses.iter());
        if is_reached_address_held && !server_addresses.contains(&reached_address) {
            server_addresses.truncate(MAX_SERVER_ADDRESS_COUNT - 1);
            server_addresses.push(reached_address);
        }
        admitted_server.server_addresses = ServerAddresses(server_addresses);
        self.saved_servers.push(admitted_server.clone());
        admitted_server
    }

    /// Drop the addresses that `previous_server` holds and `updated_server` does not
    /// from every pending code of the server with the certificate fingerprint of
    /// `updated_server`. The codes stay pending.
    ///
    /// Example — a code with `192.0.2.20:7654` and `desk.local:7654` is pending.
    /// The user replaces `192.0.2.20:7654` with `100.101.102.103:7654`. The code
    /// then holds `desk.local:7654` alone.
    ///
    /// The store is not written; the caller does that.
    pub fn remove_replaced_invite_addresses(
        &mut self,
        previous_server: &SavedServer,
        updated_server: &SavedServer,
    ) {
        let pending_joins = self
            .saved_servers
            .iter_mut()
            .filter(|saved_server| {
                saved_server.certificate_fingerprint == updated_server.certificate_fingerprint
            })
            .filter_map(|saved_server| saved_server.pending_join.as_mut());
        for pending_join in pending_joins {
            for pending_invite in std::iter::once(&mut pending_join.newest_invite)
                .chain(&mut pending_join.earlier_invites)
            {
                pending_invite.invite_addresses.retain(|invite_address| {
                    !previous_server.server_addresses.has_address(invite_address)
                        || updated_server.server_addresses.has_address(invite_address)
                });
            }
        }
    }

    /// Drop the saved server `server_reference` names, returning its record.
    ///
    /// `None` when no record answers to `server_reference`, and `None` when more than one
    /// does; nothing is removed in either case. [`ServerStore::find_saved_server`] tells the
    /// two apart.
    ///
    /// The store is not written; the caller does that.
    pub fn forget_saved_server(&mut self, server_reference: &str) -> Option<SavedServer> {
        let SavedServerMatch::One { saved_server_index } =
            self.find_saved_server_match(server_reference)
        else {
            return None;
        };
        Some(self.saved_servers.remove(saved_server_index))
    }

    /// Stamp the server that presented `certificate_fingerprint` at
    /// `last_reached_address` with that address and `last_used_at`: where its
    /// last connection opened, and when.
    ///
    /// Nothing changes when no record holds both.
    ///
    /// The store is not written; the caller does that.
    pub fn mark_server_used(
        &mut self,
        certificate_fingerprint: &str,
        last_reached_address: &str,
        last_used_at: SystemTime,
    ) {
        let reached_server = self.saved_servers.iter_mut().find(|saved_server| {
            saved_server.is_at_address(certificate_fingerprint, last_reached_address)
        });
        if let Some(saved_server) = reached_server {
            saved_server.last_used_at = Some(last_used_at);
            saved_server.last_reached_address = Some(last_reached_address.to_string());
        }
    }

    /// Put `access_end` in every saved server that holds `connection_token`, the
    /// secret that a server just admitted. A server that got another secret since
    /// then keeps its own.
    ///
    /// The store is not written; the caller does that.
    pub fn set_access_end(&mut self, connection_token: &ConnectionToken, access_end: AccessEnd) {
        for saved_server in &mut self.saved_servers {
            if saved_server.connection_token == *connection_token {
                saved_server.access_end = Some(access_end);
            }
        }
    }

    /// Where in `saved_servers` the server `server_reference` names sits:
    /// [`SavedServerMatch::One`] with its index, [`SavedServerMatch::None`]
    /// when no saved server answers to it, and [`SavedServerMatch::Many`] when
    /// more than one does.
    ///
    /// `server_reference` is matched against every saved server's name and
    /// addresses. Two matches are [`SavedServerMatch::Many`], never a pick.
    ///
    /// Example — with a record named `work` at `desk.local:7654` and another
    /// at `laptop.local:7654`, `work` and both addresses each name one record.
    /// With `home` and `work` both at `192.0.2.20:7654`, that address names
    /// neither.
    fn find_saved_server_match(&self, server_reference: &str) -> SavedServerMatch {
        let mut matched_saved_server_indices = self
            .saved_servers
            .iter()
            .enumerate()
            .filter(|(_, saved_server)| saved_server.has_name_or_address(server_reference))
            .map(|(saved_server_index, _)| saved_server_index);
        let Some(only_saved_server_index) = matched_saved_server_indices.next() else {
            return SavedServerMatch::None;
        };
        if matched_saved_server_indices.next().is_some() {
            return SavedServerMatch::Many;
        }
        SavedServerMatch::One {
            saved_server_index: only_saved_server_index,
        }
    }
}

/// The format number of a store, read from a store of any format that holds
/// it under this name. Every other field of the store is ignored.
#[derive(Deserialize)]
struct ServerStoreFormat {
    store_format: u32,
}

/// Refuse the store `server_store_bytes`, read from `server_store_path`, when
/// its format number is higher than [`SERVER_STORE_FORMAT`]. Bytes that hold no
/// readable format number pass.
///
/// # Errors
/// [`IpcError::RemoteFileFromNewerKoshi`] carrying both format numbers.
pub(crate) fn refuse_newer_server_store(
    server_store_path: &Path,
    server_store_bytes: &[u8],
) -> Result<(), IpcError> {
    match serde_json::from_slice::<ServerStoreFormat>(server_store_bytes) {
        Ok(ServerStoreFormat { store_format }) if store_format > SERVER_STORE_FORMAT => {
            Err(IpcError::RemoteFileFromNewerKoshi {
                remote_file: RemoteFile::SavedServers,
                remote_file_path: server_store_path.display().to_string(),
                found_format: store_format,
                readable_format: SERVER_STORE_FORMAT,
            })
        }
        _ => Ok(()),
    }
}

/// What a selector found in the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SavedServerLookup<'a> {
    /// One record answers to it.
    Saved(&'a SavedServer),
    /// No record answers to it.
    NotSaved,
    /// More than one record answers to it.
    Ambiguous,
}

/// How many records a selector matched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SavedServerMatch {
    /// Exactly one, at this index.
    One { saved_server_index: usize },
    /// None.
    None,
    /// More than one.
    Many,
}

/// A word, the name or an address of a server to save, that another saved
/// server already answers to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerNameTakenError {
    /// The word that is already in use.
    pub server_name: String,
    /// The addresses of the record already holding it.
    pub server_addresses: ServerAddresses,
}

impl std::fmt::Display for ServerNameTakenError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "the name {} already belongs to {}; run `koshi remote forget {}` first, \
             or pick another name",
            self.server_name, self.server_addresses, self.server_name
        )
    }
}

/// The first [`MAX_SERVER_ADDRESS_COUNT`] different addresses of
/// `server_addresses`.
fn merge_addresses<'a>(server_addresses: impl Iterator<Item = &'a String>) -> Vec<String> {
    let mut merged_addresses = list_different_addresses(server_addresses);
    merged_addresses.truncate(MAX_SERVER_ADDRESS_COUNT);
    merged_addresses
}

/// The addresses of `server_addresses` in their order, each one once.
fn list_different_addresses<'a>(server_addresses: impl Iterator<Item = &'a String>) -> Vec<String> {
    let mut different_addresses: Vec<String> = Vec::new();
    for server_address in server_addresses {
        if !different_addresses.contains(server_address) {
            different_addresses.push(server_address.clone());
        }
    }
    different_addresses
}

/// The join of a saved server after one more code, with `invite_secret` and
/// `invite_addresses`, is used there. The other codes of `previous_join`, the join
/// that is pending in the record, come behind the new one with their addresses, and
/// its `granted_token` stays. When the code is in `previous_join` too, the addresses
/// it had there come behind `invite_addresses`. With no `previous_join`,
/// `granted_token` is new.
fn build_next_pending_join(
    previous_join: Option<PendingJoin>,
    invite_secret: &ConnectionToken,
    invite_addresses: &[String],
) -> PendingJoin {
    let granted_token = match &previous_join {
        Some(previous_join) => previous_join.granted_token.clone(),
        None => ConnectionToken::generate(),
    };
    let (same_invites, mut earlier_invites): (Vec<PendingInvite>, Vec<PendingInvite>) =
        previous_join
            .into_iter()
            .flat_map(PendingJoin::into_invites)
            .partition(|pending_invite| pending_invite.invite_secret == *invite_secret);
    earlier_invites.truncate(MAX_PENDING_INVITE_COUNT - 1);
    let same_invite_addresses = same_invites
        .iter()
        .flat_map(|same_invite| &same_invite.invite_addresses);
    PendingJoin {
        newest_invite: PendingInvite {
            invite_secret: invite_secret.clone(),
            invite_addresses: merge_addresses(invite_addresses.iter().chain(same_invite_addresses)),
        },
        earlier_invites,
        granted_token,
    }
}

/// Where the saved-server store lives: `remote/servers` under `data_directory`.
///
/// Callers resolve `data_directory` through `koshi_paths::resolve_data_directory()`.
#[must_use]
pub fn resolve_server_store_path(data_directory: &Path) -> PathBuf {
    data_directory.join("remote").join("servers")
}

/// Where the lock that guards a change to the saved-server store lives:
/// `remote/servers.lock` under `data_directory`.
///
/// A writer holds this file's advisory lock from the read that starts its
/// change to the write that ends it. [`ServerStore::write_server_store_to_path`] renames a new file
/// over [`resolve_server_store_path`]'s result, and leaves this path alone.
///
/// The file stays empty. It carries the lock and no content.
#[must_use]
pub fn resolve_server_store_lock_path(data_directory: &Path) -> PathBuf {
    data_directory.join("remote").join("servers.lock")
}

#[cfg(test)]
mod tests;
