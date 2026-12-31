//! A lock on a whole file that ends when its holder is dropped.

use std::fs::File;

/// An open file that holds a lock on itself. Dropping it unlocks the file, also
/// while a program that starts at that moment holds a copy of the open file.
#[derive(Debug)]
pub struct LockedFile(
    /// The file, locked.
    pub File,
);

impl Drop for LockedFile {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}
