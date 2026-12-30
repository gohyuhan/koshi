//! Sends the written bytes of a file or a folder to its disk.
//!
//! A change of several files syncs every step but its last with
//! [`SyncStrength::Ordered`], and the last one with [`SyncStrength::Durable`].
//! After that last sync, every step is on permanent storage. Before it, the disk
//! holds no step without each earlier one. Both hold only for files of one disk.

use std::fs::File;
use std::io;

#[cfg(test)]
mod tests;

/// Where the synced bytes are when a sync returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncStrength {
    /// On permanent storage, with every byte that an earlier sync sent to the
    /// same disk.
    Durable,
    /// On their way to permanent storage, before every byte that a later write
    /// sends to the same disk. On macOS the disk's own cache can still hold them.
    /// Every other system, and a file system that keeps no such order, syncs as
    /// [`Durable`](Self::Durable) does.
    Ordered,
}

/// Sync the bytes and the metadata of `file`, which can be a folder on Unix.
///
/// # Errors
/// The operating system error of the sync.
pub fn sync_file(file: &File, sync_strength: SyncStrength) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    if sync_strength == SyncStrength::Ordered {
        use std::os::fd::AsRawFd;
        // SAFETY: the descriptor is open for the call, and the command takes no
        // argument.
        if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_BARRIERFSYNC) } != -1 {
            return Ok(());
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = sync_strength;
    file.sync_all()
}
