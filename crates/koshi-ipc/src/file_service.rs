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
//! the copy, and how many of the raw bytes came from the file. The version
//! differs from the head version when the length changed. A read error during
//! the copy ends the stream with no trailer.
//!
//! A path on the wire is a list of names from a root. A file version is
//! an opaque string the serving side makes and compares. The viewer
//! stores it and never reads inside it.
//!
//! A dropped link ends the connection and every call on it. The viewer
//! dials again and asks again.
//!
//! A call travels in the frame that opens its stream
//! (`OpenCallStream`), so the serving side holds the whole call when the
//! stream opens. A `WriteSessionFile` call's stream carries raw bytes, one
//! range after another, in range order. The viewer refuses a call whose
//! record form is longer than 32 KiB before it opens a stream.
//!
//! A watch stream opens with `OpenWatchStream`, carries
//! [`FileServiceWatchRecord`](crate::file_service::FileServiceWatchRecord) records from the serving side only,
//! and ends with the connection. While the watch stream stands, a folder
//! gets a watch from its listing, and from a `ReadAttributes` of an entry in
//! it. The watch stands before the serving side reads the folder, so an
//! `EntryChanged` record for the folder can arrive before the `FolderListed`
//! or `Attributes` record that names its watch number.

use std::io::{self, Read, Write};
use std::path::{Component, Path};
use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize};

/// How many calls of one file service connection run at once: 16. A
/// call runs from its stream open until the serving side has written its
/// whole answer. A call made over that count is refused at once by the
/// serving side.
pub const MAX_RUNNING_CALL_COUNT: u32 = 16;

/// How many entries the collected subfolders of one listing answer
/// hold at most: 10 000. Entries of the requested folder count against
/// this number, but the requested folder always stands whole. A
/// subfolder joins an answer only when its whole listing fits in what
/// is left of this count. The serving side also stops adding subfolders
/// after a fixed time.
pub const MAX_SUBFOLDER_ENTRY_COUNT: usize = 10_000;

/// A `FolderEntries` record holds at most 1024 entry names across both
/// lists.
pub const MAX_LISTED_NAME_COUNT_PER_RECORD: usize = 1024;

/// The most payload bytes one call record holds: 16 MiB.
pub const MAX_FILE_SERVICE_RECORD_BYTE_COUNT: u32 = 16 * 1024 * 1024;

/// The most payload bytes one call (request) record holds: 32 KiB.
pub const MAX_CALL_RECORD_BYTE_COUNT: u32 = 32 * 1024;

/// The most bytes one entry name holds in UTF-8: 1024.
pub const MAX_ENTRY_NAME_BYTE_COUNT: usize = 1024;

/// The most bytes the names of one path hold together in UTF-8: the size of
/// one call record. No call can carry a longer path.
pub const MAX_PATH_NAMES_BYTE_COUNT: usize = MAX_CALL_RECORD_BYTE_COUNT as usize;

/// The most bytes one file version or one entry identity key holds: 1024. A
/// record of the serving side with a longer one does not decode.
pub const MAX_VERSION_TEXT_BYTE_COUNT: usize = 1024;

/// How long a folder counts as listed for the subtree rule of a listing:
/// 1 second.
pub const LAST_LISTED_PARENT_WINDOW_DURATION: Duration = Duration::from_secs(1);

/// The most bytes that one file of a `ReadSmallFiles` call gives: 256 KiB.
pub const MAX_SMALL_FILE_BYTE_COUNT: u64 = 256 * 1024;

/// The files that one `ReadSmallFiles` call reads in one folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmallFilesOfFolder {
    /// The folder's path: names from a root.
    pub folder_path_names: Vec<String>,
    /// The names of the files.
    pub file_names: Vec<String>,
}

/// The id of one create of an entry: 16 random bytes that the viewer picks
/// once per create.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct CreateRequestId(pub [u8; 16]);

impl CreateRequestId {
    /// A new id of 16 random bytes.
    ///
    /// # Errors
    /// The error of the system random source.
    pub fn generate() -> Result<CreateRequestId, getrandom::Error> {
        let mut random_bytes = [0; 16];
        getrandom::fill(&mut random_bytes)?;
        Ok(CreateRequestId(random_bytes))
    }
}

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
        /// The most entries the folder may hold. A folder with more
        /// answers [`FileServiceRefusal::TooManyEntries`]. `None` lists a
        /// folder of every size.
        maximum_entry_count: Option<u64>,
        /// Whether the answer carries the subfolders too, when the folder's
        /// parent was not listed inside
        /// [`LAST_LISTED_PARENT_WINDOW_DURATION`].
        should_include_subfolders: bool,
    },
    /// Read the first [`MAX_SMALL_FILE_BYTE_COUNT`] bytes of each named regular
    /// file, in the order of the call. Each file gets the whole answer of one
    /// `ReadRange` call, a refusal included. The stream ends after the answer of
    /// the last file.
    ReadSmallFiles {
        /// The files, by folder.
        folders: Vec<SmallFilesOfFolder>,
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
    /// Write one regular file in place. The raw bytes of each range
    /// follow this record on the same call stream, in range order.
    /// The save keeps the file identity, its hard links and its access
    /// rules. Other readers can see the file part-written during the
    /// save. A router stop during the commit leaves a part-written
    /// file, and the next router start puts the old bytes back. Every
    /// refusal and every stream end before the commit leaves the old
    /// bytes.
    WriteSessionFile {
        /// The file's path: names from a root.
        path_names: Vec<String>,
        /// The version the viewer read before the write.
        base_version: String,
        /// The file length after the write, in bytes.
        file_length_bytes: u64,
        /// The byte ranges the viewer sends. Each range follows
        /// the record in order.
        written_ranges: Vec<WrittenRange>,
        /// The times the file gets after its bytes. A time that the serving
        /// account may not set stays as the write left it, and the bytes are
        /// saved.
        entry_times: EntryTimes,
    },
    /// Create one empty regular file. A call whose `create_request_id` the
    /// serving machine recorded for a create of this path
    /// ([`FindCreatedFile`](Self::FindCreatedFile)) answers the attributes of
    /// the recorded file while that file stands unchanged.
    CreateFile {
        /// The file's path: names from a root.
        path_names: Vec<String>,
        /// The permission bits the caller asks for.
        unix_mode: u32,
        /// The id of the create, the same in each call that asks again
        /// after a call that got no answer.
        create_request_id: CreateRequestId,
    },
    /// Create one folder. A call whose `create_request_id` the serving
    /// machine recorded for a create of this path answers the recorded folder
    /// while it stands.
    CreateFolder {
        /// The folder's path: names from a root.
        path_names: Vec<String>,
        /// The permission bits the caller asks for.
        unix_mode: u32,
        /// The id of the create, as in [`CreateFile`](Self::CreateFile).
        create_request_id: CreateRequestId,
    },
    /// Give the attributes of the entry that a create call with
    /// `create_request_id` made at `path_names`, when the serving machine
    /// recorded that create and the entry stands there: the same entry, and
    /// for a file or a link the same version. Any other case answers
    /// `NotFound`.
    FindCreatedFile {
        /// The entry's path: names from a root.
        path_names: Vec<String>,
        /// The id that the create call carried.
        create_request_id: CreateRequestId,
    },
    /// Set the permission bits, the times, or both of one entry. A link is
    /// changed itself, never its target.
    ///
    /// A mode applies to a regular file or a folder. A set-user-id,
    /// set-group-id or sticky bit stays when `unix_mode` holds it, and a call
    /// that adds one is refused. A Windows serving machine makes a file
    /// read-only when `unix_mode` holds no write bit, and changes nothing else.
    ///
    /// The mode is set before the times. A call that fails at the times keeps
    /// the mode.
    SetAttributes {
        /// The entry's path: names from a root.
        path_names: Vec<String>,
        /// A version that the viewer read of the entry to change. Another entry
        /// at the path answers `Changed`. A later version of the same entry is
        /// changed. `None` changes the entry that stands there.
        known_version: Option<String>,
        /// The permission bits the caller asks for. `None` leaves the mode.
        unix_mode: Option<u32>,
        /// The times the caller asks for.
        entry_times: EntryTimes,
    },
    /// Create one symbolic link. A call whose `create_request_id` the
    /// serving machine recorded for a create of this path answers the
    /// recorded link while it stands unchanged.
    CreateLink {
        /// The link's path: names from a root.
        path_names: Vec<String>,
        /// What the link points at.
        link_target: CreatedLinkTarget,
        /// The id of the create, as in [`CreateFile`](Self::CreateFile).
        create_request_id: CreateRequestId,
    },
    /// Delete one entry: a file or a link that still stands at
    /// `deleted_version`, or an empty folder.
    Delete {
        /// The entry's path: names from a root.
        path_names: Vec<String>,
        /// The version the viewer read before the delete. `None` deletes an
        /// empty folder at any version, and refuses every other entry with
        /// `NotFolder`.
        deleted_version: Option<String>,
    },
    /// Rename one entry. `replaced_version` is `None` for no replace.
    ///
    /// If the file system holds no rename that refuses a standing
    /// destination, a no-replace rename of a file makes a hard link at
    /// the destination name, then removes the source name. A folder is
    /// renamed after a look finds no entry at the destination name: an
    /// empty folder that another program makes there in between is
    /// replaced.
    Rename {
        /// The entry's path: names from a root.
        from_path_names: Vec<String>,
        /// The new path: names from a root.
        to_path_names: Vec<String>,
        /// The version of the entry at the destination, when the
        /// rename replaces it. `None` refuses a standing destination.
        replaced_version: Option<String>,
        /// The identity key of the entry to rename. Another entry at the path
        /// answers `Changed`. `None` renames the entry that stands there.
        source_identity_key: Option<String>,
    },
}

/// One time that a call gives an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EntryTime {
    /// The time of the serving machine when it runs the call.
    Now,
    /// Nanoseconds since the Unix epoch, negative before it. The file system
    /// rounds it to a time it can hold.
    UnixNanoseconds(i64),
}

/// The times that a call sets. `None` leaves that time as it is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryTimes {
    /// The access time.
    pub accessed_time: Option<EntryTime>,
    /// The modification time.
    pub modified_time: Option<EntryTime>,
}

impl EntryTimes {
    /// Whether the call sets no time.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.accessed_time.is_none() && self.modified_time.is_none()
    }

    /// Take each time that `later_times` sets.
    pub fn apply_later_times(&mut self, later_times: EntryTimes) {
        self.accessed_time = later_times.accessed_time.or(self.accessed_time);
        self.modified_time = later_times.modified_time.or(self.modified_time);
    }
}

/// One byte range of a `WriteSessionFile` call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WrittenRange {
    /// The byte offset the range starts at.
    pub start_offset_byte_count: u64,
    /// How many bytes the range holds.
    pub byte_count: u64,
}

/// What a created symbolic link points at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CreatedLinkTarget {
    /// Names relative to the link's parent folder. A name may be `..`.
    Relative {
        /// The relative target names.
        target_names: Vec<String>,
    },
    /// Names from a root of the session machine. The first name is
    /// the drive letter on a drive machine.
    SessionMachinePath {
        /// The target path: names from a root.
        path_names: Vec<String>,
    },
}

/// One answer record of a call stream, with its place among the answer records
/// of its connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NumberedAnswer {
    /// How many answer records the connection made, this one included. The
    /// serving side takes the number after the work that the answer tells of.
    pub answer_number: u64,
    /// The answer.
    pub answer: FileServiceAnswer,
}

/// One answer piece of a call, as a record payload. Most calls answer
/// with one record. A folder listing answers with a sequence:
/// `FolderEntries` records, one `FolderListed` per folder, and a final
/// `ListingEnd`. A byte range answer is a head record, the raw bytes,
/// and a trailer record. A refused call is one `Refused` record in
/// place of the head or the single answer. A byte range answer whose file
/// does not read to its end has a `Refused` record in place of the trailer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileServiceAnswer {
    /// Answers `ListRoots`.
    Roots {
        /// One name list per root. A serving machine with one root answers
        /// one empty name list.
        root_path_name_lists: Vec<Vec<String>>,
    },
    /// Answers `ReadAttributes` and `FindCreatedFile`. It also answers
    /// CreateFile, CreateLink and Rename with the entry after the change.
    Attributes {
        /// The entry's name as the serving machine stores it.
        entry_name: String,
        /// The entry's attributes.
        attributes: FileServiceAttributes,
        /// The folder that holds the entry. A root is its own folder. `None`
        /// in the answer to every call but `ReadAttributes`.
        parent_folder: Option<Box<FolderWatchState>>,
    },
    /// Answers `ReadAttributes` when the folder of the path stands and holds
    /// no entry under the stored name.
    EntryAbsent {
        /// The folder that holds no such entry.
        parent_folder: FolderWatchState,
    },
    /// One record of a `ListFolder` answer: at most
    /// [`MAX_LISTED_NAME_COUNT_PER_RECORD`] names of one folder across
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
        /// The folder itself.
        folder: FolderWatchState,
    },
    /// Closes a `ListFolder` answer.
    ListingEnd,
    /// Opens a byte range answer. The raw bytes follow this record.
    RangeHead {
        /// The file's version before the read, as the serving side made
        /// it. The viewer compares it against the trailer's version.
        #[serde(deserialize_with = "deserialize_version_text")]
        file_version: String,
        /// How many raw bytes follow this record. A read cut short by a
        /// shrinking file or by a read error pads the rest of this count with
        /// zero bytes.
        byte_count: u64,
    },
    /// Closes a byte range answer, after the raw bytes.
    RangeTrailer {
        /// The file's version after the read.
        #[serde(deserialize_with = "deserialize_version_text")]
        file_version: String,
        /// How many of the raw bytes the file held. The bytes after them are
        /// padding.
        file_byte_count: u64,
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
    /// Answers `CreateFolder`.
    FolderCreated {
        /// The new folder. It has a change watch only when no name stood in it
        /// after the watch began.
        folder: FolderWatchState,
    },
    /// Answers `SetAttributes`.
    AttributesSet {
        /// The entry's attributes after the call.
        attributes: FileServiceAttributes,
        /// The entry's version before the call. `None` when another program
        /// changed the length or the modified time during the call.
        #[serde(default, deserialize_with = "deserialize_optional_version_text")]
        replaced_version: Option<String>,
    },
    /// Answers `WriteSessionFile`.
    Saved {
        /// The file's attributes after the write.
        attributes: FileServiceAttributes,
    },
    /// Answers `WriteSessionFile` when the write failed after it changed the
    /// file's version. The file holds the bytes and the mode it had before
    /// the call.
    SaveUndone {
        /// Why the write failed.
        refusal: FileServiceRefusal,
        /// The file's attributes after the call.
        restored_attributes: FileServiceAttributes,
    },
    /// Answers `Delete`.
    Deleted,
    /// Refuses the call.
    Refused {
        /// Why the serving side refused.
        refusal: FileServiceRefusal,
    },
}

/// One folder that an answer about its entries names. The serving side
/// installs the change watch first, then reads the folder's own attributes,
/// then reads the entries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderWatchState {
    /// The folder's own attributes.
    pub folder_attributes: FileServiceAttributes,
    /// The number of the change watch on the folder for this
    /// connection. `None` when no watch stands, no watch
    /// stream stands, the limit leaves no place, or the file
    /// system is not trusted.
    pub change_watch_number: Option<u64>,
}

/// Why the serving side refused one call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileServiceRefusal {
    /// A path name is empty, `.`, `..`, holds a separator or a NUL
    /// character, or a name the serving machine cannot hold. A name
    /// longer than the machine holds is invalid.
    InvalidName,
    /// No entry stands at the path under the stored names. The
    /// write or delete target is missing.
    NotFound,
    /// The path names no folder where a folder is required.
    NotFolder,
    /// The folder holds more entries than `maximum_entry_count` of the
    /// `ListFolder` call.
    TooManyEntries,
    /// The path names no regular file where a regular file is required.
    NotRegularFile,
    /// The path names no symbolic link where a link is required.
    NotLink,
    /// The entry at the path changed identity after it was looked at.
    /// The current version is not the call's base, deleted or
    /// replaced version.
    Changed,
    /// An entry stands where the call creates one.
    Exists,
    /// A folder to delete or to replace holds entries.
    NotEmpty,
    /// The source and the destination stand on different devices.
    CrossDevice,
    /// The file system cannot do the `Rename`. Either it holds no rename
    /// that refuses a standing destination and refuses the hard link the
    /// rename falls back to, or the source name still holds the entry
    /// after the rename. The source name stays after a rename that changes
    /// only the case on FAT32 or exFAT under Windows, such as `readme.md`
    /// to `README.md`, and after a rename onto another hard link of the
    /// same file.
    RenameUnsupportedByFileSystem,
    /// The entry cannot be written.
    NotWritable {
        /// Why the entry cannot be written.
        reason: NotWritableReason,
    },
    /// The written ranges break the range rule of
    /// [`validate_written_ranges`].
    InvalidWrittenRanges,
    /// A relative link target climbs above the root.
    LinkTargetNotContained,
    /// The serving account may not do the call.
    PermissionDenied,
    /// The serving machine's file system failed the call for a reason no
    /// other variant names.
    IoError {
        /// The OS error kind and text. Never a resolved path.
        error_detail: String,
    },
}

/// Why an entry cannot be written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum NotWritableReason {
    /// The account holds no write access to the entry.
    NoWriteAccess,
    /// The entry stands on a read-only file system.
    ReadOnlyFileSystem,
    /// The volume holds no free space for the write.
    NoSpace,
    /// Another program holds the entry open against the write.
    HeldOpenByAnotherProgram,
    /// The router holds an unfinished restore of an earlier save to
    /// this entry.
    RestorePending,
}

/// One record of a watch stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileServiceWatchRecord {
    /// One entry of a watched folder changed.
    EntryChanged {
        /// The watch number from the listing.
        watch_number: u64,
        /// The watched folder: names from a root.
        folder_path_names: Vec<String>,
        /// The changed entry's stored name.
        entry_name: String,
        /// What changed.
        change_kind: EntryChangeKind,
        /// The entry's attributes. `None` when the entry does not
        /// stand or cannot be read at the moment the router reads it.
        attributes: Option<FileServiceAttributes>,
        /// The watched folder's own attributes, read before the entry's.
        /// `None` when the folder cannot be read at that moment.
        folder_attributes: Option<FileServiceAttributes>,
        /// The `answer_number` of the connection's last answer record before
        /// the router read the entry. An answer with a higher number can be
        /// newer than `attributes`.
        last_answer_number: u64,
    },
    /// The attributes of a watched folder itself changed.
    FolderChanged {
        /// The watch number from the listing.
        watch_number: u64,
        /// The watched folder: names from a root.
        folder_path_names: Vec<String>,
        /// The folder's own attributes. `None` when the folder cannot be
        /// read at the moment the router reads it.
        folder_attributes: Option<FileServiceAttributes>,
        /// The `answer_number` of the connection's last answer record before
        /// the router read the folder. An answer with a higher number can be
        /// newer than `folder_attributes`.
        last_answer_number: u64,
    },
    /// The watch on one folder ended.
    WatchEnded {
        /// The watch number from the listing.
        watch_number: u64,
        /// The watched folder: names from a root.
        folder_path_names: Vec<String>,
    },
    /// Every watch of this connection ended with changes lost: the
    /// connection's change queue overflowed, or the router's system
    /// watcher reported an error or a rescan.
    WatchesLost,
}

impl FileServiceWatchRecord {
    /// This record with names that a viewer can use. A changed entry whose own
    /// name breaks a name rule gives [`Self::FolderChanged`]. `None` for a
    /// folder path that breaks a rule of [`validate_path_names`].
    pub fn into_valid_record(self) -> Option<Self> {
        let folder_path_names = match &self {
            Self::EntryChanged {
                folder_path_names, ..
            }
            | Self::FolderChanged {
                folder_path_names, ..
            }
            | Self::WatchEnded {
                folder_path_names, ..
            } => folder_path_names,
            Self::WatchesLost => return Some(self),
        };
        validate_path_names(folder_path_names, false).ok()?;
        match self {
            Self::EntryChanged {
                watch_number,
                folder_path_names,
                entry_name,
                folder_attributes,
                last_answer_number,
                ..
            } if validate_one_path_name(&entry_name, false).is_err() => Some(Self::FolderChanged {
                watch_number,
                folder_path_names,
                folder_attributes,
                last_answer_number,
            }),
            valid_record => Some(valid_record),
        }
    }
}

/// What changed about one entry of a watched folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EntryChangeKind {
    /// The entry was created.
    Created,
    /// The entry's bytes changed.
    ContentChanged,
    /// The entry's attributes changed.
    AttributesChanged,
    /// The entry was removed.
    Removed,
    /// The entry was renamed.
    Renamed,
}

/// Which kind of stream a call stream handler serves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileServiceStreamKind {
    /// A call stream, with the call that its open frame carried.
    Call {
        /// The call the stream serves.
        call: FileServiceCall,
    },
    /// The watch stream of the connection.
    Watch,
}

/// Check the written ranges of one write, and total their bytes.
///
/// # Errors
/// [`FileServiceRefusal::InvalidWrittenRanges`] for a byte count of
/// zero, a start below the previous range's end, an end past
/// `file_length_bytes`, or an end past `u64`.
pub fn validate_written_ranges(
    written_ranges: &[WrittenRange],
    file_length_bytes: u64,
) -> Result<u64, FileServiceRefusal> {
    let mut total_byte_count: u64 = 0;
    let mut previous_end_offset_byte_count: u64 = 0;
    for written_range in written_ranges {
        if written_range.byte_count == 0 {
            return Err(FileServiceRefusal::InvalidWrittenRanges);
        }
        if written_range.start_offset_byte_count < previous_end_offset_byte_count {
            return Err(FileServiceRefusal::InvalidWrittenRanges);
        }
        let Some(range_end_offset_byte_count) = written_range
            .start_offset_byte_count
            .checked_add(written_range.byte_count)
        else {
            return Err(FileServiceRefusal::InvalidWrittenRanges);
        };
        if range_end_offset_byte_count > file_length_bytes {
            return Err(FileServiceRefusal::InvalidWrittenRanges);
        }
        total_byte_count += written_range.byte_count;
        previous_end_offset_byte_count = range_end_offset_byte_count;
    }
    Ok(total_byte_count)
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
    #[serde(deserialize_with = "deserialize_version_text")]
    pub file_version: String,
    /// The entry's identity, as the serving side made it. The value
    /// stays the same while the entry stays the same entry, across
    /// rename and content changes. The viewer compares it for
    /// equality only.
    #[serde(deserialize_with = "deserialize_version_text")]
    pub entry_identity_key: String,
    /// The entry's permission bits. The owner bits say what the serving
    /// account may do with the entry: a file of another account that it can
    /// read but not write carries `0o444` for a mode of `0o644`. A Windows
    /// machine answers that access in the group and other bits too. A socket,
    /// a FIFO and a device carry no read or write bit.
    pub unix_mode: u32,
    /// The entry's modified time as nanoseconds since the Unix epoch, negative
    /// before it. A time that `i64` cannot hold reads as the nearest one it
    /// can: the years 1677 to 2262.
    pub modified_time_unix_ns: i64,
}

/// One entry of a folder listing: its stored name and its attributes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileServiceEntry {
    /// The entry's name as the serving machine stores it.
    pub entry_name: String,
    /// The entry's attributes.
    pub attributes: FileServiceAttributes,
}

/// Read a file version or an entry identity key. A text of more than
/// [`MAX_VERSION_TEXT_BYTE_COUNT`] bytes is an error.
fn deserialize_version_text<'de, TextDeserializer: Deserializer<'de>>(
    text_deserializer: TextDeserializer,
) -> Result<String, TextDeserializer::Error> {
    let version_text = String::deserialize(text_deserializer)?;
    if version_text.len() > MAX_VERSION_TEXT_BYTE_COUNT {
        return Err(serde::de::Error::custom("a version text is too long"));
    }
    Ok(version_text)
}

/// [`deserialize_version_text`] for a version that can be absent.
fn deserialize_optional_version_text<'de, TextDeserializer: Deserializer<'de>>(
    text_deserializer: TextDeserializer,
) -> Result<Option<String>, TextDeserializer::Error> {
    #[derive(Deserialize)]
    struct VersionText(#[serde(deserialize_with = "deserialize_version_text")] String);

    let version_text = Option::<VersionText>::deserialize(text_deserializer)?;
    Ok(version_text.map(|VersionText(version_text)| version_text))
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

/// The root-relative path components of `path`.
///
/// A Windows drive prefix becomes its upper-case drive letter.
///
/// # Errors
/// The target's text when a path component is not valid UTF-8, or when a
/// Windows path has a prefix other than a drive name.
pub fn build_path_names(path: &Path) -> Result<Vec<String>, String> {
    let mut path_names: Vec<String> = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix_component) => {
                let prefix_text = prefix_component.as_os_str().to_string_lossy();
                let drive_text = prefix_text.strip_prefix("\\\\?\\").unwrap_or(&prefix_text);
                let mut drive_text_characters = drive_text.chars();
                let drive_name = match (drive_text_characters.next(), drive_text_characters.next())
                {
                    (Some(drive_letter), Some(':')) if drive_text_characters.next().is_none() => {
                        drive_letter.to_ascii_uppercase().to_string()
                    }
                    _ => return Err(format!("{} has an unsupported path prefix", path.display())),
                };
                path_names.push(drive_name);
            }
            Component::RootDir | Component::CurDir => {}
            Component::ParentDir => {
                if !path_names.is_empty() {
                    path_names.pop();
                }
            }
            Component::Normal(name) => {
                let Some(name_text) = name.to_str() else {
                    return Err(format!("{} is not valid UTF-8", path.display()));
                };
                path_names.push(name_text.to_string());
            }
        }
    }
    Ok(path_names)
}

/// Whether `path_names` is a usable path: no name is empty, `.` or `..`,
/// no name holds `/`, `\` or a NUL character, no name is longer than
/// [`MAX_ENTRY_NAME_BYTE_COUNT`], and the names together are not longer than
/// [`MAX_PATH_NAMES_BYTE_COUNT`]. With drive roots, the first name is one
/// drive letter and the rest follow the name rules of a drive machine.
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
    let path_byte_count: usize = path_names.iter().map(String::len).sum();
    if path_byte_count > MAX_PATH_NAMES_BYTE_COUNT {
        return Err(FileServiceRefusal::InvalidName);
    }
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
///
/// # Errors
/// [`FileServiceRefusal::InvalidName`] when it does.
pub fn validate_one_path_name(
    path_name: &str,
    has_drive_roots: bool,
) -> Result<(), FileServiceRefusal> {
    if path_name.is_empty()
        || path_name.len() > MAX_ENTRY_NAME_BYTE_COUNT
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
        let has_trailing_dot_or_space = path_name.ends_with('.') || path_name.ends_with(' ');
        let name_stem = path_name.split('.').next().unwrap_or(path_name);
        let is_reserved_device_name = [
            "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
            "COM8", "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
        ]
        .iter()
        .any(|reserved_name| reserved_name.eq_ignore_ascii_case(name_stem));
        if has_windows_forbidden_character || has_trailing_dot_or_space || is_reserved_device_name {
            return Err(FileServiceRefusal::InvalidName);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
