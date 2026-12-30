//! The attributes of macOS entries, with what the host account may do with
//! each one.
//!
//! One listing reads many entries per `getattrlistbulk` call. One name is read
//! with `getattrlistat`, and one open entry with `fgetattrlist`. The three calls
//! ask for the same attributes, and one parser reads their answers.
//!
//! `setattrlistat` and `fsetattrlist` set the times of an entry together with
//! its birth time. The system gives an entry an earlier birth time when another
//! call sets a modification time that is earlier than its birth time.

use std::fs::File;
use std::io;
use std::os::fd::AsRawFd;
use std::time::SystemTime;

use koshi_ipc::file_service::{EntryTime, EntryTimes};

use super::write::build_time_spec;
use super::{birth_time_from_seconds_and_nanoseconds, UnixEntryStat, OWNER_ACCESS_BITS};
use crate::session_folder::write_log::compute_unix_nanoseconds;

#[cfg(test)]
mod tests;

/// The size of the buffer that one `getattrlistbulk` call fills.
const FOLDER_ATTRIBUTES_BYTE_COUNT: usize = 128 * 1024;

/// The size of the buffer for the attributes of one entry.
const ENTRY_ATTRIBUTES_BYTE_COUNT: usize = 256;

/// The attribute that holds the error of one entry of a listing.
/// `ATTR_CMN_ERROR` in `sys/attr.h`.
const ENTRY_ERROR_ATTRIBUTE: libc::attrgroup_t = 0x2000_0000;

/// The flag of a folder whose name opens a folder of another volume.
/// `SF_FIRMLINK` in `sys/stat.h`.
const FIRMLINK_FLAG: u32 = 0x0080_0000;

/// The object types of `sys/vnode.h`, each with its file type bits.
const FILE_TYPE_BITS_BY_OBJECT_TYPE: [(u32, libc::mode_t); 7] = [
    (1, libc::S_IFREG),
    (2, libc::S_IFDIR),
    (3, libc::S_IFBLK),
    (4, libc::S_IFCHR),
    (5, libc::S_IFLNK),
    (6, libc::S_IFSOCK),
    (7, libc::S_IFIFO),
];

/// The attribute list of one call. `additional_common_attributes` joins the
/// attributes that every call reads.
fn build_attribute_list(additional_common_attributes: libc::attrgroup_t) -> libc::attrlist {
    libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_RETURNED_ATTRS
            | libc::ATTR_CMN_DEVID
            | libc::ATTR_CMN_OBJTYPE
            | libc::ATTR_CMN_CRTIME
            | libc::ATTR_CMN_MODTIME
            | libc::ATTR_CMN_CHGTIME
            | libc::ATTR_CMN_OWNERID
            | libc::ATTR_CMN_ACCESSMASK
            | libc::ATTR_CMN_FLAGS
            | libc::ATTR_CMN_USERACCESS
            | libc::ATTR_CMN_FILEID
            | additional_common_attributes,
        volattr: 0,
        dirattr: libc::ATTR_DIR_MOUNTSTATUS | libc::ATTR_DIR_DATALENGTH,
        fileattr: libc::ATTR_FILE_DATALENGTH,
        forkattr: 0,
    }
}

/// Stat the entry that `entry_name_pointer` names in the open folder, without
/// following a link.
///
/// # Errors
/// The failed `getattrlistat` call.
pub(super) fn stat_named_entry(
    folder_descriptor: libc::c_int,
    entry_name_pointer: *const libc::c_char,
) -> io::Result<UnixEntryStat> {
    let mut attribute_list = build_attribute_list(0);
    let mut attribute_bytes = [0u8; ENTRY_ATTRIBUTES_BYTE_COUNT];
    // SAFETY: the folder is open, the name ends at a NUL, and both blocks are
    // writable storage of the sizes given.
    let read_result = unsafe {
        libc::getattrlistat(
            folder_descriptor,
            entry_name_pointer,
            (&raw mut attribute_list).cast(),
            attribute_bytes.as_mut_ptr().cast(),
            attribute_bytes.len(),
            libc::c_ulong::from(libc::FSOPT_NOFOLLOW),
        )
    };
    if read_result != 0 {
        return Err(io::Error::last_os_error());
    }
    parse_entry_attributes(&attribute_bytes)
}

/// Stat the entry that `entry_descriptor` holds.
///
/// # Errors
/// The failed `fgetattrlist` call.
pub(super) fn stat_held_entry(entry_descriptor: libc::c_int) -> io::Result<UnixEntryStat> {
    let mut attribute_list = build_attribute_list(0);
    let mut attribute_bytes = [0u8; ENTRY_ATTRIBUTES_BYTE_COUNT];
    // SAFETY: the entry is open, and both blocks are writable storage of the
    // sizes given.
    let read_result = unsafe {
        libc::fgetattrlist(
            entry_descriptor,
            (&raw mut attribute_list).cast(),
            attribute_bytes.as_mut_ptr().cast(),
            attribute_bytes.len(),
            0,
        )
    };
    if read_result != 0 {
        return Err(io::Error::last_os_error());
    }
    parse_entry_attributes(&attribute_bytes)
}

/// The attributes of one call that sets times: the birth time, the modification
/// time and, when it is asked for, the access time. The call reads the times in
/// this order.
struct TimeChange {
    attribute_list: libc::attrlist,
    time_specs: Vec<libc::timespec>,
}

/// The call that gives an entry `entry_times` and the birth time that
/// `entry_stat` has. `None` when `entry_times` holds no modification time to set
/// to a given value, and when the entry has no birth time.
fn build_time_change(entry_stat: &UnixEntryStat, entry_times: EntryTimes) -> Option<TimeChange> {
    let Some(EntryTime::UnixNanoseconds(modified_time_unix_ns)) = entry_times.modified_time else {
        return None;
    };
    let (birth_seconds, birth_nanoseconds) = entry_stat.birth_time?;
    let mut set_attributes = libc::ATTR_CMN_CRTIME | libc::ATTR_CMN_MODTIME;
    let mut time_specs = vec![
        libc::timespec {
            tv_sec: birth_seconds,
            tv_nsec: i64::from(birth_nanoseconds),
        },
        build_time_spec(modified_time_unix_ns),
    ];
    if let Some(accessed_time) = entry_times.accessed_time {
        set_attributes |= libc::ATTR_CMN_ACCTIME;
        time_specs.push(build_time_spec(match accessed_time {
            EntryTime::Now => compute_unix_nanoseconds(SystemTime::now()),
            EntryTime::UnixNanoseconds(accessed_time_unix_ns) => accessed_time_unix_ns,
        }));
    }
    Some(TimeChange {
        attribute_list: libc::attrlist {
            bitmapcount: libc::ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: set_attributes,
            volattr: 0,
            dirattr: 0,
            fileattr: 0,
            forkattr: 0,
        },
        time_specs,
    })
}

/// Whether a call that set times succeeded. `false` for a file system that
/// stores no birth time.
///
/// # Errors
/// Every other error of the call.
fn read_time_change_end(set_result: libc::c_int) -> io::Result<bool> {
    if set_result == 0 {
        return Ok(true);
    }
    let set_error = io::Error::last_os_error();
    match set_error.raw_os_error() {
        Some(libc::ENOTSUP | libc::EINVAL) => Ok(false),
        _ => Err(set_error),
    }
}

/// Give the entry that `entry_name_pointer` names in the open folder
/// `entry_times`, and keep its birth time. A link is not followed. Returns
/// `false`, with nothing changed, when `entry_times` holds no modification time
/// to set to a given value, and when the file system stores no birth time.
///
/// # Errors
/// The failed `getattrlistat` or `setattrlistat` call.
pub(super) fn set_named_entry_times(
    folder_descriptor: libc::c_int,
    entry_name_pointer: *const libc::c_char,
    entry_times: EntryTimes,
) -> io::Result<bool> {
    let entry_stat = stat_named_entry(folder_descriptor, entry_name_pointer)?;
    let Some(mut time_change) = build_time_change(&entry_stat, entry_times) else {
        return Ok(false);
    };
    // SAFETY: the folder is open, the name ends at a NUL, and both blocks are
    // storage of the sizes given.
    let set_result = unsafe {
        libc::setattrlistat(
            folder_descriptor,
            entry_name_pointer,
            (&raw mut time_change.attribute_list).cast(),
            time_change.time_specs.as_mut_ptr().cast(),
            size_of_val(time_change.time_specs.as_slice()),
            libc::FSOPT_NOFOLLOW,
        )
    };
    read_time_change_end(set_result)
}

/// [`set_named_entry_times`] for the entry that `entry_descriptor` holds.
///
/// # Errors
/// The failed `fgetattrlist` or `fsetattrlist` call.
pub(super) fn set_held_entry_times(
    entry_descriptor: libc::c_int,
    entry_times: EntryTimes,
) -> io::Result<bool> {
    let entry_stat = stat_held_entry(entry_descriptor)?;
    let Some(mut time_change) = build_time_change(&entry_stat, entry_times) else {
        return Ok(false);
    };
    // SAFETY: the entry is open, and both blocks are storage of the sizes
    // given.
    let set_result = unsafe {
        libc::fsetattrlist(
            entry_descriptor,
            (&raw mut time_change.attribute_list).cast(),
            time_change.time_specs.as_mut_ptr().cast(),
            size_of_val(time_change.time_specs.as_slice()),
            0,
        )
    };
    read_time_change_end(set_result)
}

/// Parse the answer of a call that reads one entry.
fn parse_entry_attributes(attribute_bytes: &[u8]) -> io::Result<UnixEntryStat> {
    let mut attribute_reader = AttributeReader {
        remaining_bytes: attribute_bytes,
    };
    attribute_reader.read_u32()?;
    let returned_attributes = attribute_reader.read_attribute_set()?;
    Ok(attribute_reader.read_entry_stat(&returned_attributes)?.0)
}

/// The entries of one open folder. The system answers no `.` and no `..`
/// entry.
pub(super) struct BulkFolderEntries {
    folder_file: File,
    /// Whether the host account may look at the entries of the folder. Without
    /// that right the system answers only their names.
    can_search_folder: bool,
    attribute_bytes: Vec<u8>,
    next_entry_byte_index: usize,
    unread_entry_count: usize,
}

impl BulkFolderEntries {
    /// Read the entries of `folder_file` from the start of the folder.
    pub(super) fn new(folder_file: File) -> Self {
        BulkFolderEntries {
            folder_file,
            can_search_folder: true,
            attribute_bytes: vec![0; FOLDER_ATTRIBUTES_BYTE_COUNT],
            next_entry_byte_index: 0,
            unread_entry_count: 0,
        }
    }

    /// The stored name and the stat of the next entry, or `None` at the end of
    /// the folder. A name where another file system is mounted, and a firmlink,
    /// give the stat of the entry that the name opens. In a folder that the host
    /// account may not search, each stat is the error `EACCES`.
    ///
    /// # Errors
    /// The failed `getattrlistbulk` call, and [`io::ErrorKind::UnexpectedEof`]
    /// for an answer that ends inside an entry.
    pub(super) fn read_next_entry(
        &mut self,
    ) -> io::Result<Option<(Vec<u8>, io::Result<UnixEntryStat>)>> {
        if self.unread_entry_count == 0 {
            self.unread_entry_count = self.read_entry_batch()?;
            self.next_entry_byte_index = 0;
            if self.unread_entry_count == 0 {
                return Ok(None);
            }
        }
        let entry_bytes = self
            .attribute_bytes
            .get(self.next_entry_byte_index..)
            .ok_or(io::ErrorKind::UnexpectedEof)?;
        let mut attribute_reader = AttributeReader {
            remaining_bytes: entry_bytes,
        };
        let entry_byte_count = attribute_reader.read_u32()? as usize;
        let returned_attributes = attribute_reader.read_attribute_set()?;
        let error_number = if returned_attributes.commonattr & ENTRY_ERROR_ATTRIBUTE == 0 {
            0
        } else {
            attribute_reader.read_u32()? as i32
        };
        let name_reference_byte_index = entry_bytes.len() - attribute_reader.remaining_bytes.len();
        let name_start_byte_index =
            name_reference_byte_index + attribute_reader.read_u32()? as usize;
        let name_byte_count = attribute_reader.read_u32()? as usize;
        let entry_name = entry_bytes
            .get(name_start_byte_index..name_start_byte_index + name_byte_count)
            .and_then(|name_bytes| std::ffi::CStr::from_bytes_with_nul(name_bytes).ok())
            .ok_or(io::ErrorKind::UnexpectedEof)?;
        let entry_stat = if error_number != 0 {
            Err(io::Error::from_raw_os_error(error_number))
        } else if !self.can_search_folder {
            Err(io::Error::from_raw_os_error(libc::EACCES))
        } else {
            match attribute_reader.read_entry_stat(&returned_attributes)? {
                (entry_stat, false) => Ok(entry_stat),
                (_, true) => stat_named_entry(self.folder_file.as_raw_fd(), entry_name.as_ptr()),
            }
        };
        self.next_entry_byte_index += entry_byte_count;
        self.unread_entry_count -= 1;
        Ok(Some((entry_name.to_bytes().to_vec(), entry_stat)))
    }

    /// Fill the buffer with the next entries and answer their count. `0` is the
    /// end of the folder. If the system refuses their attributes, the buffer gets
    /// their names.
    fn read_entry_batch(&mut self) -> io::Result<usize> {
        if self.can_search_folder {
            let attribute_list = build_attribute_list(libc::ATTR_CMN_NAME | ENTRY_ERROR_ATTRIBUTE);
            match self.read_attributes_of_batch(attribute_list) {
                Err(read_error) if read_error.raw_os_error() == Some(libc::EACCES) => {
                    self.can_search_folder = false;
                }
                read_result => return read_result,
            }
        }
        self.read_attributes_of_batch(libc::attrlist {
            commonattr: libc::ATTR_CMN_RETURNED_ATTRS
                | libc::ATTR_CMN_NAME
                | libc::ATTR_CMN_OBJTYPE
                | ENTRY_ERROR_ATTRIBUTE,
            dirattr: 0,
            fileattr: 0,
            ..build_attribute_list(0)
        })
    }

    /// Fill the buffer with the attributes that `attribute_list` names for the
    /// next entries, and answer the count of those entries.
    fn read_attributes_of_batch(
        &mut self,
        mut attribute_list: libc::attrlist,
    ) -> io::Result<usize> {
        // SAFETY: the folder is open, and both blocks are writable storage of
        // the sizes given.
        let entry_count = unsafe {
            libc::getattrlistbulk(
                self.folder_file.as_raw_fd(),
                (&raw mut attribute_list).cast(),
                self.attribute_bytes.as_mut_ptr().cast(),
                self.attribute_bytes.len(),
                0,
            )
        };
        usize::try_from(entry_count).map_err(|_| io::Error::last_os_error())
    }
}

/// Reads attributes in the order in which the system writes them.
struct AttributeReader<'bytes> {
    remaining_bytes: &'bytes [u8],
}

impl AttributeReader<'_> {
    /// The next `BYTE_COUNT` bytes.
    ///
    /// # Errors
    /// [`io::ErrorKind::UnexpectedEof`] when fewer bytes remain.
    fn read_array<const BYTE_COUNT: usize>(&mut self) -> io::Result<[u8; BYTE_COUNT]> {
        let (array_bytes, remaining_bytes) = self
            .remaining_bytes
            .split_first_chunk()
            .ok_or(io::ErrorKind::UnexpectedEof)?;
        self.remaining_bytes = remaining_bytes;
        Ok(*array_bytes)
    }

    fn read_u32(&mut self) -> io::Result<u32> {
        self.read_array().map(u32::from_ne_bytes)
    }

    fn read_i64(&mut self) -> io::Result<i64> {
        self.read_array().map(i64::from_ne_bytes)
    }

    /// The set of the attributes that follow it.
    fn read_attribute_set(&mut self) -> io::Result<libc::attribute_set_t> {
        Ok(libc::attribute_set_t {
            commonattr: self.read_u32()?,
            volattr: self.read_u32()?,
            dirattr: self.read_u32()?,
            fileattr: self.read_u32()?,
            forkattr: self.read_u32()?,
        })
    }

    /// The stat of one entry, and whether its name opens another entry: the root
    /// of a mounted file system or the target of a firmlink. An attribute that
    /// `returned_attributes` does not name reads as `0`. The device number is the
    /// sign-extended `dev_t`, as `MetadataExt::dev` gives it.
    fn read_entry_stat(
        &mut self,
        returned_attributes: &libc::attribute_set_t,
    ) -> io::Result<(UnixEntryStat, bool)> {
        let common_attributes = returned_attributes.commonattr;
        let device_number =
            self.read_u32_if(common_attributes & libc::ATTR_CMN_DEVID)? as libc::dev_t;
        let object_type = self.read_u32_if(common_attributes & libc::ATTR_CMN_OBJTYPE)?;
        let (birth_seconds, birth_nanoseconds) =
            self.read_time_if(common_attributes & libc::ATTR_CMN_CRTIME)?;
        let (modified_seconds, modified_nanoseconds) =
            self.read_time_if(common_attributes & libc::ATTR_CMN_MODTIME)?;
        let (changed_seconds, changed_nanoseconds) =
            self.read_time_if(common_attributes & libc::ATTR_CMN_CHGTIME)?;
        let owner_user_id = self.read_u32_if(common_attributes & libc::ATTR_CMN_OWNERID)?;
        let permission_bits = self.read_u32_if(common_attributes & libc::ATTR_CMN_ACCESSMASK)?;
        let entry_flags = self.read_u32_if(common_attributes & libc::ATTR_CMN_FLAGS)?;
        let account_access = self.read_u32_if(common_attributes & libc::ATTR_CMN_USERACCESS)?;
        let file_number = self.read_i64_if(common_attributes & libc::ATTR_CMN_FILEID)?;
        let mount_status =
            self.read_u32_if(returned_attributes.dirattr & libc::ATTR_DIR_MOUNTSTATUS)?;
        let file_length = self.read_i64_if(
            (returned_attributes.dirattr & libc::ATTR_DIR_DATALENGTH)
                | (returned_attributes.fileattr & libc::ATTR_FILE_DATALENGTH),
        )?;
        let file_type_bits = FILE_TYPE_BITS_BY_OBJECT_TYPE
            .iter()
            .find(|(known_object_type, _)| *known_object_type == object_type)
            .map_or(0, |(_, file_type_bits)| *file_type_bits);
        let mode = file_type_bits | (permission_bits & 0o7777) as libc::mode_t;
        let entry_stat = UnixEntryStat {
            device_number: device_number as u64,
            file_number: file_number as u64,
            mode,
            account_access_bits: compute_account_access_bits(mode, entry_flags, account_access),
            owner_user_id,
            file_length_bytes: file_length.max(0) as u64,
            modified_seconds,
            modified_nanoseconds,
            changed_seconds,
            changed_nanoseconds,
            birth_time: birth_time_from_seconds_and_nanoseconds(
                birth_seconds,
                birth_nanoseconds as u32,
            ),
        };
        let is_mount_point_or_firmlink =
            mount_status & libc::DIR_MNTSTATUS_MNTPOINT != 0 || entry_flags & FIRMLINK_FLAG != 0;
        Ok((entry_stat, is_mount_point_or_firmlink))
    }

    /// The next `u32` when `returned_attribute` is not `0`, else `0`.
    fn read_u32_if(&mut self, returned_attribute: libc::attrgroup_t) -> io::Result<u32> {
        if returned_attribute == 0 {
            return Ok(0);
        }
        self.read_u32()
    }

    /// The next `i64` when `returned_attribute` is not `0`, else `0`.
    fn read_i64_if(&mut self, returned_attribute: libc::attrgroup_t) -> io::Result<i64> {
        if returned_attribute == 0 {
            return Ok(0);
        }
        self.read_i64()
    }

    /// The next time, as seconds and nanoseconds since the epoch, when
    /// `returned_attribute` is not `0`, else `(0, 0)`.
    fn read_time_if(&mut self, returned_attribute: libc::attrgroup_t) -> io::Result<(i64, i64)> {
        Ok((
            self.read_i64_if(returned_attribute)?,
            self.read_i64_if(returned_attribute)?,
        ))
    }
}

/// What the host account may do with the entry, as the owner bits of a mode.
///
/// `account_access` holds the `access(2)` bits that the system answers. An
/// append-only entry gives no write bit. A link gives its own owner bits. The
/// account `root` gets only bits that the owner of the entry has.
fn compute_account_access_bits(
    mode: libc::mode_t,
    entry_flags: u32,
    account_access: u32,
) -> libc::mode_t {
    let owner_bits = mode & OWNER_ACCESS_BITS;
    if mode & libc::S_IFMT == libc::S_IFLNK {
        return owner_bits;
    }
    let mut access_bits = ((account_access & 0o7) << 6) as libc::mode_t;
    if entry_flags & (libc::UF_APPEND | libc::SF_APPEND) != 0 {
        access_bits &= !libc::S_IWUSR;
    }
    let has_more_than_owner = access_bits & !owner_bits != 0;
    // SAFETY: `geteuid` takes no argument and never fails.
    if has_more_than_owner && unsafe { libc::geteuid() } == 0 {
        access_bits &= owner_bits;
    }
    access_bits
}
