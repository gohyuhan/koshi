//! The file service connection: its wire shapes and its call record
//! codec.
//!
//! A file service connection opens with
//! [`FileServiceHello`](crate::remote_wire::RemoteClientFrame::FileServiceHello)
//! and answers with
//! [`FileServiceAdmitted`](crate::remote_wire::RemoteServerFrame::FileServiceAdmitted).
//! The bytes after that answer are the stream frames of
//! [`crate::forward_stream`]. The viewer opens one call stream per call.
//!
//! A call stream carries length-prefixed records: a 4-byte big-endian
//! length and a JSON payload. The viewer writes one call record and ends
//! its write direction. The serving side writes its answer records and
//! ends its write direction. Every record holds at most
//! [`crate::file_service::MAX_FILE_SERVICE_RECORD_BYTE_COUNT`] payload
//! bytes.
//!
//! A folder listing answer is a sequence of records. `FolderEntries`
//! records carry one folder's entries, at most 1024 entries each.
//! `FolderListed` closes one folder. `ListingEnd` closes the answer.
//! Every folder in the answer is complete. A subtree answer carries the
//! requested folder whole, then whole subfolders nearest first, up to
//! the subtree entry cap in total. A listing whose requested folder
//! fails to read ends the stream there: no `FolderListed` for that
//! folder and no `ListingEnd` follow. The viewer reads that ending as a
//! failed call. A subfolder that fails to open or read is absent from
//! the answer, and the answer still ends with `ListingEnd`.
//!
//! A byte range answer is a head record, the raw bytes, and a trailer
//! record. The head names the byte count. A file that shrinks during
//! the read pads the rest of the announced count with zero bytes, then
//! the trailer follows. The trailer carries the version read after
//! the copy. It differs from the head version when the length
//! changed. A read error during the copy ends the
//! stream with no trailer.
//!
//! A path on the wire is a list of names from a root. A file version is
//! an opaque string the serving side makes and compares. The viewer
//! stores it and never reads inside it.
//!
//! A dropped link ends the connection and every call on it. The viewer
//! dials again and asks again.

use std::io::{self, Read, Write};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// How many calls of one file service connection run at once: 16. A
/// call runs from its stream open until the serving side has written its
/// whole answer. A call made over that count is refused at once by the
/// serving side.
pub const MAX_RUNNING_CALL_COUNT: u32 = 16;

/// How many entries one subtree answer holds at most: 10 000. The
/// requested folder of a listing always stands whole, whatever its
/// size. A subfolder joins an answer only when its whole listing fits
/// in what is left of this count.
pub const MAX_SUBTREE_ENTRY_COUNT: usize = 10_000;

/// A `FolderEntries` record holds at most 1024 names across both lists.
pub const MAX_FOLDER_ENTRIES_PER_RECORD: usize = 1024;

/// The most payload bytes one call record holds: 16 MiB.
pub const MAX_FILE_SERVICE_RECORD_BYTE_COUNT: u32 = 16 * 1024 * 1024;

/// The most payload bytes one call (request) record holds: 32 KiB. A
/// call holds one path. A path holds at most 4096 bytes of names, and
/// JSON escaping grows each byte to at most 6 bytes: 24 KiB, inside
/// this cap with room to spare.
pub const MAX_CALL_RECORD_BYTE_COUNT: u32 = 32 * 1024;

/// How long a folder counts as listed for the subtree rule of a listing:
/// 1 second.
pub const LAST_LISTED_PARENT_WINDOW_DURATION: Duration = Duration::from_secs(1);

/// One call a viewer makes on a file service connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileServiceCall {
    /// List the roots of the serving machine.
    ListRoots,
    /// Read the attributes of one entry.
    ReadAttributes {
        /// The entry's path: names from a root. The first name is the
        /// drive letter on a serving machine with drive roots.
        path_names: Vec<String>,
    },
    /// List one folder, with the subtree rule of
    /// [`FileServiceAnswer::FolderEntries`].
    ListFolder {
        /// The folder's path: names from a root.
        path_names: Vec<String>,
    },
    /// Read one byte range of one regular file.
    ReadRange {
        /// The file's path: names from a root.
        path_names: Vec<String>,
        /// The byte offset the range starts at.
        start_offset_byte_count: u64,
        /// How many bytes the range holds at most.
        byte_count: u64,
    },
    /// Read the contained target names of one symbolic link.
    ReadLink {
        /// The link's path: names from a root.
        path_names: Vec<String>,
    },
}

/// One answer piece of a call, as a record payload. Most calls answer
/// with one record. A folder listing answers with a sequence:
/// `FolderEntries` records, one `FolderListed` per folder, and a final
/// `ListingEnd`. A byte range answer is a head record, the raw bytes,
/// and a trailer record. A refused call is one `Refused` record in
/// place of the head or the single answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileServiceAnswer {
    /// Answers `ListRoots`.
    Roots {
        /// One name list per root. A serving machine with one root answers
        /// one empty name list.
        root_path_name_lists: Vec<Vec<String>>,
    },
    /// Answers `ReadAttributes`.
    Attributes {
        /// The entry's name as the serving machine stores it.
        entry_name: String,
        /// The entry's attributes.
        attributes: FileServiceAttributes,
    },
    /// One record of a `ListFolder` answer: at most
    /// [`MAX_FOLDER_ENTRIES_PER_RECORD`] names of one folder across
    /// both lists.
    FolderEntries {
        /// The folder the entries belong to: names from a root.
        folder_path_names: Vec<String>,
        /// The entries, in the folder's read order.
        entries: Vec<FileServiceEntry>,
        /// The names in this folder the wire cannot carry, in lossy
        /// UTF-8, in read order. Each such name stands in exactly one
        /// record of its folder.
        unrepresentable_entry_names: Vec<String>,
    },
    /// Closes one folder of a `ListFolder` answer. Every folder in the
    /// answer gets one `FolderListed` after its entries.
    FolderListed {
        /// The folder: names from a root.
        folder_path_names: Vec<String>,
        /// Whether a change watch stands on the folder.
        has_change_watch: bool,
    },
    /// Closes a `ListFolder` answer.
    ListingEnd,
    /// Opens a byte range answer. The raw bytes follow this record.
    RangeHead {
        /// The file's version before the read, as the serving side made
        /// it. The viewer compares it against the trailer's version.
        file_version: String,
        /// How many raw bytes follow this record. A read cut short by a
        /// shrinking file pads the rest of this count with zero bytes.
        byte_count: u64,
    },
    /// Closes a byte range answer, after the raw bytes.
    RangeTrailer {
        /// The file's version after the read.
        file_version: String,
    },
    /// Answers `ReadLink`.
    LinkTarget {
        /// The link target as names relative to the link's parent
        /// folder. The names may hold `..` after a target name. The
        /// viewer resolves such a name through further calls. `None`
        /// when the target names no place inside the session folder
        /// space.
        contained_link_target_names: Option<Vec<String>>,
    },
    /// Refuses the call.
    Refused {
        /// Why the serving side refused.
        refusal: FileServiceRefusal,
    },
}

/// Why the serving side refused one call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileServiceRefusal {
    /// A path name is empty, `.`, `..`, holds a separator or a NUL
    /// character, or a name the serving machine cannot hold.
    InvalidName,
    /// No entry stands at the path under the stored names.
    NotFound,
    /// The path names no folder where a folder is required.
    NotFolder,
    /// The path names no regular file where a regular file is required.
    NotRegularFile,
    /// The path names no symbolic link where a link is required.
    NotLink,
    /// The entry at the path changed identity after it was looked at.
    Changed,
    /// The serving account may not do the call.
    PermissionDenied,
    /// The serving machine's file system failed the call for a reason no
    /// other variant names.
    IoError {
        /// The OS error kind and text. Never a resolved path.
        error_detail: String,
    },
}

/// What kind of entry one path names, by looking at the entry itself.
/// A link names itself, never its target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileEntryKind {
    /// A regular file.
    RegularFile,
    /// A folder.
    Directory,
    /// A symbolic link.
    SymbolicLink,
    /// A socket.
    Socket,
    /// A FIFO.
    Fifo,
    /// A block or character device.
    Device,
    /// Any other kind.
    Other,
}

/// The attributes one entry carries in an answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileServiceAttributes {
    /// The entry's kind.
    pub entry_kind: FileEntryKind,
    /// The entry's length in bytes, as the serving machine stores it for
    /// the entry itself. A symbolic link carries its own length, never
    /// its target's. Zero for a socket, a FIFO, a device and every other
    /// kind.
    pub file_length_bytes: u64,
    /// The entry's version, as the serving side made it. The viewer
    /// stores it and compares it for equality only.
    pub file_version: String,
    /// The entry's permission bits. A socket, a FIFO and a device carry
    /// no read or write bit.
    pub unix_mode: u32,
    /// The entry's modified time as nanoseconds since the Unix epoch.
    /// A time before the epoch reads as zero.
    pub modified_time_unix_ns: u64,
}

/// One entry of a folder listing: its stored name and its attributes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileServiceEntry {
    /// The entry's name as the serving machine stores it.
    pub entry_name: String,
    /// The entry's attributes.
    pub attributes: FileServiceAttributes,
}

/// Write one file service record to `writer`: a 4-byte big-endian
/// length and the JSON payload of `record`.
///
/// # Errors
/// `InvalidData` when the encoded record holds more than
/// [`MAX_FILE_SERVICE_RECORD_BYTE_COUNT`] bytes. The write error of
/// `writer` otherwise. Nothing is written on the `InvalidData` error.
pub fn write_file_service_record(
    writer: &mut impl Write,
    record: &impl Serialize,
) -> io::Result<()> {
    let payload_bytes = serde_json::to_vec(record)
        .map_err(|encode_error| io::Error::new(io::ErrorKind::InvalidData, encode_error))?;
    if payload_bytes.len() > MAX_FILE_SERVICE_RECORD_BYTE_COUNT as usize {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the record payload is past the record cap",
        ));
    }
    writer.write_all(&(payload_bytes.len() as u32).to_be_bytes())?;
    writer.write_all(&payload_bytes)
}

/// Read one file service record from `reader` and decode its payload.
///
/// # Errors
/// `UnexpectedEof` when the input ends inside the length or the payload.
/// `InvalidData` when the length is past
/// [`MAX_FILE_SERVICE_RECORD_BYTE_COUNT`] or the payload does not decode
/// as `Record`. A length past the cap is refused before any buffer grows.
pub fn read_file_service_record<Record: serde::de::DeserializeOwned>(
    reader: &mut impl Read,
) -> io::Result<Record> {
    read_file_service_record_with_cap(reader, MAX_FILE_SERVICE_RECORD_BYTE_COUNT)
}

/// Read one file service record with a payload cap of
/// `maximum_payload_byte_count` bytes.
///
/// # Errors
/// `UnexpectedEof` when the input ends inside the length or the payload.
/// `InvalidData` when the length is past the cap or the payload does
/// not decode as `Record`. A length past the cap is refused before any
/// buffer grows.
pub fn read_file_service_record_with_cap<Record: serde::de::DeserializeOwned>(
    reader: &mut impl Read,
    maximum_payload_byte_count: u32,
) -> io::Result<Record> {
    let mut length_bytes = [0u8; 4];
    reader.read_exact(&mut length_bytes)?;
    let payload_byte_count = u32::from_be_bytes(length_bytes);
    if payload_byte_count > maximum_payload_byte_count {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the record length is past the record cap",
        ));
    }
    let mut payload_bytes = vec![0u8; payload_byte_count as usize];
    reader.read_exact(&mut payload_bytes)?;
    serde_json::from_slice(&payload_bytes)
        .map_err(|decode_error| io::Error::new(io::ErrorKind::InvalidData, decode_error))
}

/// Whether `path_names` is a usable path: no name is empty, `.` or `..`,
/// and no name holds `/`, `\` or a NUL character. With drive roots, the
/// first name is one drive letter and the rest follow the name rules of
/// a drive machine.
///
/// Returns the drive letter, uppercase, where drive roots apply. `None`
/// on a one-root machine.
///
/// # Errors
/// [`FileServiceRefusal::InvalidName`] on the first name that breaks a
/// rule.
pub fn validate_path_names(
    path_names: &[String],
    has_drive_roots: bool,
) -> Result<Option<char>, FileServiceRefusal> {
    let names_to_validate = if has_drive_roots {
        let Some(first_name) = path_names.first() else {
            return Err(FileServiceRefusal::InvalidName);
        };
        let mut first_name_chars = first_name.chars();
        let drive_letter = match first_name_chars.next() {
            Some(letter) if letter.is_ascii_alphabetic() => letter.to_ascii_uppercase(),
            _ => return Err(FileServiceRefusal::InvalidName),
        };
        if first_name_chars.next().is_some() {
            return Err(FileServiceRefusal::InvalidName);
        }
        return validate_remaining_path_names(&path_names[1..], true).map(|()| Some(drive_letter));
    } else {
        path_names
    };
    validate_remaining_path_names(names_to_validate, false).map(|()| None)
}

/// Whether each name in `path_names` breaks no name rule.
fn validate_remaining_path_names(
    path_names: &[String],
    has_drive_roots: bool,
) -> Result<(), FileServiceRefusal> {
    for path_name in path_names {
        validate_one_path_name(path_name, has_drive_roots)?;
    }
    Ok(())
}

/// Whether one name breaks the name rules of its machine kind.
fn validate_one_path_name(
    path_name: &str,
    has_drive_roots: bool,
) -> Result<(), FileServiceRefusal> {
    if path_name.is_empty()
        || path_name == "."
        || path_name == ".."
        || path_name.contains('/')
        || path_name.contains('\\')
        || path_name.contains('\0')
    {
        return Err(FileServiceRefusal::InvalidName);
    }
    if has_drive_roots {
        let has_windows_forbidden_character = path_name.chars().any(|name_character| {
            matches!(name_character, '<' | '>' | ':' | '"' | '|' | '?' | '*')
        });
        let ends_with_dot_or_space = path_name.ends_with('.') || path_name.ends_with(' ');
        let name_stem = path_name.split('.').next().unwrap_or(path_name);
        let is_reserved_device_name = [
            "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
            "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
        ]
        .iter()
        .any(|reserved_name| reserved_name.eq_ignore_ascii_case(name_stem));
        if has_windows_forbidden_character || ends_with_dot_or_space || is_reserved_device_name {
            return Err(FileServiceRefusal::InvalidName);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
