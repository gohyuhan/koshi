//! The on-disk byte range cache of one session folder: one file
//! per block, keyed by path names, file version and block index,
//! under a byte limit that evicts the block read longest ago.
//!
//! A block file starts with a header (path names, version, block
//! index, byte count). A read checks the header against the key it
//! asked for; a mismatch or a cut file is a miss and the file is
//! deleted. A file that the system does not open or read now is a miss
//! too, and it stays. Blocks are written to a `.new` file and renamed into
//! place, with no `fsync`.
//!
//! The cache index lock covers the map, the stamp indexes, and byte
//! reservations. No lock stands across a disk
//! read or write. A put reserves its bytes in the index under the
//! same lock as its eviction, so concurrent puts never pass the
//! limit; a failed write releases the reservation.
//!
//! A block of a version that a local edit started from does not leave to make
//! room. An eviction that finds such a block holds it apart, and later
//! evictions do not look at it again until an edit goes or changes its base.

use std::collections::{BTreeMap, HashMap};
use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use super::lock;

#[cfg(test)]
mod tests;

/// The byte count of one cache block: 256 KiB. The last block of a
/// file holds the bytes up to the file length.
pub(crate) const RANGE_CACHE_BLOCK_BYTE_COUNT: u64 = 256 * 1024;

/// Files consume at least 4 KiB of the cache budget, including the length and header.
const MIN_BLOCK_COST_BYTES: u64 = 4096;
const MAX_HEADER_BYTES: usize = 64 * 1024;

/// The cache budget per server, including headers.
pub(crate) const MAX_RANGE_CACHE_BYTE_COUNT: u64 = 1024 * 1024 * 1024;

/// One block's identity: path, version, and block index within the
/// file.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheBlockKey {
    path_names: Vec<String>,
    file_version: String,
    block_index: u64,
}

/// One cached block file and its use stamp.
#[derive(Debug, Clone)]
struct CachedBlockFile {
    file_name: String,
    byte_count: u64,
    last_use_stamp: u64,
}

/// The cache index: every block file by key, the bytes they hold,
/// the bytes reserved by puts in flight, and the two stamp indexes beside
/// the key map. Each block stands in one of the two.
#[derive(Default)]
struct CacheIndex {
    block_by_key: HashMap<CacheBlockKey, CachedBlockFile>,
    /// The keys of the blocks that an eviction looks at, by use stamp,
    /// smallest stamp first.
    block_key_by_stamp: BTreeMap<u64, CacheBlockKey>,
    /// The keys of the blocks that an eviction found to be of a version that
    /// an edit started from, by use stamp.
    held_block_key_by_stamp: BTreeMap<u64, CacheBlockKey>,
    /// The count of edit base changes at the last eviction.
    seen_base_change_count: u64,
    /// Bytes of indexed block files.
    byte_count_on_disk: u64,
    /// Bytes reserved by puts that have not landed yet.
    reserved_byte_count: u64,
    /// The next use stamp to hand out.
    next_use_stamp: u64,
}

impl CacheIndex {
    /// Indexed bytes plus reserved bytes: the quantity the limit
    /// bounds.
    fn effective_byte_count(&self) -> u64 {
        self.byte_count_on_disk + self.reserved_byte_count
    }

    /// Insert one block file under its key, counting its bytes.
    /// The key stands absent.
    fn insert_block(&mut self, block_key: CacheBlockKey, block_file: CachedBlockFile) {
        self.byte_count_on_disk += block_file.byte_count;
        self.block_key_by_stamp
            .insert(block_file.last_use_stamp, block_key.clone());
        self.block_by_key.insert(block_key, block_file);
    }

    /// Remove one block file and every index entry for it,
    /// uncounting its bytes.
    fn remove_block(&mut self, block_key: &CacheBlockKey) -> Option<CachedBlockFile> {
        let removed_block = self.block_by_key.remove(block_key)?;
        self.byte_count_on_disk -= removed_block.byte_count;
        self.block_key_by_stamp
            .remove(&removed_block.last_use_stamp);
        self.held_block_key_by_stamp
            .remove(&removed_block.last_use_stamp);
        Some(removed_block)
    }

    /// Remove and return the block file with the smallest use stamp among the
    /// blocks that no edit started from. `None` when every block is one that an
    /// edit started from. Asks `is_edit_base` once about each block that it
    /// passes over, and again only after `base_change_count` changed.
    fn pop_least_recently_used(
        &mut self,
        base_change_count: u64,
        is_edit_base: impl Fn(&[String], &str) -> bool,
    ) -> Option<CachedBlockFile> {
        if base_change_count != self.seen_base_change_count {
            self.seen_base_change_count = base_change_count;
            self.block_key_by_stamp
                .append(&mut self.held_block_key_by_stamp);
        }
        while let Some((use_stamp, block_key)) = self.block_key_by_stamp.pop_first() {
            if !is_edit_base(&block_key.path_names, &block_key.file_version) {
                return self.remove_block(&block_key);
            }
            self.held_block_key_by_stamp.insert(use_stamp, block_key);
        }
        None
    }

    /// Re-stamp one block as most recently used.
    fn restamp_block(&mut self, block_key: &CacheBlockKey) {
        let Some(block_file) = self.block_by_key.get_mut(block_key) else {
            return;
        };
        let previous_stamp = block_file.last_use_stamp;
        let new_stamp = self.next_use_stamp;
        self.next_use_stamp += 1;
        block_file.last_use_stamp = new_stamp;
        for key_by_stamp in [
            &mut self.block_key_by_stamp,
            &mut self.held_block_key_by_stamp,
        ] {
            if let Some(block_key) = key_by_stamp.remove(&previous_stamp) {
                key_by_stamp.insert(new_stamp, block_key);
            }
        }
    }
}

/// The header at the start of every block file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CacheBlockHeader {
    path_names: Vec<String>,
    file_version: String,
    block_index: u64,
    byte_count: u64,
}

/// The on-disk byte range cache of one session folder.
pub(crate) struct RangeCache {
    cache_folder_path: PathBuf,
    maximum_byte_count: u64,
    index: Mutex<CacheIndex>,
    /// Wakes puts waiting for reserved bytes to land or free.
    space_changed: Condvar,
}

/// Split block file bytes into header and payload. `None` when the
/// length prefix, the header, or the payload length does not stand.
fn split_block_bytes(file_bytes: &[u8]) -> Option<(CacheBlockHeader, &[u8])> {
    let header_length_bytes: [u8; 4] = file_bytes.get(..4)?.try_into().ok()?;
    let header_byte_count = u32::from_be_bytes(header_length_bytes) as usize;
    if header_byte_count > MAX_HEADER_BYTES {
        return None;
    }
    let header_end = 4usize.checked_add(header_byte_count)?;
    let header_bytes = file_bytes.get(4..header_end)?;
    let header: CacheBlockHeader = serde_json::from_slice(header_bytes).ok()?;
    let payload_bytes = file_bytes.get(header_end..)?;
    if !(1..=RANGE_CACHE_BLOCK_BYTE_COUNT).contains(&header.byte_count)
        || payload_bytes.len() as u64 != header.byte_count
    {
        return None;
    }
    Some((header, payload_bytes))
}

/// Read only the header of one block file: the 4-byte length, the
/// header bytes, and the payload length from the file metadata,
/// checked against the header byte count.
fn read_block_file_header(block_file_path: &Path) -> Option<CacheBlockHeader> {
    let mut block_file = std::fs::File::open(block_file_path).ok()?;
    let file_byte_count = block_file.metadata().ok()?.len();
    let mut header_length_bytes = [0u8; 4];
    block_file.read_exact(&mut header_length_bytes).ok()?;
    let header_byte_count = u32::from_be_bytes(header_length_bytes) as usize;
    if header_byte_count > MAX_HEADER_BYTES || header_byte_count as u64 + 4 > file_byte_count {
        return None;
    }
    let mut header_bytes = vec![0u8; header_byte_count];
    block_file.read_exact(&mut header_bytes).ok()?;
    let header: CacheBlockHeader = serde_json::from_slice(&header_bytes).ok()?;
    let payload_byte_count = file_byte_count
        .checked_sub(4)
        .and_then(|without_length| without_length.checked_sub(header_byte_count as u64))?;
    if !(1..=RANGE_CACHE_BLOCK_BYTE_COUNT).contains(&header.byte_count)
        || payload_byte_count != header.byte_count
    {
        return None;
    }
    Some(header)
}

impl RangeCache {
    /// Open the cache in `cache_folder_path`, creating it mode 0700.
    /// The folder is scanned once, reading each block file's header
    /// only: each readable block enters the index with use order
    /// from its modified time; each other file is deleted. Blocks
    /// past `maximum_byte_count` leave, least recently used first.
    ///
    /// # Errors
    /// The `io` error of creating the folder.
    pub(crate) fn open(
        cache_folder_path: &Path,
        maximum_byte_count: u64,
    ) -> io::Result<RangeCache> {
        koshi_paths::ensure_private_directory(cache_folder_path)?;
        let mut index = CacheIndex::default();
        let mut scanned_blocks = BTreeMap::new();
        let mut scanned_bytes = 0u64;
        for folder_entry in std::fs::read_dir(cache_folder_path)? {
            let folder_entry = folder_entry?;
            if !folder_entry.file_type()?.is_file() {
                continue;
            }
            let file_name = folder_entry.file_name().to_string_lossy().into_owned();
            if !file_name.ends_with(".bin") {
                std::fs::remove_file(folder_entry.path())?;
                continue;
            }
            let Some(header) = read_block_file_header(&folder_entry.path()) else {
                tracing::warn!("the range cache file {file_name} does not parse; it is deleted");
                std::fs::remove_file(folder_entry.path())?;
                continue;
            };
            let modified_time = folder_entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            let byte_count = folder_entry.metadata()?.len().max(MIN_BLOCK_COST_BYTES);
            let block_key = CacheBlockKey {
                path_names: header.path_names,
                file_version: header.file_version,
                block_index: header.block_index,
            };
            scanned_blocks.insert((modified_time, file_name), (block_key, byte_count));
            scanned_bytes += byte_count;
            while scanned_bytes > maximum_byte_count {
                let ((_, oldest), (_, cost)) = scanned_blocks
                    .pop_first()
                    .expect("over budget with at least one file");
                std::fs::remove_file(cache_folder_path.join(oldest))?;
                scanned_bytes -= cost;
            }
        }
        for ((_, file_name), (block_key, byte_count)) in scanned_blocks {
            if let Some(duplicate) = index.remove_block(&block_key) {
                std::fs::remove_file(cache_folder_path.join(duplicate.file_name))?;
            }
            let use_stamp = index.next_use_stamp;
            index.next_use_stamp += 1;
            index.insert_block(
                block_key,
                CachedBlockFile {
                    file_name,
                    byte_count,
                    last_use_stamp: use_stamp,
                },
            );
        }

        let cache = RangeCache {
            cache_folder_path: cache_folder_path.to_path_buf(),
            maximum_byte_count,
            index: Mutex::new(index),
            space_changed: Condvar::new(),
        };

        Ok(cache)
    }

    /// Read the block for the key when the cached block holds
    /// exactly `expected_byte_count` bytes under that key. A header
    /// mismatch, a wrong length, or a file that is gone or does not parse
    /// deletes the block and reads as a miss. A file that the system does not
    /// open or read now reads as a miss, and the cache keeps the block. A hit
    /// re-stamps the block.
    pub(crate) fn read_block(
        &self,
        path_names: &[String],
        file_version: &str,
        block_index: u64,
        expected_byte_count: u64,
    ) -> Option<Vec<u8>> {
        let block_key = CacheBlockKey {
            path_names: path_names.to_vec(),
            file_version: file_version.to_string(),
            block_index,
        };
        let cached_block_file = {
            let index = self
                .index
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            index.block_by_key.get(&block_key)?.clone()
        };
        let block_file_path = self.cache_folder_path.join(&cached_block_file.file_name);
        let mut file_bytes = Vec::new();
        let read_result = std::fs::File::open(&block_file_path).and_then(|file| {
            file.take(RANGE_CACHE_BLOCK_BYTE_COUNT + MAX_HEADER_BYTES as u64 + 5)
                .read_to_end(&mut file_bytes)
        });
        if let Err(read_error) = read_result {
            if read_error.kind() != io::ErrorKind::NotFound {
                tracing::warn!(
                    %read_error,
                    "the range cache file {} does not read now; it stays",
                    cached_block_file.file_name
                );
                return None;
            }
        }
        let Some((header, payload_bytes)) = split_block_bytes(&file_bytes) else {
            tracing::warn!(
                "the range cache file {} does not parse; it is deleted",
                cached_block_file.file_name
            );
            self.forget_block(&block_key, &cached_block_file.file_name);
            self.unlink_block_file(&cached_block_file.file_name);
            return None;
        };
        let is_header_for_key = header.path_names == path_names
            && header.file_version == file_version
            && header.block_index == block_index;
        if !is_header_for_key || header.byte_count != expected_byte_count {
            tracing::warn!(
                "the range cache file {} does not match its key; it is deleted",
                cached_block_file.file_name
            );
            self.forget_block(&block_key, &cached_block_file.file_name);
            self.unlink_block_file(&cached_block_file.file_name);
            return None;
        }
        {
            let mut index = self
                .index
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if index.block_by_key.get(&block_key)?.file_name != cached_block_file.file_name {
                return None;
            }
            index.restamp_block(&block_key);
        }
        Some(payload_bytes.to_vec())
    }

    pub(crate) fn has_block(
        &self,
        path_names: &[String],
        file_version: &str,
        block_index: u64,
    ) -> bool {
        let index = self
            .index
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        index.block_by_key.contains_key(&CacheBlockKey {
            path_names: path_names.to_vec(),
            file_version: file_version.to_owned(),
            block_index,
        })
    }

    /// The index of each block that the cache holds of the version
    /// `file_version` of the file `path_names`, in no order.
    pub(crate) fn list_block_indexes(&self, path_names: &[String], file_version: &str) -> Vec<u64> {
        let index = self
            .index
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        index
            .block_by_key
            .keys()
            .filter(|block_key| {
                block_key.file_version == file_version && block_key.path_names == path_names
            })
            .map(|block_key| block_key.block_index)
            .collect()
    }

    /// Remove one block and its file. Does nothing for a block that the cache
    /// does not hold.
    pub(crate) fn remove_block(&self, path_names: &[String], file_version: &str, block_index: u64) {
        let removed_block = self
            .index
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove_block(&CacheBlockKey {
                path_names: path_names.to_vec(),
                file_version: file_version.to_string(),
                block_index,
            });
        if let Some(removed_block) = removed_block {
            self.unlink_block_file(&removed_block.file_name);
            self.space_changed.notify_all();
        }
    }

    /// Remove each block of a file version for which `is_edit_base` gives
    /// `false`, with its file. Returns whether a block stays.
    pub(crate) fn remove_blocks_without_edit(
        &self,
        is_edit_base: impl Fn(&[String], &str) -> bool,
    ) -> bool {
        let mut index = lock(&self.index);
        let unneeded_block_keys: Vec<CacheBlockKey> = index
            .block_by_key
            .keys()
            .filter(|block_key| !is_edit_base(&block_key.path_names, &block_key.file_version))
            .cloned()
            .collect();
        let removed_blocks: Vec<CachedBlockFile> = unneeded_block_keys
            .iter()
            .filter_map(|block_key| index.remove_block(block_key))
            .collect();
        let has_block = !index.block_by_key.is_empty();
        drop(index);
        for removed_block in removed_blocks {
            self.unlink_block_file(&removed_block.file_name);
        }
        has_block
    }

    /// Store one block. A block larger than the cache limit stores
    /// nothing and answers `Ok`, and so does a block that finds the cache
    /// full of blocks for which `is_edit_base`, which takes the path and the
    /// file version, gives `true`. `read_base_change_count` gives a number that
    /// changes each time an edit goes or changes its base. The block's bytes
    /// are reserved in
    /// the index under the same lock as the eviction that makes
    /// room, least recently used first; a failed write releases
    /// the reservation and leaves no block for the key.
    ///
    /// # Errors
    /// The `io` error of writing the `.new` file or renaming it.
    pub(crate) fn put_block(
        &self,
        path_names: &[String],
        file_version: &str,
        block_index: u64,
        block_bytes: &[u8],
        read_base_change_count: impl Fn() -> u64,
        is_edit_base: impl Fn(&[String], &str) -> bool,
    ) -> io::Result<()> {
        if block_bytes.is_empty() || block_bytes.len() as u64 > RANGE_CACHE_BLOCK_BYTE_COUNT {
            return Ok(());
        }
        let header = CacheBlockHeader {
            path_names: path_names.to_vec(),
            file_version: file_version.to_owned(),
            block_index,
            byte_count: block_bytes.len() as u64,
        };
        let header_bytes = serde_json::to_vec(&header).map_err(io::Error::other)?;
        let stored_byte_count =
            (4 + header_bytes.len() as u64 + header.byte_count).max(MIN_BLOCK_COST_BYTES);
        if header_bytes.len() > MAX_HEADER_BYTES || stored_byte_count > self.maximum_byte_count {
            return Ok(());
        }
        let block_key = CacheBlockKey {
            path_names: path_names.to_vec(),
            file_version: file_version.to_string(),
            block_index,
        };
        let mut random_bytes = [0; 16];
        getrandom::fill(&mut random_bytes)
            .map_err(|random_error| io::Error::other(random_error.to_string()))?;
        let file_name = format!("{:032x}.bin", u128::from_le_bytes(random_bytes));
        let mut evicted_file_names: Vec<String> = Vec::new();
        let has_room = {
            let mut index = self
                .index
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            loop {
                if let Some(previous) = index.remove_block(&block_key) {
                    evicted_file_names.push(previous.file_name);
                }
                while index.effective_byte_count() + stored_byte_count > self.maximum_byte_count {
                    let Some(evicted_block) =
                        index.pop_least_recently_used(read_base_change_count(), &is_edit_base)
                    else {
                        break;
                    };
                    evicted_file_names.push(evicted_block.file_name);
                }
                if index.effective_byte_count() + stored_byte_count <= self.maximum_byte_count {
                    index.reserved_byte_count += stored_byte_count;
                    break true;
                }
                if index.reserved_byte_count == 0 {
                    break false;
                }
                index = self
                    .space_changed
                    .wait(index)
                    .unwrap_or_else(|poison| poison.into_inner());
            }
        };
        for evicted_file_name in &evicted_file_names {
            self.unlink_block_file(evicted_file_name);
        }
        if !has_room {
            return Ok(());
        }

        let new_file_name = format!("{file_name}.new");
        let new_file_path = self.cache_folder_path.join(&new_file_name);
        let write_result = (|| -> io::Result<()> {
            let mut new_file_options = OpenOptions::new();
            new_file_options.create_new(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                new_file_options.mode(0o600);
            }
            let mut new_file = new_file_options.open(&new_file_path)?;
            new_file.write_all(&(header_bytes.len() as u32).to_be_bytes())?;
            new_file.write_all(&header_bytes)?;
            new_file.write_all(block_bytes)?;
            drop(new_file);
            std::fs::rename(&new_file_path, self.cache_folder_path.join(&file_name))
        })();
        if let Err(write_error) = write_result {
            let _ = std::fs::remove_file(&new_file_path);
            {
                let mut index = self
                    .index
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                index.reserved_byte_count -= stored_byte_count;
            }
            self.space_changed.notify_all();
            return Err(write_error);
        }
        let replaced = {
            let mut index = self
                .index
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            index.reserved_byte_count -= stored_byte_count;
            let replaced = index.remove_block(&block_key);
            let use_stamp = index.next_use_stamp;
            index.next_use_stamp += 1;
            index.insert_block(
                block_key,
                CachedBlockFile {
                    file_name,
                    byte_count: stored_byte_count,
                    last_use_stamp: use_stamp,
                },
            );
            replaced
        };
        if let Some(previous) = replaced {
            self.unlink_block_file(&previous.file_name);
        }
        self.space_changed.notify_all();
        Ok(())
    }

    /// Drop one index entry when it still names `file_name`.
    fn forget_block(&self, block_key: &CacheBlockKey, file_name: &str) {
        let mut index = self
            .index
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if index
            .block_by_key
            .get(block_key)
            .is_some_and(|standing_block| standing_block.file_name == file_name)
        {
            index.remove_block(block_key);
        }
    }

    /// Delete one block file by name. A missing file is not an
    /// error here: the index already forgot it.
    fn unlink_block_file(&self, file_name: &str) {
        let _ = std::fs::remove_file(self.cache_folder_path.join(file_name));
    }
}
