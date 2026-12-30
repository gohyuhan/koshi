//! `koshi-storage` provides atomic file replacement: readers see the complete
//! old file or the complete new file, never a torn middle.
//! [`disk_sync`] sends written files to their disk.
//! [`error::StorageError`] carries every reported failure.

pub mod atomic;
pub mod disk_sync;
pub mod error;
