//! The on-disk byte range cache of one session folder: one file
//! per block, keyed by path names, file version and block index,
//! under a byte limit that evicts the block read longest ago.
//!
//! A block file holds the block's bytes, then a trailer (path names,
//! version, block index, byte count), then the byte count of the trailer. A
//! block that moves to another path or version keeps its bytes, and only its
//! trailer is written again. A read checks the trailer against the key it
//! asked for; a mismatch or a cut file is a miss and the file is
//! deleted. A file that the system does not open or read now is a miss
//! too, and it stays. Blocks are written with no `fsync`.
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

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use super::{lock, DeskFileVersion};

#[cfg(test)]
mod tests;

/// The byte count of one cache block: 256 KiB. The last block of a
/// file holds the bytes up to the file length.
pub(crate) const RANGE_CACHE_BLOCK_BYTE_COUNT: u64 = 256 * 1024;

/// Files consume at least 4 KiB of the cache budget, including the trailer and its length.
pub(crate) const MIN_BLOCK_COST_BYTES: u64 = 4096;
const MAX_TRAILER_BYTES: usize = 64 * 1024;

/// The cache budget per server, including trailers.
pub(crate) const MAX_RANGE_CACHE_BYTE_COUNT: u64 = 1024 * 1024 * 1024;

/// One block's identity: path, version, and block index within the
/// file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct CacheBlockKey {
    path_names: Vec<String>,
    file_version: String,
    block_index: u64,
}

/// What a folder shows of the file of a cached version while the server is not
/// reachable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HeldFileAttributes {
    pub file_length_bytes: u64,
    pub unix_mode: u32,
    pub modified_time_unix_ns: i64,
}

/// One cached block file and its use stamp.
#[derive(Debug, Clone)]
struct CachedBlockFile {
    file_name: String,
    byte_count: u64,
    last_use_stamp: u64,
    /// The attributes of the file at the block's version, where known.
    file_attributes: Option<HeldFileAttributes>,
}

/// The cache index: every block file by key, the bytes they hold,
/// the bytes reserved by puts in flight, and the two stamp indexes beside
/// the key map. Each block stands in one of the two.
#[derive(Default)]
struct CacheIndex {
    block_by_key: BTreeMap<CacheBlockKey, CachedBlockFile>,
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

/// Every block of a file at `folder_path_names` or under it, in path order.
fn list_blocks_under<'index>(
    index: &'index CacheIndex,
    folder_path_names: &'index [String],
) -> impl Iterator<Item = (&'index CacheBlockKey, &'index CachedBlockFile)> {
    let first_key = CacheBlockKey {
        path_names: folder_path_names.to_vec(),
        file_version: String::new(),
        block_index: 0,
    };
    index
        .block_by_key
        .range(first_key..)
        .take_while(move |(block_key, _)| block_key.path_names.starts_with(folder_path_names))
}

/// The trailer after the bytes of every block file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CacheBlockTrailer {
    path_names: Vec<String>,
    file_version: String,
    block_index: u64,
    byte_count: u64,
    file_attributes: Option<HeldFileAttributes>,
}

impl CacheBlockTrailer {
    fn from_block_key(
        block_key: &CacheBlockKey,
        byte_count: u64,
        file_attributes: Option<HeldFileAttributes>,
    ) -> CacheBlockTrailer {
        CacheBlockTrailer {
            path_names: block_key.path_names.clone(),
            file_version: block_key.file_version.clone(),
            block_index: block_key.block_index,
            byte_count,
            file_attributes,
        }
    }

    /// Whether the trailer is the one of `byte_count` bytes of the block
    /// `block_key`.
    fn is_of_block(&self, block_key: &CacheBlockKey, byte_count: u64) -> bool {
        self.path_names == block_key.path_names
            && self.file_version == block_key.file_version
            && self.block_index == block_key.block_index
            && self.byte_count == byte_count
    }

    /// The bytes that stand after the block's bytes: the trailer, then its
    /// byte count as 4 bytes, highest first. `None` when the trailer is longer
    /// than [`MAX_TRAILER_BYTES`].
    fn serialize_with_length(&self) -> io::Result<Option<Vec<u8>>> {
        let mut trailer_bytes = serde_json::to_vec(self).map_err(io::Error::other)?;
        if trailer_bytes.len() > MAX_TRAILER_BYTES {
            return Ok(None);
        }
        let trailer_byte_count = trailer_bytes.len() as u32;
        trailer_bytes.extend(trailer_byte_count.to_be_bytes());
        Ok(Some(trailer_bytes))
    }
}

/// The on-disk byte range cache of one session folder.
pub(crate) struct RangeCache {
    cache_folder_path: PathBuf,
    maximum_byte_count: u64,
    index: Mutex<CacheIndex>,
    /// Wakes puts waiting for reserved bytes to land or free.
    space_changed: Condvar,
}

/// Split block file bytes into the block's bytes and the trailer. `None` when
/// the length, the trailer, or the count of the block's bytes does not stand.
fn split_block_bytes(file_bytes: &[u8]) -> Option<(&[u8], CacheBlockTrailer)> {
    let (bytes_before_length, trailer_length_bytes) = file_bytes.split_last_chunk::<4>()?;
    let trailer_byte_count = u32::from_be_bytes(*trailer_length_bytes) as usize;
    if trailer_byte_count > MAX_TRAILER_BYTES {
        return None;
    }
    let block_byte_count = bytes_before_length.len().checked_sub(trailer_byte_count)?;
    let (block_bytes, trailer_bytes) = bytes_before_length.split_at(block_byte_count);
    let trailer: CacheBlockTrailer = serde_json::from_slice(trailer_bytes).ok()?;
    let is_whole_block = (1..=RANGE_CACHE_BLOCK_BYTE_COUNT).contains(&trailer.byte_count)
        && block_byte_count as u64 == trailer.byte_count;
    is_whole_block.then_some((block_bytes, trailer))
}

/// Read only the trailer of one block file, and check the count of the bytes
/// before it. `None` when the file does not read or does not parse.
fn read_block_file_trailer(block_file: &mut File) -> Option<CacheBlockTrailer> {
    let file_byte_count = block_file.metadata().ok()?.len();
    block_file
        .seek(SeekFrom::Start(file_byte_count.checked_sub(4)?))
        .ok()?;
    let mut trailer_length_bytes = [0u8; 4];
    block_file.read_exact(&mut trailer_length_bytes).ok()?;
    let trailer_byte_count = u32::from_be_bytes(trailer_length_bytes) as usize;
    if trailer_byte_count > MAX_TRAILER_BYTES {
        return None;
    }
    let block_byte_count = file_byte_count.checked_sub(4 + trailer_byte_count as u64)?;
    block_file.seek(SeekFrom::Start(block_byte_count)).ok()?;
    let mut trailer_bytes = vec![0u8; trailer_byte_count];
    block_file.read_exact(&mut trailer_bytes).ok()?;
    let trailer: CacheBlockTrailer = serde_json::from_slice(&trailer_bytes).ok()?;
    let is_whole_block = (1..=RANGE_CACHE_BLOCK_BYTE_COUNT).contains(&trailer.byte_count)
        && block_byte_count == trailer.byte_count;
    is_whole_block.then_some(trailer)
}

impl RangeCache {
    /// Open the cache in `cache_folder_path`, creating it mode 0700.
    /// The folder is scanned once, reading each block file's trailer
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
            let trailer = File::open(folder_entry.path())
                .ok()
                .and_then(|mut block_file| read_block_file_trailer(&mut block_file));
            let Some(trailer) = trailer else {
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
                path_names: trailer.path_names,
                file_version: trailer.file_version,
                block_index: trailer.block_index,
            };
            scanned_blocks.insert(
                (modified_time, file_name),
                (block_key, byte_count, trailer.file_attributes),
            );
            scanned_bytes += byte_count;
            while scanned_bytes > maximum_byte_count {
                let ((_, oldest), (_, cost, _)) = scanned_blocks
                    .pop_first()
                    .expect("over budget with at least one file");
                std::fs::remove_file(cache_folder_path.join(oldest))?;
                scanned_bytes -= cost;
            }
        }
        for ((_, file_name), (block_key, byte_count, file_attributes)) in scanned_blocks {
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
                    file_attributes,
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
    /// exactly `expected_byte_count` bytes under that key. A trailer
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
            let index = lock(&self.index);
            index.block_by_key.get(&block_key)?.clone()
        };
        let block_file_path = self.cache_folder_path.join(&cached_block_file.file_name);
        let mut file_bytes = Vec::new();
        let read_result = File::open(&block_file_path).and_then(|file| {
            file.take(RANGE_CACHE_BLOCK_BYTE_COUNT + MAX_TRAILER_BYTES as u64 + 5)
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
        let Some((block_bytes, trailer)) = split_block_bytes(&file_bytes) else {
            tracing::warn!(
                "the range cache file {} does not parse; it is deleted",
                cached_block_file.file_name
            );
            self.delete_unreadable_block(&block_key, &cached_block_file.file_name);
            return None;
        };
        if !trailer.is_of_block(&block_key, expected_byte_count) {
            tracing::warn!(
                "the range cache file {} does not match its key; it is deleted",
                cached_block_file.file_name
            );
            self.delete_unreadable_block(&block_key, &cached_block_file.file_name);
            return None;
        }
        {
            let mut index = lock(&self.index);
            if index.block_by_key.get(&block_key)?.file_name != cached_block_file.file_name {
                return None;
            }
            index.restamp_block(&block_key);
        }
        Some(block_bytes.to_vec())
    }

    /// Whether the cache holds a block, whatever its file holds now.
    pub(crate) fn has_block(
        &self,
        path_names: &[String],
        file_version: &str,
        block_index: u64,
    ) -> bool {
        let index = lock(&self.index);
        index.block_by_key.contains_key(&CacheBlockKey {
            path_names: path_names.to_vec(),
            file_version: file_version.to_owned(),
            block_index,
        })
    }

    /// Make a block the last one to leave, as a read of it does. Returns whether
    /// the cache holds the block.
    pub(crate) fn mark_block_used(
        &self,
        path_names: &[String],
        file_version: &str,
        block_index: u64,
    ) -> bool {
        let block_key = CacheBlockKey {
            path_names: path_names.to_vec(),
            file_version: file_version.to_owned(),
            block_index,
        };
        let mut index = lock(&self.index);
        index.restamp_block(&block_key);
        index.block_by_key.contains_key(&block_key)
    }

    /// The block that an eviction looks at first.
    #[cfg(test)]
    pub(crate) fn find_first_block_to_leave(&self) -> Option<(Vec<String>, u64)> {
        let index = lock(&self.index);
        let (_, block_key) = index.block_key_by_stamp.first_key_value()?;
        Some((block_key.path_names.clone(), block_key.block_index))
    }

    /// The index of each block that the cache holds of the version
    /// `file_version` of the file `path_names`, in no order.
    pub(crate) fn list_block_indexes(&self, path_names: &[String], file_version: &str) -> Vec<u64> {
        let index = lock(&self.index);
        list_blocks_under(&index, path_names)
            .take_while(|(block_key, _)| block_key.path_names == path_names)
            .filter(|(block_key, _)| block_key.file_version == file_version)
            .map(|(block_key, _)| block_key.block_index)
            .collect()
    }

    /// Each file version at `folder_path_names` or under it that the cache
    /// holds a block of and knows the attributes of: its path, its version and
    /// its attributes. A file with blocks of two versions gives the one used
    /// last.
    pub(super) fn list_held_files(
        &self,
        folder_path_names: &[String],
    ) -> Vec<(Vec<String>, String, HeldFileAttributes)> {
        let index = lock(&self.index);
        let mut newest_by_path: BTreeMap<&Vec<String>, (u64, &String, HeldFileAttributes)> =
            BTreeMap::new();
        for (block_key, block_file) in list_blocks_under(&index, folder_path_names) {
            let Some(file_attributes) = block_file.file_attributes else {
                continue;
            };
            let is_newer = newest_by_path
                .get(&block_key.path_names)
                .is_none_or(|(use_stamp, ..)| *use_stamp < block_file.last_use_stamp);
            if is_newer {
                newest_by_path.insert(
                    &block_key.path_names,
                    (
                        block_file.last_use_stamp,
                        &block_key.file_version,
                        file_attributes,
                    ),
                );
            }
        }
        newest_by_path
            .into_iter()
            .map(|(path_names, (_, file_version, file_attributes))| {
                (path_names.clone(), file_version.clone(), file_attributes)
            })
            .collect()
    }

    /// Remove one block and its file. Does nothing for a block that the cache
    /// does not hold.
    pub(crate) fn remove_block(&self, path_names: &[String], file_version: &str, block_index: u64) {
        let removed_block = lock(&self.index).remove_block(&CacheBlockKey {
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
    /// The `io` error of writing the block file.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn put_block(
        &self,
        path_names: &[String],
        file_version: &str,
        block_index: u64,
        block_bytes: &[u8],
        file_attributes: Option<HeldFileAttributes>,
        read_base_change_count: impl Fn() -> u64,
        is_edit_base: impl Fn(&[String], &str) -> bool,
    ) -> io::Result<()> {
        if block_bytes.is_empty() || block_bytes.len() as u64 > RANGE_CACHE_BLOCK_BYTE_COUNT {
            return Ok(());
        }
        let block_key = CacheBlockKey {
            path_names: path_names.to_vec(),
            file_version: file_version.to_string(),
            block_index,
        };
        let trailer = CacheBlockTrailer::from_block_key(
            &block_key,
            block_bytes.len() as u64,
            file_attributes,
        );
        let Some(trailer_bytes) = trailer.serialize_with_length()? else {
            return Ok(());
        };
        let mut random_bytes = [0; 16];
        getrandom::fill(&mut random_bytes)
            .map_err(|random_error| io::Error::other(random_error.to_string()))?;
        let file_name = format!("{:032x}.bin", u128::from_le_bytes(random_bytes));
        let stored_byte_count =
            ((block_bytes.len() + trailer_bytes.len()) as u64).max(MIN_BLOCK_COST_BYTES);
        if !self.reserve_block_room(
            &block_key,
            stored_byte_count,
            read_base_change_count,
            is_edit_base,
        ) {
            return Ok(());
        }
        let write_result = (|| -> io::Result<()> {
            let mut new_file_options = OpenOptions::new();
            new_file_options.create_new(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                new_file_options.mode(0o600);
            }
            let mut new_file = new_file_options.open(self.cache_folder_path.join(&file_name))?;
            new_file.write_all(block_bytes)?;
            new_file.write_all(&trailer_bytes)
        })();
        self.finish_reserved_block(
            block_key,
            file_name,
            stored_byte_count,
            file_attributes,
            write_result,
        )
    }

    /// Move the block `block_index` of `old_version` to `new_version`, where it
    /// has the same bytes. The bytes stay in place, and the trailer after them
    /// is written again. Does nothing for a block that the cache does not hold.
    /// A block that finds no room leaves the cache, as in
    /// [`put_block`](Self::put_block), which describes the two last parameters.
    ///
    /// # Errors
    /// The `io` error of writing the trailer. The block then leaves the cache.
    pub(super) fn move_block(
        &self,
        old_version: &DeskFileVersion<'_>,
        new_version: &DeskFileVersion<'_>,
        block_index: u64,
        file_attributes: Option<HeldFileAttributes>,
        read_base_change_count: impl Fn() -> u64,
        is_edit_base: impl Fn(&[String], &str) -> bool,
    ) -> io::Result<()> {
        let build_block_key = |desk_file_version: &DeskFileVersion<'_>| CacheBlockKey {
            path_names: desk_file_version.path_names.to_vec(),
            file_version: desk_file_version.file_version.to_string(),
            block_index,
        };
        let old_block_key = build_block_key(old_version);
        let new_block_key = build_block_key(new_version);
        let Some(moved_block) = lock(&self.index).remove_block(&old_block_key) else {
            return Ok(());
        };
        self.space_changed.notify_all();
        let block_byte_count = old_version.compute_block_byte_count(block_index);
        let new_trailer =
            CacheBlockTrailer::from_block_key(&new_block_key, block_byte_count, file_attributes);
        let Some(trailer_bytes) = new_trailer.serialize_with_length()? else {
            self.unlink_block_file(&moved_block.file_name);
            return Ok(());
        };
        let stored_byte_count =
            (block_byte_count + trailer_bytes.len() as u64).max(MIN_BLOCK_COST_BYTES);
        if !self.reserve_block_room(
            &new_block_key,
            stored_byte_count,
            read_base_change_count,
            is_edit_base,
        ) {
            self.unlink_block_file(&moved_block.file_name);
            return Ok(());
        }
        let write_result = (|| -> io::Result<()> {
            let mut block_file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(self.cache_folder_path.join(&moved_block.file_name))?;
            let is_old_block = read_block_file_trailer(&mut block_file)
                .is_some_and(|trailer| trailer.is_of_block(&old_block_key, block_byte_count));
            if !is_old_block {
                return Err(io::Error::other("the block file does not match its key"));
            }
            block_file.set_len(block_byte_count)?;
            block_file.seek(SeekFrom::Start(block_byte_count))?;
            block_file.write_all(&trailer_bytes)
        })();
        self.finish_reserved_block(
            new_block_key,
            moved_block.file_name,
            stored_byte_count,
            file_attributes,
            write_result,
        )
    }

    /// Reserve `stored_byte_count` bytes for the block `block_key`, and remove
    /// the block that stands under it. Makes room as
    /// [`put_block`](Self::put_block) describes. `false`, with nothing
    /// reserved, when no room can be made.
    fn reserve_block_room(
        &self,
        block_key: &CacheBlockKey,
        stored_byte_count: u64,
        read_base_change_count: impl Fn() -> u64,
        is_edit_base: impl Fn(&[String], &str) -> bool,
    ) -> bool {
        if stored_byte_count > self.maximum_byte_count {
            return false;
        }
        let mut evicted_file_names: Vec<String> = Vec::new();
        let has_room = {
            let mut index = lock(&self.index);
            loop {
                if let Some(previous) = index.remove_block(block_key) {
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
        has_room
    }

    /// Give back the `stored_byte_count` reserved bytes of `block_key`, and
    /// put its file `file_name` in the index when `write_result` is `Ok`. An
    /// error deletes the file and comes back.
    fn finish_reserved_block(
        &self,
        block_key: CacheBlockKey,
        file_name: String,
        stored_byte_count: u64,
        file_attributes: Option<HeldFileAttributes>,
        write_result: io::Result<()>,
    ) -> io::Result<()> {
        let unneeded_file_name = {
            let mut index = lock(&self.index);
            index.reserved_byte_count -= stored_byte_count;
            if write_result.is_ok() {
                let replaced_block = index.remove_block(&block_key);
                let use_stamp = index.next_use_stamp;
                index.next_use_stamp += 1;
                index.insert_block(
                    block_key,
                    CachedBlockFile {
                        file_name,
                        byte_count: stored_byte_count,
                        last_use_stamp: use_stamp,
                        file_attributes,
                    },
                );
                replaced_block.map(|replaced_block| replaced_block.file_name)
            } else {
                Some(file_name)
            }
        };
        if let Some(unneeded_file_name) = unneeded_file_name {
            self.unlink_block_file(&unneeded_file_name);
        }
        self.space_changed.notify_all();
        write_result
    }

    /// Remove the block `block_key` and its file `file_name`. Does nothing when
    /// the block has another file or left the index.
    fn delete_unreadable_block(&self, block_key: &CacheBlockKey, file_name: &str) {
        {
            let mut index = lock(&self.index);
            let is_same_file = index
                .block_by_key
                .get(block_key)
                .is_some_and(|standing_block| standing_block.file_name == file_name);
            if !is_same_file {
                return;
            }
            index.remove_block(block_key);
        }
        self.unlink_block_file(file_name);
    }

    /// Delete one block file by name. A missing file is not an
    /// error here: the index already forgot it.
    fn unlink_block_file(&self, file_name: &str) {
        let _ = std::fs::remove_file(self.cache_folder_path.join(file_name));
    }
}
