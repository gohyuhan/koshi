//! The system calls that repeat a change of the session machine on the mounted
//! session folder. The system raises its change events for them, as for a
//! change that a local app makes.

use std::ffi::CString;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

#[cfg(test)]
mod tests;

/// How a folder of the path is opened. On Linux the open sends no request to
/// the file system.
#[cfg(target_os = "linux")]
const FOLDER_OPEN_FLAGS: libc::c_int =
    libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
#[cfg(target_os = "macos")]
const FOLDER_OPEN_FLAGS: libc::c_int =
    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

/// The folder to make the calls of a change at `path_names` in, and the name of
/// the changed entry there. The root folder gives itself and `.`.
///
/// Example: `srv/notes.md` gives `srv` and `notes.md`.
pub(crate) fn split_replay_path(path_names: &[String]) -> (&[String], &str) {
    match path_names.split_last() {
        Some((entry_name, folder_path_names)) => (folder_path_names, entry_name),
        None => (&[], "."),
    }
}

/// The folder `folder_path_names` under `mount_path`, opened name by name with
/// no link followed.
///
/// # Errors
/// The error of the first name that does not open as a folder.
pub(crate) fn open_replay_folder(
    mount_path: &Path,
    folder_path_names: &[String],
) -> io::Result<OwnedFd> {
    let mut folder_descriptor = OwnedFd::from(
        fs::OpenOptions::new()
            .read(true)
            .custom_flags(FOLDER_OPEN_FLAGS)
            .open(mount_path)?,
    );
    for folder_name in folder_path_names {
        folder_descriptor =
            open_replay_entry(&folder_descriptor, folder_name, FOLDER_OPEN_FLAGS)?.into();
    }
    Ok(folder_descriptor)
}

/// The entry `entry_name` of the open folder, opened with `open_flags`. A link
/// is not followed. A file that `O_CREAT` makes gets the mode 0600.
///
/// # Errors
/// The error of the open call.
pub(crate) fn open_replay_entry(
    folder_descriptor: &OwnedFd,
    entry_name: &str,
    open_flags: libc::c_int,
) -> io::Result<fs::File> {
    let entry_name = to_c_name(entry_name)?;
    // SAFETY: the descriptor is open and the name is NUL-terminated.
    let descriptor = unsafe {
        libc::openat(
            folder_descriptor.as_raw_fd(),
            entry_name.as_ptr(),
            open_flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o600 as libc::c_uint,
        )
    };
    check_call(descriptor)?;
    // SAFETY: openat returned a new descriptor that the file now owns.
    Ok(unsafe { fs::File::from_raw_fd(descriptor) })
}

/// The regular file `entry_name` of the open folder, opened for writing, with
/// its metadata. It opens no pipe, socket or device, and it waits for no other
/// program. A link is not followed.
///
/// # Errors
/// `InvalidInput` for an entry of another kind, and the error of the call that
/// fails.
pub(crate) fn open_replay_file(
    folder_descriptor: &OwnedFd,
    entry_name: &str,
) -> io::Result<(fs::File, fs::Metadata)> {
    let entry_status = read_replay_entry_status(folder_descriptor, entry_name)?;
    if entry_status.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let opened_file = open_replay_entry(
        folder_descriptor,
        entry_name,
        libc::O_WRONLY | libc::O_NONBLOCK,
    )?;
    let metadata = opened_file.metadata()?;
    if !metadata.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok((opened_file, metadata))
}

/// The status of the entry `entry_name` of the open folder. A link is not
/// followed.
///
/// # Errors
/// The error of the status call.
pub(crate) fn read_replay_entry_status(
    folder_descriptor: &OwnedFd,
    entry_name: &str,
) -> io::Result<libc::stat> {
    let entry_name = to_c_name(entry_name)?;
    // SAFETY: libc::stat is valid when every field is zero.
    let mut entry_status: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: the descriptor is open, the name is NUL-terminated, and
    // `entry_status` is writable for the call.
    check_call(unsafe {
        libc::fstatat(
            folder_descriptor.as_raw_fd(),
            entry_name.as_ptr(),
            &mut entry_status,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    })?;
    Ok(entry_status)
}

/// Remove the entry `entry_name` from the open folder.
///
/// # Errors
/// The error of the remove call.
pub(crate) fn remove_replay_entry(
    folder_descriptor: &OwnedFd,
    entry_name: &str,
    is_folder: bool,
) -> io::Result<()> {
    let entry_name = to_c_name(entry_name)?;
    let remove_flags = if is_folder { libc::AT_REMOVEDIR } else { 0 };
    // SAFETY: the descriptor is open and the name is NUL-terminated.
    check_call(unsafe {
        libc::unlinkat(
            folder_descriptor.as_raw_fd(),
            entry_name.as_ptr(),
            remove_flags,
        )
    })
}

/// `entry_name` with a NUL byte at its end.
///
/// # Errors
/// `InvalidInput` for a name that holds a NUL byte.
pub(crate) fn to_c_name(entry_name: &str) -> io::Result<CString> {
    CString::new(entry_name)
        .map_err(|nul_error| io::Error::new(io::ErrorKind::InvalidInput, nul_error))
}

/// The last system error, for a call that answered less than `0`.
pub(crate) fn check_call(call_answer: libc::c_int) -> io::Result<()> {
    if call_answer < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
