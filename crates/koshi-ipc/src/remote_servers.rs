//! The servers a user has saved, on the dialling user's own machine.
//!
//! One [`SavedServer`](crate::remote_servers::SavedServer) holds the addresses
//! the server listens on, the secret the operator handed out, the fingerprint
//! of the certificate that server must present — or none, and a server holding
//! none is not dialled — and an optional name the user chose. The user types
//! the name or any one of the addresses.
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
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::error::{IpcError, RemoteFile};
use crate::protocol::ConnectionToken;
use crate::remote_state::{
    build_unreadable_remote_file_error, find_format_mismatch, write_remote_file,
};

/// The format number this build writes into every saved-server file, and the
/// only one it reads back.
///
/// The value and the rule it follows live in
/// [`koshi_core::compat::SAVED_SERVER_FORMAT`].
pub const SERVER_STORE_FORMAT: u32 = koshi_core::compat::SAVED_SERVER_FORMAT.maximum_version;

/// How many addresses one saved server holds at most.
pub const MAX_SERVER_ADDRESS_COUNT: usize = 16;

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
    /// `None` is not dialled until `koshi remote edit` gives it a
    /// fingerprint. `None` leaves the file without this field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub certificate_fingerprint: Option<String>,
    /// When this server was first saved.
    pub added_at: SystemTime,
    /// When a connection to this server last opened, or `None` when none has
    /// since it was saved.
    pub last_used_at: Option<SystemTime>,
}

impl SavedServer {
    /// The addresses in the order a dial tries them: `last_reached_address`
    /// first while `server_addresses` holds it, then the others as the user
    /// gave them.
    ///
    /// Example — `192.0.2.20:7654` and `100.101.102.103:7654`, last reached at
    /// the second one, gives `100.101.102.103:7654`, then `192.0.2.20:7654`.
    #[must_use]
    pub fn list_addresses_in_dial_order(&self) -> Vec<String> {
        let mut dial_addresses = self.server_addresses.list_addresses().to_vec();
        // A stable sort: `false` comes before `true`.
        dial_addresses.sort_by_key(|server_address| {
            self.last_reached_address.as_ref() != Some(server_address)
        });
        dial_addresses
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
    /// whose addresses are all addresses of `saved_server`.
    ///
    /// Such a record is replaced: the secret and the certificate fingerprint
    /// are the new ones.
    ///
    /// Keeps three rules:
    ///
    /// 1. one address appears in one record,
    /// 2. one name appears once,
    /// 3. no name is another record's address.
    ///
    /// A record that is not replaced and answers to the name or to an address of
    /// `saved_server` refuses the save, and the store stays as it was.
    ///
    /// Example — `desk` holds `192.0.2.20:7654` and `desk.local:7654`. Saving a
    /// server with both addresses replaces `desk`. Saving one with
    /// `desk.local:7654` alone is refused.
    ///
    /// The store is not written; the caller does that.
    ///
    /// # Errors
    /// [`ServerNameTakenError`] carrying the word and the addresses of the record
    /// that already answers to it.
    pub fn save_server(&mut self, saved_server: SavedServer) -> Result<(), ServerNameTakenError> {
        let is_replaced_server = |existing_saved_server: &SavedServer| {
            existing_saved_server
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
            let word_holding_server = self.saved_servers.iter().find(|existing_saved_server| {
                !is_replaced_server(existing_saved_server)
                    && existing_saved_server.has_name_or_address(new_server_word)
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

    /// The record that answers to `server_name` by its name or by one of its
    /// addresses, and holds none of `server_addresses`. `None` when the name is
    /// free to give to the server at `server_addresses`, which may keep a name
    /// it already holds.
    #[must_use]
    pub fn find_other_server_holding_name(
        &self,
        server_name: &str,
        server_addresses: &ServerAddresses,
    ) -> Option<&SavedServer> {
        self.saved_servers.iter().find(|saved_server| {
            !saved_server
                .server_addresses
                .has_address_in_common(server_addresses)
                && saved_server.has_name_or_address(server_name)
        })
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

    /// Put `connection_token` on the server `server_reference` names. Returns
    /// whether it was put there: `false` when no record answers to
    /// `server_reference`, and `false` when more than one does.
    ///
    /// The store is not written; the caller does that.
    pub fn set_connection_token(
        &mut self,
        server_reference: &str,
        connection_token: ConnectionToken,
    ) -> bool {
        let SavedServerMatch::One { saved_server_index } =
            self.find_saved_server_match(server_reference)
        else {
            return false;
        };
        self.saved_servers[saved_server_index].connection_token = connection_token;
        true
    }

    /// Stamp the server that holds `last_reached_address` with that address and
    /// `last_used_at`: where its last connection opened, and when.
    ///
    /// Nothing changes when no record answers to `last_reached_address`, and
    /// nothing changes when more than one does.
    ///
    /// The store is not written; the caller does that.
    pub fn mark_server_used(&mut self, last_reached_address: &str, last_used_at: SystemTime) {
        if let SavedServerMatch::One { saved_server_index } =
            self.find_saved_server_match(last_reached_address)
        {
            let saved_server = &mut self.saved_servers[saved_server_index];
            saved_server.last_used_at = Some(last_used_at);
            saved_server.last_reached_address = Some(last_reached_address.to_string());
        }
    }

    /// Where in `saved_servers` the server `server_reference` names sits:
    /// [`SavedServerMatch::One`] with its index, [`SavedServerMatch::None`]
    /// when no saved server answers to it, and [`SavedServerMatch::Many`] when
    /// more than one does.
    ///
    /// `server_reference` is matched against every saved server's name and
    /// addresses. Two matches are [`SavedServerMatch::Many`], never a pick.
    /// [`ServerStore::save_server`] refuses every way a store this build wrote
    /// could hold such a pair; a hand-written file can.
    ///
    /// Example — with a record named `work` at `desk.local:7654` and another
    /// at `laptop.local:7654`, `work` and both addresses each name one record.
    /// With two records both named `work`, `work` names neither.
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
