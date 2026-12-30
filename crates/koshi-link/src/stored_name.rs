//! The name of an entry as a macOS folder stores it.

use std::ffi::{CStr, OsString};
use std::io;
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStringExt;

#[cfg(test)]
mod tests;

/// The size of the buffer for one reply: a length, a reference and a name.
const REPLY_BYTE_COUNT: usize = 4096;

/// The name under which the folder `folder_descriptor` stores the entry that
/// `entry_name` finds. A link is not followed. On a volume that ignores letter
/// case, `readme` finds the entry `README` and gives `README`. An absolute
/// `entry_name` does not use the folder.
///
/// # Errors
/// The error of the failed `getattrlistat` call, and
/// [`io::ErrorKind::InvalidData`] for a malformed reply.
pub fn read_stored_name(folder_descriptor: RawFd, entry_name: &CStr) -> io::Result<OsString> {
    let attribute_list = libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_NAME,
        volattr: 0,
        dirattr: 0,
        fileattr: 0,
        forkattr: 0,
    };
    let mut reply_bytes = [0u8; REPLY_BYTE_COUNT];
    // SAFETY: the name ends at its NUL. `attribute_list` asks for one attribute, the
    // entry name. `reply_bytes` is writable storage of the size given.
    let list_result = unsafe {
        libc::getattrlistat(
            folder_descriptor,
            entry_name.as_ptr(),
            std::ptr::addr_of!(attribute_list).cast_mut().cast(),
            reply_bytes.as_mut_ptr().cast(),
            reply_bytes.len(),
            libc::FSOPT_NOFOLLOW as libc::c_ulong,
        )
    };
    if list_result < 0 {
        return Err(io::Error::last_os_error());
    }
    parse_name_reply(&reply_bytes).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "the name attribute reply is malformed",
        )
    })
}

/// The name in one `getattrlistat` reply that asked for `ATTR_CMN_NAME` alone. The
/// reply opens with a length word. The one `attrreference` follows it, and its data
/// offset counts from the `attrreference`. `None` when the name lies outside the
/// reply length.
fn parse_name_reply(reply_bytes: &[u8]) -> Option<OsString> {
    let read_word =
        |start: usize| -> Option<[u8; 4]> { reply_bytes.get(start..start + 4)?.try_into().ok() };
    let reply_length = u32::from_ne_bytes(read_word(0)?) as usize;
    let name_offset = usize::try_from(i32::from_ne_bytes(read_word(4)?)).ok()?;
    let name_length = u32::from_ne_bytes(read_word(8)?) as usize;
    let name_start = name_offset.checked_add(4)?;
    let name_end = name_start.checked_add(name_length)?;
    let name_bytes = reply_bytes.get(..reply_length)?.get(name_start..name_end)?;
    let name_bytes = name_bytes.strip_suffix(&[0]).unwrap_or(name_bytes);
    Some(OsString::from_vec(name_bytes.to_vec()))
}
