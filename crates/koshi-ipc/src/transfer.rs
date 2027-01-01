//! File transfer: the ids, entries and frames that move files between a
//! viewer machine and a session machine, and the checks each side runs on
//! what the other side sends.
//!
//! A transfer opens with a request on the session plane
//! ([`IpcRequestKind::OpenUpload`](crate::protocol::IpcRequestKind::OpenUpload)
//! and its siblings). After the open is answered, the connection carries this
//! transfer alone: JSON frames
//! ([`TransferSenderFrame`](crate::transfer::TransferSenderFrame) and
//! [`TransferReceiverFrame`](crate::transfer::TransferReceiverFrame)) and binary
//! chunk frames of kind
//! [`TRANSFER_CHUNK_FRAME_KIND`](crate::transfer::TRANSFER_CHUNK_FRAME_KIND).
//!
//! # Chunk layout
//!
//! ```text
//! frame_kind        one byte, 3
//! entry_index       4 bytes, big-endian: the entry the bytes belong to
//! byte_offset       8 bytes, big-endian: where the first byte sits in the entry
//! last_chunk_flag   one byte: 1 when the chunk ends the entry, else 0
//! chunk_bytes       at most MAX_TRANSFER_CHUNK_BYTE_COUNT bytes, to the end of the frame
//! ```
//!
//! Example — the second 1 MiB chunk of entry 2: `03`, `00 00 00 02`,
//! `00 00 00 00 00 10 00 00`, `00`, then 1048576 bytes.
//!
//! # Keepalive frames
//!
//! From the transfer request on, both sides read past every keepalive frame,
//! `80 00 00 00`. When the request names a link timeout, each side writes one
//! when it has written nothing for a third of it and still works: it waits
//! for the other side's next frame, or its work finished a step since the
//! last check ([`start_transfer_keepalives`](crate::transfer::start_transfer_keepalives),
//! [`WorkProgress`](crate::transport::WorkProgress)). A step is one block of a file read or hashed, or one
//! file created, synced or moved, or one folder entry listed.
//!
//! Example — with a link timeout of 30000 ms, a session that hashes 20 GiB
//! of held bytes for 90 seconds writes a keepalive frame every 10 seconds. A
//! session whose disk stops answering mid-hash stops its keepalive frames,
//! and the other side ends the link 30 seconds after the last one.

use std::collections::HashSet;
use std::fmt;
use std::net::TcpStream;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use koshi_core::constant::compute_heartbeat_interval;
use koshi_core::text::is_refused_character;

use crate::bytes::format_hex;
use crate::error::IpcError;
use crate::transport::{
    ConnectionCloser, FrameReader, FrameWriter, WorkProgress, MAX_FRAME_BYTE_COUNT,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// The kind byte of a binary frame that holds one transfer chunk.
pub const TRANSFER_CHUNK_FRAME_KIND: u8 = 3;

/// The bytes a transfer chunk frame holds before its chunk bytes: the kind
/// byte, the entry index, the byte offset and the last-chunk flag.
pub const TRANSFER_CHUNK_FRAME_HEAD_BYTE_COUNT: usize = 14;

/// The most bytes one transfer chunk carries: 1 MiB.
pub const MAX_TRANSFER_CHUNK_BYTE_COUNT: usize = 1024 * 1024;

/// The most entries one transfer holds: 65 536.
pub const MAX_TRANSFER_ENTRY_COUNT: usize = 65_536;

/// The most components one relative path holds: 64.
pub const MAX_RELATIVE_PATH_COMPONENT_COUNT: usize = 64;

/// The most bytes one relative path holds: 4096.
pub const MAX_RELATIVE_PATH_BYTE_COUNT: usize = 4096;

/// The most bytes the JSON of one transfer's entry list takes: 15,396,864.
/// That is [`MAX_FRAME_BYTE_COUNT`] less 21 bytes for each of up to
/// [`MAX_TRANSFER_ENTRY_COUNT`] held byte counts and 4,096 bytes for the other
/// fields of the `OpenUpload` or `DownloadOpened` frame that carries the list.
pub const MAX_TRANSFER_LIST_BYTE_COUNT: usize =
    MAX_FRAME_BYTE_COUNT as usize - MAX_TRANSFER_ENTRY_COUNT * 21 - 4096;

/// The number of bytes in a [`TransferId`] and in a [`Sha256Digest`]: 32.
const DIGEST_BYTE_COUNT: usize = 32;

/// The id of one upload or one download: 256 random bits, written on the
/// wire as 64 lowercase hex characters. The side that starts the transfer
/// makes it, and sends it again to resume the same transfer.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TransferId([u8; DIGEST_BYTE_COUNT]);

impl TransferId {
    /// A fresh id of 256 bits from the operating system's random source.
    ///
    /// # Errors
    /// The operating system's error when its random source cannot be read.
    pub fn generate() -> Result<TransferId, getrandom::Error> {
        let mut id_bytes = [0u8; DIGEST_BYTE_COUNT];
        getrandom::fill(&mut id_bytes)?;
        Ok(TransferId(id_bytes))
    }

    /// The id holding `id_bytes`.
    #[must_use]
    pub fn from_bytes(id_bytes: [u8; DIGEST_BYTE_COUNT]) -> TransferId {
        TransferId(id_bytes)
    }

    /// The 32 bytes the id holds.
    #[must_use]
    pub fn get_bytes(&self) -> [u8; DIGEST_BYTE_COUNT] {
        self.0
    }

    /// The first 8 hex characters of the id: `3f9a0c1d` for an id whose
    /// bytes start `3f 9a 0c 1d`.
    #[must_use]
    pub fn format_short_hex(&self) -> String {
        format_hex(&self.0[..4])
    }

    /// The id that `hex_text`, 64 lowercase hex characters, writes. `None` for
    /// any other text.
    #[must_use]
    pub fn parse_hex(hex_text: &str) -> Option<TransferId> {
        parse_digest_hex(hex_text).map(TransferId)
    }
}

impl fmt::Display for TransferId {
    /// The 64 lowercase hex characters of the id.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&format_hex(&self.0))
    }
}

impl fmt::Debug for TransferId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "TransferId({self})")
    }
}

impl Serialize for TransferId {
    fn serialize<WireSerializer: Serializer>(
        &self,
        serializer: WireSerializer,
    ) -> Result<WireSerializer::Ok, WireSerializer::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for TransferId {
    /// Reads 64 lowercase hex characters. Any other string is the error
    /// `a transfer id is 64 lowercase hex characters`.
    fn deserialize<WireDeserializer: Deserializer<'de>>(
        deserializer: WireDeserializer,
    ) -> Result<TransferId, WireDeserializer::Error> {
        let hex_text = String::deserialize(deserializer)?;
        TransferId::parse_hex(&hex_text)
            .ok_or_else(|| serde::de::Error::custom("a transfer id is 64 lowercase hex characters"))
    }
}

/// The SHA-256 of one file's bytes, written on the wire as 64 lowercase hex
/// characters.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Sha256Digest([u8; DIGEST_BYTE_COUNT]);

impl Sha256Digest {
    /// The SHA-256 a finished `sha2::Sha256` hasher holds.
    #[must_use]
    pub fn from_hasher(hasher: sha2::Sha256) -> Sha256Digest {
        use sha2::Digest;
        Sha256Digest(hasher.finalize().into())
    }
}

impl fmt::Display for Sha256Digest {
    /// The 64 lowercase hex characters of the digest.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&format_hex(&self.0))
    }
}

impl fmt::Debug for Sha256Digest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "Sha256Digest({self})")
    }
}

impl Serialize for Sha256Digest {
    fn serialize<WireSerializer: Serializer>(
        &self,
        serializer: WireSerializer,
    ) -> Result<WireSerializer::Ok, WireSerializer::Error> {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Sha256Digest {
    /// Reads 64 lowercase hex characters. Any other string is the error
    /// `a SHA-256 digest is 64 lowercase hex characters`.
    fn deserialize<WireDeserializer: Deserializer<'de>>(
        deserializer: WireDeserializer,
    ) -> Result<Sha256Digest, WireDeserializer::Error> {
        let hex_text = String::deserialize(deserializer)?;
        parse_digest_hex(&hex_text)
            .map(Sha256Digest)
            .ok_or_else(|| {
                serde::de::Error::custom("a SHA-256 digest is 64 lowercase hex characters")
            })
    }
}

/// The 32 bytes `hex_text` spells, or `None` when it is not exactly 64
/// lowercase hex characters.
pub(crate) fn parse_digest_hex(hex_text: &str) -> Option<[u8; DIGEST_BYTE_COUNT]> {
    let hex_bytes = hex_text.as_bytes();
    if hex_bytes.len() != DIGEST_BYTE_COUNT * 2 {
        return None;
    }
    let mut digest_bytes = [0u8; DIGEST_BYTE_COUNT];
    for (byte_index, hex_pair) in hex_bytes.chunks_exact(2).enumerate() {
        let high_nibble = parse_lowercase_hex_digit(hex_pair[0])?;
        let low_nibble = parse_lowercase_hex_digit(hex_pair[1])?;
        digest_bytes[byte_index] = high_nibble << 4 | low_nibble;
    }
    Some(digest_bytes)
}

/// The value of one lowercase hex digit: `b'0'` to `b'9'` and `b'a'` to
/// `b'f'`. `None` for every other byte, `b'A'` included.
fn parse_lowercase_hex_digit(hex_digit: u8) -> Option<u8> {
    match hex_digit {
        b'0'..=b'9' => Some(hex_digit - b'0'),
        b'a'..=b'f' => Some(hex_digit - b'a' + 10),
        _ => None,
    }
}

/// What one transfer entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransferEntryKind {
    /// A regular file: its bytes travel as chunks.
    File,
    /// A folder: the receiver creates it, and no bytes travel.
    Folder,
}

/// One file or folder of a transfer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferEntry {
    /// The entry's path inside the transfer, its components joined with `/`:
    /// `shot.png`, or `My Docs/notes/a.txt` inside a dropped folder. Every
    /// component passes [`validate_relative_path`].
    pub relative_path: String,
    /// Whether the entry is a file or a folder.
    pub entry_kind: TransferEntryKind,
    /// The file's size in bytes, as the sender read it. `0` for a folder.
    pub byte_count: u64,
    /// Whether the owner may run the file: the receiver makes the copy `0700`
    /// on Unix when it is set, else `0600`. Ignored for a folder, on a
    /// Windows receiver, and by a download receiver, which always makes `0600`.
    pub is_owner_executable: bool,
    /// The file's modification time in milliseconds since the Unix epoch, as
    /// the sender read it, or `None` when the sender could not read it.
    pub modified_unix_ms: Option<i64>,
}

/// Why an entry list is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum TransferEntryError {
    /// The list holds no entry.
    #[error("the transfer names no file")]
    NoEntries,
    /// The list holds more than [`MAX_TRANSFER_ENTRY_COUNT`] entries.
    #[error("the transfer names {entry_count} entries, more than {MAX_TRANSFER_ENTRY_COUNT}")]
    TooManyEntries {
        /// How many entries the list holds.
        entry_count: usize,
    },
    /// An entry's path breaks a rule of [`validate_relative_path`].
    #[error("entry {entry_index} has a path that {path_error}")]
    InvalidPath {
        /// The index of the entry in the list.
        entry_index: usize,
        /// The rule the path breaks.
        path_error: RelativePathError,
    },
    /// Two entries name the same path.
    #[error("entries {first_entry_index} and {second_entry_index} name the same path")]
    DuplicatePath {
        /// The index of the first entry that names the path.
        first_entry_index: usize,
        /// The index of the second entry that names it.
        second_entry_index: usize,
    },
    /// A folder entry names a byte count other than `0`.
    #[error("entry {entry_index} is a folder that names {byte_count} bytes")]
    FolderWithBytes {
        /// The index of the entry in the list.
        entry_index: usize,
        /// The byte count it names.
        byte_count: u64,
    },
    /// An entry inside a folder comes before that folder's own entry, or
    /// names a parent that no folder entry names.
    #[error("entry {entry_index} sits in a folder that no earlier entry names")]
    ParentNotListed {
        /// The index of the entry in the list.
        entry_index: usize,
    },
    /// The byte counts of the entries add up past `u64::MAX`.
    #[error("the byte counts of the transfer add up past the largest count")]
    TotalByteCountOverflow,
}

/// Why a relative path is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum RelativePathError {
    /// The path holds more than [`MAX_RELATIVE_PATH_BYTE_COUNT`] bytes.
    #[error("is longer than {MAX_RELATIVE_PATH_BYTE_COUNT} bytes")]
    TooLong,
    /// The path holds more than [`MAX_RELATIVE_PATH_COMPONENT_COUNT`]
    /// components.
    #[error("holds more than {MAX_RELATIVE_PATH_COMPONENT_COUNT} components")]
    TooManyComponents,
    /// A component is empty: the path is empty, starts or ends with `/`, or
    /// holds `//`.
    #[error("holds an empty component")]
    EmptyComponent,
    /// A component is `.` or `..`.
    #[error("holds a . or .. component")]
    DotComponent,
    /// A component holds the byte `0`.
    #[error("holds a NUL character")]
    NulCharacter,
}

/// The components of `relative_path`, split on `/`, once every rule holds:
///
/// 1. at most [`MAX_RELATIVE_PATH_BYTE_COUNT`] bytes;
/// 2. at most [`MAX_RELATIVE_PATH_COMPONENT_COUNT`] components;
/// 3. no empty component, so no leading, trailing or doubled `/`;
/// 4. no `.` or `..` component;
/// 5. no NUL character.
///
/// A backslash is a plain character here; [`sanitize_received_name`] turns
/// it into `_` on a Windows receiver.
///
/// - `"My Docs/a.txt"` → `["My Docs", "a.txt"]`
/// - `"/etc/passwd"` → [`RelativePathError::EmptyComponent`]
/// - `"a/../b"` → [`RelativePathError::DotComponent`]
///
/// # Errors
/// The first rule, in the order above, that the path breaks.
pub fn validate_relative_path(relative_path: &str) -> Result<Vec<&str>, RelativePathError> {
    if relative_path.len() > MAX_RELATIVE_PATH_BYTE_COUNT {
        return Err(RelativePathError::TooLong);
    }
    let path_components: Vec<&str> = relative_path.split('/').collect();
    if path_components.len() > MAX_RELATIVE_PATH_COMPONENT_COUNT {
        return Err(RelativePathError::TooManyComponents);
    }
    for path_component in &path_components {
        if path_component.is_empty() {
            return Err(RelativePathError::EmptyComponent);
        }
        if *path_component == "." || *path_component == ".." {
            return Err(RelativePathError::DotComponent);
        }
        if path_component.contains('\0') {
            return Err(RelativePathError::NulCharacter);
        }
    }
    Ok(path_components)
}

/// The total byte count of `transfer_entries`, once the list holds:
///
/// 1. at least one entry, and at most [`MAX_TRANSFER_ENTRY_COUNT`];
/// 2. a path on each entry that passes [`validate_relative_path`];
/// 3. no path named twice;
/// 4. a byte count of `0` on each folder;
/// 5. each entry inside a folder comes after a folder entry that names its
///    parent path;
/// 6. byte counts that add up inside `u64`.
///
/// Example: `[Folder "a", File "a/b.txt"]` holds; `[File "a/b.txt", Folder
/// "a"]` breaks rule 5 at entry 0.
///
/// # Errors
/// The first rule, in the order above, that the list breaks.
pub fn validate_transfer_entries(
    transfer_entries: &[TransferEntry],
) -> Result<u64, TransferEntryError> {
    if transfer_entries.is_empty() {
        return Err(TransferEntryError::NoEntries);
    }
    if transfer_entries.len() > MAX_TRANSFER_ENTRY_COUNT {
        return Err(TransferEntryError::TooManyEntries {
            entry_count: transfer_entries.len(),
        });
    }
    let mut entry_kind_by_path: std::collections::HashMap<&str, (usize, TransferEntryKind)> =
        std::collections::HashMap::with_capacity(transfer_entries.len());
    let mut total_byte_count: u64 = 0;
    for (entry_index, transfer_entry) in transfer_entries.iter().enumerate() {
        if let Err(path_error) = validate_relative_path(&transfer_entry.relative_path) {
            return Err(TransferEntryError::InvalidPath {
                entry_index,
                path_error,
            });
        }
        if let Some(&(first_entry_index, _)) =
            entry_kind_by_path.get(transfer_entry.relative_path.as_str())
        {
            return Err(TransferEntryError::DuplicatePath {
                first_entry_index,
                second_entry_index: entry_index,
            });
        }
        if transfer_entry.entry_kind == TransferEntryKind::Folder && transfer_entry.byte_count != 0
        {
            return Err(TransferEntryError::FolderWithBytes {
                entry_index,
                byte_count: transfer_entry.byte_count,
            });
        }
        if let Some((parent_path, _)) = transfer_entry.relative_path.rsplit_once('/') {
            let is_parent_listed_folder = matches!(
                entry_kind_by_path.get(parent_path),
                Some((_, TransferEntryKind::Folder))
            );
            if !is_parent_listed_folder {
                return Err(TransferEntryError::ParentNotListed { entry_index });
            }
        }
        entry_kind_by_path.insert(
            &transfer_entry.relative_path,
            (entry_index, transfer_entry.entry_kind),
        );
        total_byte_count = total_byte_count
            .checked_add(transfer_entry.byte_count)
            .ok_or(TransferEntryError::TotalByteCountOverflow)?;
    }
    Ok(total_byte_count)
}

/// The bytes of the JSON that encodes `transfer_entry` inside a frame,
/// counted as they are written, with nothing kept. A list of entries takes
/// 1 byte, plus each entry's count plus 1: its brackets and its commas.
///
/// Example: `File "a"` of 1 byte with no modification time counts the 108
/// bytes of `{"relative_path":"a","entry_kind":"File","byte_count":1,...}`.
#[must_use]
pub fn compute_transfer_entry_byte_count(transfer_entry: &TransferEntry) -> usize {
    count_json_bytes(transfer_entry)
}

/// The bytes of the JSON that encodes `json_source`, counted as they are
/// written, with nothing kept.
///
/// # Panics
/// Panics when `json_source` does not encode, such as a map whose keys are not
/// text.
pub(crate) fn count_json_bytes(json_source: &impl Serialize) -> usize {
    let mut byte_counter = ByteCounter { byte_count: 0 };
    serde_json::to_writer(&mut byte_counter, json_source).expect("the source encodes to JSON");
    byte_counter.byte_count
}

/// A writer that keeps nothing and counts the bytes written to it.
struct ByteCounter {
    /// The bytes written so far.
    byte_count: usize,
}

impl std::io::Write for ByteCounter {
    fn write(&mut self, written_bytes: &[u8]) -> std::io::Result<usize> {
        self.byte_count += written_bytes.len();
        Ok(written_bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The path, quoting and naming rules of a machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OsFamily {
    /// Linux and macOS.
    Posix,
    /// Windows.
    Windows,
}

impl OsFamily {
    /// The family of the machine this build runs on.
    #[must_use]
    pub fn get_own() -> OsFamily {
        if cfg!(windows) {
            OsFamily::Windows
        } else {
            OsFamily::Posix
        }
    }
}

/// `wanted_name` when `taken_lowercase_names` does not hold it in lowercase,
/// else the first of `<stem> (2)<extension>`, `<stem> (3)<extension>`, …
/// that it does not hold. The extension starts at the last `.` that is not
/// the first character.
///
/// - `"a.png"` with `a.png` taken → `"a (2).png"`
/// - `".bashrc"` with `.bashrc` taken → `".bashrc (2)"`
/// - `"Makefile"` with `makefile` and `makefile (2)` taken → `"Makefile (3)"`
#[must_use]
pub fn pick_free_name(wanted_name: &str, taken_lowercase_names: &HashSet<String>) -> String {
    let mut copy_number: u64 = 1;
    loop {
        let candidate_name = format_copy_name(wanted_name, copy_number);
        if !taken_lowercase_names.contains(&candidate_name.to_lowercase()) {
            return candidate_name;
        }
        copy_number += 1;
    }
}

/// The most bytes of a file name on Linux, macOS and Windows file systems.
const MAX_FILE_NAME_BYTE_COUNT: usize = 255;

/// The name of copy `copy_number` of `wanted_name`, counting from `1`:
/// `wanted_name` itself for `1`, and the name [`format_marked_name`] gives
/// with `copy_number` for every later copy. An upload, a download and a kept
/// edit name their copies with it.
///
/// - `"report.pdf"`, `1` → `"report.pdf"`
/// - `"report.pdf"`, `2` → `"report (2).pdf"`
/// - `".bashrc"`, `2` → `".bashrc (2)"`
/// - `"photos"`, `3` → `"photos (3)"`
#[must_use]
pub fn format_copy_name(wanted_name: &str, copy_number: u64) -> String {
    if copy_number <= 1 {
        return wanted_name.to_string();
    }
    format_marked_name(wanted_name, &copy_number.to_string())
}

/// `<stem> (<mark_text>)<extension>` of `wanted_name`. The extension starts at
/// the last `.` that is not the first character. A name over 255 bytes loses
/// characters from the end of its stem until it has 255 bytes at most. An
/// extension that leaves no byte for the stem counts as part of the stem.
/// `mark_text` has 200 bytes at most.
///
/// - `"report.pdf"`, `"laptop"` → `"report (laptop).pdf"`
/// - `"notes"`, `"laptop 2"` → `"notes (laptop 2)"`
/// - 250 times `a` and `.txt`, `"laptop"` → 242 times `a` and ` (laptop).txt`
#[must_use]
pub fn format_marked_name(wanted_name: &str, mark_text: &str) -> String {
    let name_mark = format!(" ({mark_text})");
    let stem_limit = MAX_FILE_NAME_BYTE_COUNT.saturating_sub(name_mark.len());
    let (name_stem, name_extension) = match wanted_name.rfind('.') {
        Some(dot_index) if dot_index > 0 && wanted_name.len() - dot_index < stem_limit => {
            wanted_name.split_at(dot_index)
        }
        _ => (wanted_name, ""),
    };
    let mut stem_byte_count = name_stem.len().min(stem_limit - name_extension.len());
    while !name_stem.is_char_boundary(stem_byte_count) {
        stem_byte_count -= 1;
    }
    format!(
        "{}{name_mark}{name_extension}",
        &name_stem[..stem_byte_count]
    )
}

/// The device names Windows reserves in every folder, matched without regard
/// to case against the part of a name before its first `.`, with trailing
/// spaces removed.
const WINDOWS_RESERVED_NAMES: [&str; 30] = [
    "CON",
    "PRN",
    "AUX",
    "NUL",
    "COM0",
    "COM1",
    "COM2",
    "COM3",
    "COM4",
    "COM5",
    "COM6",
    "COM7",
    "COM8",
    "COM9",
    "LPT0",
    "LPT1",
    "LPT2",
    "LPT3",
    "LPT4",
    "LPT5",
    "LPT6",
    "LPT7",
    "LPT8",
    "LPT9",
    "COM\u{b9}",
    "COM\u{b2}",
    "COM\u{b3}",
    "LPT\u{b9}",
    "LPT\u{b2}",
    "LPT\u{b3}",
];

/// `received_name`, one path component that passed
/// [`validate_relative_path`], as the receiver writes it:
///
/// 1. every control character (C0, DEL, C1), bidi control, line or
///    paragraph separator, noncharacter, interlinear annotation mark and tag
///    character becomes `_`, on every receiver;
/// 2. on a [`OsFamily::Windows`] receiver, each of
///    `< > : " / \ ? * |` becomes `_`, a trailing `.` or space becomes `_`,
///    and a name whose part before its first `.` is a reserved device name
///    (`CON`, `NUL`, `COM1` and the rest) takes a leading `_`.
///
/// - `"a\u{1b}[201~b"` → `"a_[201~b"`
/// - `"report?.txt"` on Windows → `"report_.txt"`; on POSIX, unchanged
/// - `"con.txt"` on Windows → `"_con.txt"`
/// - `"notes. "` on Windows → `"notes._"`
#[must_use]
pub fn sanitize_received_name(received_name: &str, receiver_os_family: OsFamily) -> String {
    let mut sanitized_name: String = received_name
        .chars()
        .map(|name_character| {
            let is_windows_refused = receiver_os_family == OsFamily::Windows
                && matches!(
                    name_character,
                    '<' | '>' | ':' | '"' | '/' | '\\' | '?' | '*' | '|'
                );
            if is_windows_refused || is_refused_character(name_character) {
                '_'
            } else {
                name_character
            }
        })
        .collect();
    if receiver_os_family == OsFamily::Posix {
        return sanitized_name;
    }
    if sanitized_name.ends_with(['.', ' ']) {
        sanitized_name.pop();
        sanitized_name.push('_');
    }
    let name_stem = sanitized_name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ');
    let is_reserved_name = WINDOWS_RESERVED_NAMES
        .iter()
        .any(|reserved_name| name_stem.eq_ignore_ascii_case(reserved_name));
    if is_reserved_name {
        sanitized_name.insert(0, '_');
    }
    sanitized_name
}

/// `file_name`, a name the sending machine's file system holds, as the text a
/// transfer entry carries. On Unix, each byte that is not part of valid UTF-8
/// becomes `_`. On Windows, each unpaired surrogate becomes `_`.
///
/// `b"caf\xe9.txt"` on Unix → `"caf_.txt"`.
#[must_use]
pub fn convert_file_name_to_wire_text(file_name: &std::ffi::OsStr) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;

        let mut wire_text = String::with_capacity(file_name.len());
        for utf8_chunk in file_name.as_bytes().utf8_chunks() {
            wire_text.push_str(utf8_chunk.valid());
            for _ in utf8_chunk.invalid() {
                wire_text.push('_');
            }
        }
        wire_text
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;

        char::decode_utf16(file_name.encode_wide())
            .map(|decoded_character| decoded_character.unwrap_or('_'))
            .collect()
    }
}

/// Why the session refused an `OpenUpload`. Nothing was written for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum UploadRefusal {
    /// The connection may not upload: a caller on another machine whose
    /// grant reaches one session, on a connection whose transfer ticket
    /// names no client attached to this session.
    #[error("this token reaches one session and names no attached terminal, so it cannot upload")]
    NotAllowed,
    /// The entry list breaks a rule of [`validate_transfer_entries`].
    #[error("the upload's file list is refused: {entry_error}")]
    InvalidEntries {
        /// The rule the list breaks.
        entry_error: TransferEntryError,
    },
    /// `total_byte_count` is not the sum of the entries' byte counts.
    #[error("the upload names {declared_byte_count} bytes, and its files hold {entry_byte_count}")]
    TotalByteCountMismatch {
        /// The total the request named.
        declared_byte_count: u64,
        /// The sum of the entries' byte counts.
        entry_byte_count: u64,
    },
    /// The uploads folder's file system holds fewer free bytes than the
    /// upload still needs.
    #[error("the session machine has {free_byte_count} bytes free, and the upload needs {needed_byte_count}")]
    NotEnoughSpace {
        /// The free bytes the file system reported.
        free_byte_count: u64,
        /// The bytes the upload still needs: its total less the bytes the
        /// staging folder already holds.
        needed_byte_count: u64,
    },
    /// The uploads folder cannot be found, created or read.
    #[error("the uploads folder cannot be used: {error_detail}")]
    UploadsFolderUnavailable {
        /// The OS error, filtered by
        /// [`sanitize_reported_text`](koshi_core::text::sanitize_reported_text).
        error_detail: String,
    },
    /// The upload id names an upload that another credential started: another
    /// grant, or another account of the session machine.
    #[error("this upload was started by another token or account")]
    CredentialMismatch,
    /// The upload id names an upload whose file list differs from this one.
    #[error("this upload was started with another file list")]
    EntriesChanged,
    /// The caller's account holds as many live transfer connections to this
    /// session as it may.
    #[error("{live_transfer_connection_count} transfers from this account are running")]
    TooManyTransfers {
        /// How many live transfer connections the account holds.
        live_transfer_connection_count: u32,
    },
}

/// Why a terminal cannot receive a pane download.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReceiveBlock {
    /// The terminal joined with a token whose grant reaches one session.
    OneSessionToken,
    /// The terminal runs as another account of the session machine.
    OtherAccount,
}

impl fmt::Display for ReceiveBlock {
    /// `joined with a token for one session`, or `runs as another account
    /// of this machine`.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ReceiveBlock::OneSessionToken => {
                formatter.write_str("joined with a token for one session")
            }
            ReceiveBlock::OtherAccount => {
                formatter.write_str("runs as another account of this machine")
            }
        }
    }
}

/// Why the session refused a download request. Nothing was sent for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum DownloadRefusal {
    /// The connection may not make this request: an `OfferDownload` from a
    /// caller that is not the account that runs the session, an
    /// `OpenDownload` from a caller whose transfer ticket names no attached
    /// client, or a `RequestDownload` from a caller whose grant does not
    /// reach the whole machine.
    #[error("this connection cannot move files from the session")]
    NotAllowed,
    /// A named path cannot be read, is neither a file nor a folder, or the
    /// paths hold more entries than a transfer holds.
    #[error("{error_detail}")]
    PathsRefused {
        /// What the walk of the paths reported, filtered by
        /// [`sanitize_reported_text`](koshi_core::text::sanitize_reported_text).
        error_detail: String,
    },
    /// The terminal `--client` names cannot receive files.
    #[error("{client_label} {receive_block} and cannot receive files")]
    NamedClientCannotReceive {
        /// The label of the named terminal.
        client_label: String,
        /// Why it cannot receive.
        receive_block: ReceiveBlock,
    },
    /// The terminal that last typed in the pane cannot receive files. Keys,
    /// pasted text, and a key binding that writes to the pane count as
    /// typing. A mouse report or a scroll does not count.
    #[error(
        "{client_label} {receive_block} and cannot receive files. Name a terminal with --client."
    )]
    LastTypistCannotReceive {
        /// The label of the terminal that typed last.
        client_label: String,
        /// Why it cannot receive.
        receive_block: ReceiveBlock,
    },
    /// `--client` names a client that is not attached to this session.
    #[error("client {client_id} is not attached to this session")]
    ClientNotAttached {
        /// The client id the request named.
        client_id: String,
    },
    /// No attached terminal can receive files.
    #[error("no attached terminal can receive files")]
    NoClientCanReceive,
    /// More than one attached terminal can receive files, and none typed in
    /// the pane.
    #[error("Several terminals can receive files: {}. Name one with --client.", client_labels.join(", "))]
    SeveralClientsCanReceive {
        /// The labels of the terminals that can receive, in attach order.
        client_labels: Vec<String>,
    },
    /// The receiving client has no remote attachment record, no subscriber,
    /// or a subscriber whose receiver is gone, so the offer cannot reach it.
    #[error("Client {client_id} is not reading the session. Nothing was sent.")]
    ClientNotReading {
        /// The receiving client's id.
        client_id: String,
    },
    /// No offer of this session holds the download id.
    #[error("this session holds no such download")]
    OfferNotFound,
    /// The offer was made to another terminal.
    #[error("this download was offered to another terminal")]
    OfferForAnotherClient,
    /// Another `koshi download` connection is bound to the offer of this
    /// download id.
    #[error("this download is already running on another connection")]
    AlreadyRunning,
}

/// What a viewer that saves a download already holds of one file: the bytes
/// of a partial file left by an earlier run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldPrefix {
    /// The file's index in the entry list `DownloadListed` named.
    pub entry_index: u32,
    /// How many bytes the partial file holds.
    pub held_byte_count: u64,
    /// The SHA-256 of those bytes.
    pub prefix_sha256: Sha256Digest,
}

/// A frame the session writes on the connection of an `OfferDownload` after
/// the `DownloadOffered` answer. The connection carries this offer alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DownloadOfferUpdate {
    /// The receiving viewer saved the offer, and its bytes start to move.
    Accepted,
    /// The receiving viewer holds `held_byte_count` bytes of the download.
    Progress {
        /// The bytes the viewer holds.
        held_byte_count: u64,
    },
    /// Every file is saved. `saved_names` holds the name each top-level
    /// entry took in the viewer's download folder, in entry order.
    Saved {
        /// The final names of the top-level entries.
        saved_names: Vec<String>,
    },
    /// The receiving viewer declined the offer.
    Declined,
    /// The transfer ended before every file was saved.
    Failed {
        /// Why it ended.
        transfer_failure: TransferFailure,
    },
    /// The receiving viewer left the session before the download finished, or
    /// its link dropped and it did not attach again while the view it left
    /// stood: 24 hours.
    ReceiverLeft,
    /// The link of the receiving viewer dropped. The offer waits for that
    /// viewer to attach again.
    ReceiverAway,
    /// The receiving viewer attached again after `ReceiverAway`, under the
    /// label `receiving_client_label`, and holds the offer.
    ReceiverReturned {
        /// What the session calls the viewer now, such as `alice (laptop)`.
        receiving_client_label: String,
    },
}

/// Why a transfer ended before its last file was saved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum TransferFailure {
    /// A chunk names an entry the transfer does not hold, or a folder.
    #[error("a chunk names entry {entry_index}, which is not a file of the transfer")]
    InvalidEntryIndex {
        /// The entry index the chunk named.
        entry_index: u32,
    },
    /// A chunk does not start where the entry's held bytes end.
    #[error("a chunk of entry {entry_index} starts at byte {received_byte_offset}, not at byte {expected_byte_offset}")]
    UnexpectedByteOffset {
        /// The entry the chunk belongs to.
        entry_index: u32,
        /// Where the entry's held bytes end.
        expected_byte_offset: u64,
        /// Where the chunk said it starts.
        received_byte_offset: u64,
    },
    /// A chunk carries a byte past the entry's declared size.
    #[error("entry {entry_index} sent more than its {byte_count} bytes")]
    ByteCountExceeded {
        /// The entry the chunk belongs to.
        entry_index: u32,
        /// The entry's declared size.
        byte_count: u64,
    },
    /// An entry ended before all its declared bytes arrived.
    #[error("entry {entry_index} ended at byte {held_byte_count} of {byte_count}")]
    EntryIncomplete {
        /// The entry that ended.
        entry_index: u32,
        /// The bytes the receiver holds.
        held_byte_count: u64,
        /// The entry's declared size.
        byte_count: u64,
    },
    /// An entry's bytes did not match the sender's SHA-256 twice.
    #[error("entry {entry_index} arrived damaged twice")]
    HashMismatch {
        /// The entry whose bytes did not match.
        entry_index: u32,
    },
    /// The sender's file changed size or vanished while it was read.
    #[error("{relative_path} changed while it was sent")]
    SourceChanged {
        /// The entry's path inside the transfer, filtered by
        /// [`sanitize_reported_text`](koshi_core::text::sanitize_reported_text):
        /// `report.log`.
        relative_path: String,
    },
    /// The receiver cannot write a file or a folder.
    #[error("the copy cannot be written: {error_detail}")]
    WriteFailed {
        /// The OS error, filtered by
        /// [`sanitize_reported_text`](koshi_core::text::sanitize_reported_text).
        error_detail: String,
    },
    /// The sender cannot open or read a file.
    #[error("{relative_path} cannot be read: {error_detail}")]
    SourceUnreadable {
        /// The entry's path inside the transfer, filtered by
        /// [`sanitize_reported_text`](koshi_core::text::sanitize_reported_text):
        /// `report.log`.
        relative_path: String,
        /// The OS error, filtered by
        /// [`sanitize_reported_text`](koshi_core::text::sanitize_reported_text).
        error_detail: String,
    },
    /// The receiver's disk holds fewer free bytes than the transfer still
    /// needs.
    #[error("the receiving machine has {free_byte_count} bytes free, and the transfer needs {needed_byte_count}")]
    NotEnoughSpace {
        /// The free bytes of the disk that receives.
        free_byte_count: u64,
        /// The bytes the transfer still needs.
        needed_byte_count: u64,
    },
    /// The `download-folder` of the receiving terminal does not exist.
    #[error("download-folder {folder_path} does not exist. Create it or change download-folder.")]
    DownloadFolderMissing {
        /// The folder, filtered by
        /// [`sanitize_reported_text`](koshi_core::text::sanitize_reported_text).
        folder_path: String,
    },
    /// The receiving terminal sets no `download-folder`, and its OS names no
    /// download folder.
    #[error("This machine names no download folder. Set download-folder in the file-transfer block of koshi.kdl.")]
    NoDownloadFolder,
    /// The receiving terminal could not open or keep a transfer connection to
    /// the session.
    #[error("the receiving terminal stopped: {error_detail}")]
    ReceiverStopped {
        /// What ended the last attempt, filtered by
        /// [`sanitize_reported_text`](koshi_core::text::sanitize_reported_text):
        /// `the server refused the ticket`.
        error_detail: String,
    },
    /// A frame does not read as the next frame of the transfer.
    #[error("the other side sent a frame this transfer cannot read: {error_detail}")]
    MalformedFrame {
        /// What did not read, filtered by
        /// [`sanitize_reported_text`](koshi_core::text::sanitize_reported_text).
        error_detail: String,
    },
}

/// A frame the side that sends a transfer's bytes writes after the transfer
/// opened, beside its chunk frames: the caller after `UploadOpened`, and the
/// session after `DownloadOpened` or `DownloadListed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransferSenderFrame {
    /// The session's answer to [`TransferReceiverFrame::HeldPrefixes`], and
    /// the first frame after `DownloadListed`: the bytes the caller holds of
    /// each entry, as the session accepts them, in entry order. A file keeps
    /// its held bytes when the SHA-256 of the same first bytes of the
    /// session's file matches, and holds `0` otherwise. The session sends
    /// each file from its count.
    HeldBytesAccepted {
        /// The accepted bytes of each entry, `0` for a folder.
        held_byte_count_by_entry: Vec<u64>,
    },
    /// Every byte of the file entry `entry_index` went out, and `sha256` is
    /// the SHA-256 of those bytes as the sender read them.
    EntryDone {
        /// The file entry that ended.
        entry_index: u32,
        /// The SHA-256 the sender computed.
        sha256: Sha256Digest,
    },
    /// The sender cannot send the rest: a file changed while it was read
    /// ([`TransferFailure::SourceChanged`]) or cannot be read
    /// ([`TransferFailure::SourceUnreadable`]). The sender writes nothing after it.
    SendFailed {
        /// Why the sender stopped.
        transfer_failure: TransferFailure,
    },
}

/// A frame the side that receives a transfer's bytes writes after the
/// transfer opened: the session for an upload, and the viewer for a download,
/// after `DownloadOpened` or `DownloadListed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TransferReceiverFrame {
    /// The viewer's first frame after `DownloadListed`: what it holds of
    /// each file from an earlier run, one row per file that holds a byte.
    HeldPrefixes {
        /// The held bytes of each such file.
        held_prefixes: Vec<HeldPrefix>,
    },
    /// A chunk of the file entry `entry_index` is written, and the entry now
    /// holds `held_byte_count` bytes.
    ChunkTaken {
        /// The file entry the chunk belonged to.
        entry_index: u32,
        /// The bytes the entry holds.
        held_byte_count: u64,
    },
    /// The bytes of each file entry of `entry_indexes` did not match: its
    /// SHA-256 at its `EntryDone`, or its held bytes on disk in the
    /// receiver's settle pass. The receiver emptied each file, and the sender
    /// sends each one again from byte `0`, in list order. One frame names
    /// every file one settle pass restarted, in entry order.
    ///
    /// Example: the settle pass finds the held bytes of entries `3` and `7`
    /// changed and writes `EntriesRestarted { entry_indexes: [3, 7] }`.
    EntriesRestarted {
        /// The file entries to send again.
        entry_indexes: Vec<u32>,
    },
    /// Every file of an upload is written and moved under its final name.
    /// `remote_paths` holds the final path of each top-level entry, in entry
    /// order.
    UploadFinished {
        /// The final paths of the top-level entries.
        remote_paths: Vec<String>,
    },
    /// Every file of a download is written and moved under its final name.
    /// `saved_names` holds the name each top-level entry took in the folder
    /// it was saved in, in entry order: `report (1).pdf` when `report.pdf`
    /// was taken.
    DownloadFinished {
        /// The final names of the top-level entries.
        saved_names: Vec<String>,
    },
    /// The transfer ended before it finished. The receiver keeps the bytes it
    /// wrote for a resume under the same id.
    TransferFailed {
        /// Why it ended.
        transfer_failure: TransferFailure,
    },
}

/// One transfer chunk, read off one binary frame by
/// [`decode_transfer_chunk_frame`]. It holds the frame's whole payload, and its
/// chunk bytes are the payload after the head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TransferChunkFrame {
    /// The index of the entry the bytes belong to.
    entry_index: u32,
    /// Where the chunk's first byte sits in the entry.
    byte_offset: u64,
    /// Whether the chunk ends the entry.
    is_last_chunk: bool,
    /// The frame's payload, its head included.
    frame_payload: Vec<u8>,
}

impl TransferChunkFrame {
    /// The index of the entry the bytes belong to.
    #[must_use]
    pub fn get_entry_index(&self) -> u32 {
        self.entry_index
    }

    /// Where the chunk's first byte sits in the entry.
    #[must_use]
    pub fn get_byte_offset(&self) -> u64 {
        self.byte_offset
    }

    /// Whether the chunk ends the entry: the frame's last-chunk flag is `1`.
    #[must_use]
    pub fn is_last_chunk(&self) -> bool {
        self.is_last_chunk
    }

    /// The chunk's bytes: the payload after its
    /// [`TRANSFER_CHUNK_FRAME_HEAD_BYTE_COUNT`] bytes of head. Empty for a
    /// frame that holds only its head.
    #[must_use]
    pub fn get_chunk_bytes(&self) -> &[u8] {
        &self.frame_payload[TRANSFER_CHUNK_FRAME_HEAD_BYTE_COUNT..]
    }
}

/// Why a binary frame is not a transfer chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TransferChunkDecodeError {
    /// The payload is shorter than [`TRANSFER_CHUNK_FRAME_HEAD_BYTE_COUNT`].
    #[error("a transfer chunk frame ends inside its head")]
    Truncated,
    /// The kind byte is not [`TRANSFER_CHUNK_FRAME_KIND`].
    #[error("a binary frame of kind {frame_kind} is not a transfer chunk")]
    WrongFrameKind {
        /// The kind byte the payload starts with.
        frame_kind: u8,
    },
    /// The last-chunk flag is neither `0` nor `1`.
    #[error("a transfer chunk's last-chunk flag is {last_chunk_flag}, not 0 or 1")]
    InvalidLastChunkFlag {
        /// The flag byte.
        last_chunk_flag: u8,
    },
    /// The chunk carries more than [`MAX_TRANSFER_CHUNK_BYTE_COUNT`] bytes.
    #[error("a transfer chunk carries {chunk_byte_count} bytes, more than {MAX_TRANSFER_CHUNK_BYTE_COUNT}")]
    ChunkTooLarge {
        /// How many bytes the chunk carries.
        chunk_byte_count: usize,
    },
}

/// The head of the chunk frame that carries the bytes at `byte_offset` of
/// entry `entry_index`: the kind byte `3`, both numbers big-endian, and the
/// last-chunk flag `1` when `is_last_chunk` is set, else `0`. The chunk
/// bytes follow the head in the same frame.
#[must_use]
pub fn build_transfer_chunk_frame_head(
    entry_index: u32,
    byte_offset: u64,
    is_last_chunk: bool,
) -> [u8; TRANSFER_CHUNK_FRAME_HEAD_BYTE_COUNT] {
    let mut frame_head = [0u8; TRANSFER_CHUNK_FRAME_HEAD_BYTE_COUNT];
    frame_head[0] = TRANSFER_CHUNK_FRAME_KIND;
    frame_head[1..5].copy_from_slice(&entry_index.to_be_bytes());
    frame_head[5..13].copy_from_slice(&byte_offset.to_be_bytes());
    frame_head[13] = u8::from(is_last_chunk);
    frame_head
}

/// Read one transfer chunk frame from `frame_payload`, whose first byte is
/// the kind byte. The frame keeps the payload and copies no byte of it.
///
/// # Errors
/// [`TransferChunkDecodeError::Truncated`] for a payload shorter than its
/// head, [`TransferChunkDecodeError::WrongFrameKind`] for a kind byte other
/// than `3`, [`TransferChunkDecodeError::InvalidLastChunkFlag`] for a flag
/// byte other than `0` and `1`, and
/// [`TransferChunkDecodeError::ChunkTooLarge`] for more than
/// [`MAX_TRANSFER_CHUNK_BYTE_COUNT`] chunk bytes.
pub fn decode_transfer_chunk_frame(
    frame_payload: Vec<u8>,
) -> Result<TransferChunkFrame, TransferChunkDecodeError> {
    let Some(frame_head) = frame_payload.first_chunk::<TRANSFER_CHUNK_FRAME_HEAD_BYTE_COUNT>()
    else {
        return Err(TransferChunkDecodeError::Truncated);
    };
    if frame_head[0] != TRANSFER_CHUNK_FRAME_KIND {
        return Err(TransferChunkDecodeError::WrongFrameKind {
            frame_kind: frame_head[0],
        });
    }
    let is_last_chunk = match frame_head[13] {
        0 => false,
        1 => true,
        last_chunk_flag => {
            return Err(TransferChunkDecodeError::InvalidLastChunkFlag { last_chunk_flag })
        }
    };
    let chunk_byte_count = frame_payload.len() - TRANSFER_CHUNK_FRAME_HEAD_BYTE_COUNT;
    if chunk_byte_count > MAX_TRANSFER_CHUNK_BYTE_COUNT {
        return Err(TransferChunkDecodeError::ChunkTooLarge { chunk_byte_count });
    }
    let entry_index =
        u32::from_be_bytes([frame_head[1], frame_head[2], frame_head[3], frame_head[4]]);
    let mut byte_offset_bytes = [0u8; 8];
    byte_offset_bytes.copy_from_slice(&frame_head[5..13]);
    Ok(TransferChunkFrame {
        entry_index,
        byte_offset: u64::from_be_bytes(byte_offset_bytes),
        is_last_chunk,
        frame_payload,
    })
}

/// The stop of one transfer flow: the flag its sending and counting loops
/// read, and the connection its running attempt holds. A dial of a server with
/// several addresses holds one per address
/// ([`connect_first_tls_stream`](crate::tls::connect_first_tls_stream)).
///
/// [`TransferStop::stop`] sets the flag and ends that connection, as
/// [`TransferStop::end_attempt_connection`] states. A read or a write that
/// waits on either kind of connection ends at once, such as the wait for a
/// free place among the grant's transfer connections, or a chunk write to a
/// receiver that reads nothing.
#[derive(Debug, Default)]
pub struct TransferStop {
    /// Set by [`TransferStop::stop`].
    is_stopped: AtomicBool,
    /// The handle on the running attempt's connection, or `None` while no
    /// attempt holds one.
    attempt_connection: Mutex<Option<AttemptConnection>>,
    /// Set by [`TransferStop::keep_attempt_connection`].
    is_attempt_connection_kept: AtomicBool,
}

/// The handle a [`TransferStop`] keeps on the connection of a running attempt.
#[derive(Debug)]
enum AttemptConnection {
    /// The socket of a remote connection.
    RemoteSocket(TcpStream),
    /// Both directions of a local connection.
    LocalConnection(ConnectionCloser),
    /// The dials of the several addresses of one server, one stop each.
    AddressDials(Vec<Arc<TransferStop>>),
}

impl AttemptConnection {
    /// End the connection in both directions: a remote socket is shut down
    /// ([`shut_down_tcp_stream`](crate::tls::shut_down_tcp_stream)), and a
    /// local connection is closed ([`ConnectionCloser::close`]).
    fn end_connection(&self) {
        match self {
            AttemptConnection::RemoteSocket(attempt_socket) => {
                crate::tls::shut_down_tcp_stream(attempt_socket);
            }
            AttemptConnection::LocalConnection(connection_closer) => connection_closer.close(),
            AttemptConnection::AddressDials(dial_stops) => {
                dial_stops.iter().for_each(|dial_stop| dial_stop.stop());
            }
        }
    }
}

impl TransferStop {
    /// Set the stop flag, then end the connection an attempt registered, as
    /// [`TransferStop::end_attempt_connection`] states, unless
    /// [`TransferStop::keep_attempt_connection`] ran.
    pub fn stop(&self) {
        let kept_connection = self.lock_attempt_connection();
        self.is_stopped.store(true, Ordering::SeqCst);
        if self.is_attempt_connection_kept.load(Ordering::SeqCst) {
            return;
        }
        if let Some(attempt_connection) = &*kept_connection {
            attempt_connection.end_connection();
        }
    }

    /// Leave the registered connection open at each [`TransferStop::stop`]
    /// that runs after this call: the attempt ends it itself, or with
    /// [`TransferStop::end_attempt_connection`]. A stop that ran before this
    /// call already ended the connection.
    pub fn keep_attempt_connection(&self) {
        let _kept_connection = self.lock_attempt_connection();
        self.is_attempt_connection_kept
            .store(true, Ordering::SeqCst);
    }

    /// End the connection an attempt registered in both directions, and
    /// leave the stop flag as it is: a read and a write that wait on it end at
    /// once. A remote connection's socket is shut down, and a local connection
    /// is closed ([`ConnectionCloser::close`]). With no connection
    /// registered, nothing happens.
    pub fn end_attempt_connection(&self) {
        if let Some(attempt_connection) = &*self.lock_attempt_connection() {
            attempt_connection.end_connection();
        }
    }

    /// The stop flag that [`TransferStop::stop`] sets.
    #[must_use]
    pub fn get_stop_flag(&self) -> &AtomicBool {
        &self.is_stopped
    }

    /// Keep `attempt_socket`, a handle on the socket of an attempt's remote
    /// connection, in place of the handle kept before. After a stop, the
    /// socket is shut down at once.
    pub fn register_attempt_socket(&self, attempt_socket: TcpStream) {
        self.register_attempt_connection(AttemptConnection::RemoteSocket(attempt_socket));
    }

    /// Keep `connection_closer`, the handle on both directions of an
    /// attempt's local connection, in place of the handle kept before. After a
    /// stop, the connection is closed at once.
    pub fn register_attempt_connection_closer(&self, connection_closer: ConnectionCloser) {
        self.register_attempt_connection(AttemptConnection::LocalConnection(connection_closer));
    }

    /// Keep `dial_stops`, the stop of each dial of one server with several
    /// addresses, in place of the handle kept before. A stop of `self` stops
    /// each of them. After a stop, each is stopped at once.
    pub(crate) fn register_attempt_address_dials(&self, dial_stops: Vec<Arc<TransferStop>>) {
        self.register_attempt_connection(AttemptConnection::AddressDials(dial_stops));
    }

    /// Keep `attempt_connection` in place of the handle kept before, and end
    /// it at once after a stop.
    fn register_attempt_connection(&self, attempt_connection: AttemptConnection) {
        let mut kept_connection = self.lock_attempt_connection();
        if self.is_stopped.load(Ordering::SeqCst) {
            attempt_connection.end_connection();
        }
        *kept_connection = Some(attempt_connection);
    }

    /// Run [`TransferStop::keep_attempt_connection`] unless a stop already
    /// ran. Returns `false` after a stop: that stop ended the connection. A
    /// stop and this call never interleave.
    pub fn keep_attempt_connection_unless_stopped(&self) -> bool {
        let _kept_connection = self.lock_attempt_connection();
        if self.is_stopped.load(Ordering::SeqCst) {
            return false;
        }
        self.is_attempt_connection_kept
            .store(true, Ordering::SeqCst);
        true
    }

    /// Undo [`TransferStop::keep_attempt_connection`]: each later
    /// [`TransferStop::stop`] ends the registered connection again, and after
    /// a stop that already ran, the connection ends now.
    pub fn clear_attempt_connection_keep(&self) {
        let kept_connection = self.lock_attempt_connection();
        self.is_attempt_connection_kept
            .store(false, Ordering::SeqCst);
        if !self.is_stopped.load(Ordering::SeqCst) {
            return;
        }
        if let Some(attempt_connection) = &*kept_connection {
            attempt_connection.end_connection();
        }
    }

    /// Drop the kept handle of the attempt that ended. The connection closes
    /// once the attempt's own handles are gone too.
    pub fn clear_attempt_connection(&self) {
        self.lock_attempt_connection().take();
    }

    /// The kept handle, locked. A poisoned lock still hands the handle back:
    /// no write to it can stop half done.
    fn lock_attempt_connection(&self) -> MutexGuard<'_, Option<AttemptConnection>> {
        self.attempt_connection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

/// Set up the halves of a transfer connection whose transfer request named
/// `link_timeout_ms`. Each side calls it once the request crosses: the caller
/// after it wrote the request, and the session after it read it.
///
/// `frame_reader` reads past every keepalive frame from here on, and reports
/// each wait for a frame to `work_progress`
/// ([`FrameReader::skip_keepalive_frames`]). With `link_timeout_ms`, the
/// writer that comes back writes a keepalive frame when it has written
/// nothing for a third of it and `work_progress` reports the side still
/// working ([`compute_heartbeat_interval`], [`FrameWriter::start_keepalive`]).
/// With `None`, `frame_writer` comes back as it was.
///
/// Example: `Some(30000)` gives a writer that writes `80 00 00 00` after each
/// 10 seconds without a frame while its reader waits or its work records
/// steps.
///
/// # Errors
/// [`IpcError::Transport`] when the keepalive thread cannot start. The
/// writer is dropped.
pub fn start_transfer_keepalives(
    frame_reader: &mut FrameReader,
    frame_writer: FrameWriter,
    link_timeout_ms: Option<u32>,
    work_progress: &WorkProgress,
) -> Result<FrameWriter, IpcError> {
    frame_reader.skip_keepalive_frames(work_progress);
    match link_timeout_ms {
        Some(link_timeout_ms) => {
            frame_writer.start_keepalive(compute_heartbeat_interval(link_timeout_ms), work_progress)
        }
        None => Ok(frame_writer),
    }
}

#[cfg(test)]
mod tests;
