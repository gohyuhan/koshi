//! One pane's hyperlinks: the OSC 8 text, the link table, and the stored form.
//!
//! A program marks text as a link with `ESC ] 8 ; params ; URI ST`, and closes
//! it with `ESC ] 8 ; ; ST`. [`parse_osc8_hyperlink_text`] turns the bytes the
//! engine's OSC reader kept into one [`Osc8HyperlinkText`].
//!
//! [`HyperlinkTable`] holds one entry per open link. A cell names its entry by
//! a two-byte [`HyperlinkId`](crate::style::HyperlinkId) in its style. The
//! primary screen, the alternate screen and the scrollback share one table.
//!
//! The limits are the OSC 8 specification's: a [`MAX_HYPERLINK_URI_BYTE_COUNT`]
//! of 2083 bytes, an id of [`MAX_HYPERLINK_PROGRAM_ID_BYTE_COUNT`] 250 bytes,
//! and at most [`MAX_HYPERLINK_ENTRY_COUNT`] entries. Example: `id=a;https://b`
//! opens a link with the program id `a`, and a second `id=a;https://b` joins
//! that entry while `id=a;https://c` makes a new one.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::engine::OSC_BUFFER_BYTE_CAPACITY;
use crate::grid::row_snapshot::RowSnapshot;
use crate::grid::state::Grid;
use crate::state::{AlternateScreen, TerminalState};
use crate::style::{HyperlinkId, MAX_HYPERLINK_ENTRY_COUNT};

/// The longest URI one hyperlink entry holds: 2083 bytes.
pub const MAX_HYPERLINK_URI_BYTE_COUNT: usize = 2083;

/// The longest OSC 8 `id` value one hyperlink entry holds: 250 bytes.
pub const MAX_HYPERLINK_PROGRAM_ID_BYTE_COUNT: usize = 250;

/// The fewest free link ids a sweep leaves: 1024, and the next 1024 links need
/// no sweep.
pub(crate) const MIN_FREE_HYPERLINK_ENTRY_COUNT_AFTER_SWEEP: usize = 1024;

/// What one finished OSC 8 text does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Osc8HyperlinkText<'text> {
    /// Open a link, or replace the open one. `program_link_id` is `None` for
    /// an absent `id` and for an empty one.
    Open {
        /// The value of the `id` key, when the text holds a non-empty one.
        program_link_id: Option<&'text str>,
        /// The link target: every byte after the text's first `;`.
        uri: &'text str,
    },
    /// Close the open link: the text holds an empty URI.
    Close,
    /// Open no link and close the open one.
    Refuse,
}

/// Parse the bytes the OSC reader kept after the `8;` of an OSC 8 sequence,
/// which hold `params;URI`.
///
/// The params are `key=value` pairs split on `:`, and only `id` is read. The
/// first `;` separates the params from the URI, and every byte after that `;`
/// belongs to the URI, `;` included.
///
/// Example: `b"id=a;https://b"` gives `Open` with the id `a` and the URI
/// `https://b`; `b";"` gives `Close`; `b"id=a"` gives `Refuse`.
///
/// The text gives [`Osc8HyperlinkText::Refuse`], which closes the open link,
/// when any of these holds:
///
/// - the text holds no `;`;
/// - the text is at least [`OSC_BUFFER_BYTE_CAPACITY`] bytes, which the reader
///   may have cut;
/// - a byte of the params or of the URI lies outside `32..=126`;
/// - an `id` value is longer than [`MAX_HYPERLINK_PROGRAM_ID_BYTE_COUNT`];
/// - the URI is longer than [`MAX_HYPERLINK_URI_BYTE_COUNT`].
pub(crate) fn parse_osc8_hyperlink_text(argument_bytes: &[u8]) -> Osc8HyperlinkText<'_> {
    if argument_bytes.len() >= OSC_BUFFER_BYTE_CAPACITY {
        return Osc8HyperlinkText::Refuse;
    }
    let Some(field_separator_byte_index) = argument_bytes
        .iter()
        .position(|&argument_byte| argument_byte == b';')
    else {
        return Osc8HyperlinkText::Refuse;
    };
    let params_bytes = &argument_bytes[..field_separator_byte_index];
    let uri_bytes = &argument_bytes[field_separator_byte_index + 1..];
    if !is_printable_ascii(params_bytes) || !is_printable_ascii(uri_bytes) {
        return Osc8HyperlinkText::Refuse;
    }
    let Some(program_link_id) = get_params_program_link_id(params_bytes) else {
        return Osc8HyperlinkText::Refuse;
    };
    if uri_bytes.is_empty() {
        return Osc8HyperlinkText::Close;
    }
    if uri_bytes.len() > MAX_HYPERLINK_URI_BYTE_COUNT {
        return Osc8HyperlinkText::Refuse;
    }
    Osc8HyperlinkText::Open {
        program_link_id,
        uri: std::str::from_utf8(uri_bytes).expect("printable ASCII is UTF-8"),
    }
}

/// The `id` value of `params_bytes`, `Some(None)` for no `id` and for an empty
/// one, and `None` when an `id` value is too long.
///
/// The first `id` pair wins and a second one is ignored: `id=a:id=b` gives `a`.
fn get_params_program_link_id(params_bytes: &[u8]) -> Option<Option<&str>> {
    for param_bytes in params_bytes.split(|&param_byte| param_byte == b':') {
        let Some(equals_byte_index) = param_bytes
            .iter()
            .position(|&param_byte| param_byte == b'=')
        else {
            continue;
        };
        if &param_bytes[..equals_byte_index] != b"id" {
            continue;
        }
        let program_link_id_bytes = &param_bytes[equals_byte_index + 1..];
        if program_link_id_bytes.is_empty() {
            return Some(None);
        }
        if program_link_id_bytes.len() > MAX_HYPERLINK_PROGRAM_ID_BYTE_COUNT {
            return None;
        }
        return Some(Some(
            std::str::from_utf8(program_link_id_bytes).expect("printable ASCII is UTF-8"),
        ));
    }
    Some(None)
}

/// Whether every byte of `bytes` lies in `32..=126`.
fn is_printable_ascii(bytes: &[u8]) -> bool {
    bytes
        .iter()
        .all(|&argument_byte| (32..=126).contains(&argument_byte))
}

/// One link of a pane's table: its target, the program's id when the open gave
/// one, and the link number that counts up in the pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HyperlinkEntry {
    /// The link target.
    pub(crate) uri: Arc<str>,
    /// The program's `id` value, when the open that made the entry gave one.
    pub(crate) program_link_id: Option<Arc<str>>,
    /// The number this entry counts up to in the pane, starting at 1 and never
    /// reused.
    pub(crate) link_number: u64,
}

/// One link entry that a pane's visible rows name: the id a cell carries, the
/// number and the target the client writes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HyperlinkSnapshot {
    /// The id the pane's cells name.
    pub hyperlink_id: HyperlinkId,
    /// The entry's link number in the pane.
    pub link_number: u64,
    /// The link target.
    pub uri: Arc<str>,
}

/// One pane's link table, shared by both screens and the scrollback.
///
/// `released_hyperlink_ids`, `next_unused_hyperlink_number` and
/// `id_by_uri_by_program_link_id` are derived from `entry_by_id`, and two
/// tables are equal when their entries and the next link number are equal.
#[derive(Debug, Clone)]
pub(crate) struct HyperlinkTable {
    /// The entries, by the id a cell names.
    entry_by_id: HashMap<HyperlinkId, HyperlinkEntry>,
    /// The entry that an open with the same program id and URI joins: the
    /// outer map is keyed by program id and the inner map by URI.
    id_by_uri_by_program_link_id: HashMap<Arc<str>, HashMap<Arc<str>, HyperlinkId>>,
    /// The ids of removed entries, smallest first.
    released_hyperlink_ids: BTreeSet<HyperlinkId>,
    /// The number the next never-used id takes: 1 up to and including
    /// [`MAX_HYPERLINK_ENTRY_COUNT`], then one past it.
    next_unused_hyperlink_number: u16,
    /// The number the next entry takes. Starts at 1 and never steps back.
    next_link_number: u64,
}

impl PartialEq for HyperlinkTable {
    /// Two tables are equal when they hold the same entries and the same next
    /// link number. The free ids and the join index are derived from the
    /// entries.
    fn eq(&self, other_table: &Self) -> bool {
        self.entry_by_id == other_table.entry_by_id
            && self.next_link_number == other_table.next_link_number
    }
}

impl Eq for HyperlinkTable {}

impl HyperlinkTable {
    /// An empty table, with every id never used and link number 1 next.
    pub(crate) fn new() -> Self {
        HyperlinkTable {
            entry_by_id: HashMap::new(),
            id_by_uri_by_program_link_id: HashMap::new(),
            released_hyperlink_ids: BTreeSet::new(),
            next_unused_hyperlink_number: 1,
            next_link_number: 1,
        }
    }

    /// The entry an open with `program_link_id` and `uri` joins, or `None` for
    /// a new entry. An open with no program id joins nothing.
    pub(crate) fn find_joined_id(
        &self,
        program_link_id: Option<&str>,
        uri: &str,
    ) -> Option<HyperlinkId> {
        let program_link_id = program_link_id?;
        self.id_by_uri_by_program_link_id
            .get(program_link_id)?
            .get(uri)
            .copied()
    }

    /// Add an entry for `program_link_id` and `uri` and give back its id, or
    /// `None` when the table holds no free id. The entry takes the smallest
    /// free id and the next link number, which then counts up by one.
    ///
    /// Example: the first entry of a new table takes id 1 and link number 1.
    pub(crate) fn insert_entry(
        &mut self,
        program_link_id: Option<&str>,
        uri: &str,
    ) -> Option<HyperlinkId> {
        let hyperlink_id = self.take_free_hyperlink_id()?;
        let uri: Arc<str> = Arc::from(uri);
        let program_link_id: Option<Arc<str>> = program_link_id.map(Arc::from);
        if let Some(program_link_id) = &program_link_id {
            self.id_by_uri_by_program_link_id
                .entry(Arc::clone(program_link_id))
                .or_default()
                .insert(Arc::clone(&uri), hyperlink_id);
        }
        self.entry_by_id.insert(
            hyperlink_id,
            HyperlinkEntry {
                uri,
                program_link_id,
                link_number: self.next_link_number,
            },
        );
        self.next_link_number += 1;
        Some(hyperlink_id)
    }

    /// The smallest free id: a released one, else the next never-used number
    /// while it is at most [`MAX_HYPERLINK_ENTRY_COUNT`].
    fn take_free_hyperlink_id(&mut self) -> Option<HyperlinkId> {
        if let Some(hyperlink_id) = self.released_hyperlink_ids.pop_first() {
            return Some(hyperlink_id);
        }
        let hyperlink_id = HyperlinkId::from_number(self.next_unused_hyperlink_number)?;
        self.next_unused_hyperlink_number += 1;
        Some(hyperlink_id)
    }

    /// The entry `hyperlink_id` names, or `None` for an id the table does not
    /// hold.
    pub(crate) fn get_entry(&self, hyperlink_id: HyperlinkId) -> Option<&HyperlinkEntry> {
        self.entry_by_id.get(&hyperlink_id)
    }

    /// The ids the table holds, ascending by link number.
    pub(crate) fn list_ids_by_ascending_link_number(&self) -> Vec<HyperlinkId> {
        let mut hyperlink_ids: Vec<(u64, HyperlinkId)> = self
            .entry_by_id
            .iter()
            .map(|(hyperlink_id, hyperlink_entry)| (hyperlink_entry.link_number, *hyperlink_id))
            .collect();
        hyperlink_ids.sort_unstable();
        hyperlink_ids
            .into_iter()
            .map(|(_, hyperlink_id)| hyperlink_id)
            .collect()
    }

    /// The count of ids no entry holds.
    pub(crate) fn get_free_id_count(&self) -> usize {
        let never_used_id_count = usize::from(MAX_HYPERLINK_ENTRY_COUNT) + 1
            - usize::from(self.next_unused_hyperlink_number);
        self.released_hyperlink_ids.len() + never_used_id_count
    }

    /// Remove every entry whose id `named_hyperlink_ids` does not hold.
    /// `named_hyperlink_ids` are the ids that a grid cell, a scrollback row, a
    /// pen or a saved cursor names, and no cell names an entry this removes.
    pub(crate) fn remove_unreferenced_entries(
        &mut self,
        named_hyperlink_ids: &std::collections::HashSet<HyperlinkId>,
    ) {
        let removed_hyperlink_ids: Vec<HyperlinkId> = self
            .entry_by_id
            .keys()
            .copied()
            .filter(|hyperlink_id| !named_hyperlink_ids.contains(hyperlink_id))
            .collect();
        for hyperlink_id in &removed_hyperlink_ids {
            self.remove_entry(*hyperlink_id);
        }
    }

    /// Remove `hyperlink_id` and give back its entry, or `None` for an id the
    /// table does not hold. The id becomes free.
    pub(crate) fn remove_entry(&mut self, hyperlink_id: HyperlinkId) -> Option<HyperlinkEntry> {
        let hyperlink_entry = self.entry_by_id.remove(&hyperlink_id)?;
        if let Some(program_link_id) = &hyperlink_entry.program_link_id {
            let is_empty_program_link_id = match self
                .id_by_uri_by_program_link_id
                .get_mut(program_link_id.as_ref())
            {
                Some(id_by_uri) => {
                    id_by_uri.remove(hyperlink_entry.uri.as_ref());
                    id_by_uri.is_empty()
                }
                None => false,
            };
            if is_empty_program_link_id {
                self.id_by_uri_by_program_link_id
                    .remove(program_link_id.as_ref());
            }
        }
        self.released_hyperlink_ids.insert(hyperlink_id);
        Some(hyperlink_entry)
    }

    /// Remove every entry and keep the next link number. Every id becomes
    /// free, and the next never-used number is 1.
    pub(crate) fn clear_entries(&mut self) {
        self.entry_by_id.clear();
        self.id_by_uri_by_program_link_id.clear();
        self.released_hyperlink_ids.clear();
        self.next_unused_hyperlink_number = 1;
    }

    /// Recompute the released ids and the next never-used number from the
    /// entries.
    fn rebuild_free_hyperlink_ids(&mut self) {
        self.released_hyperlink_ids.clear();
        let mut highest_hyperlink_id_number = 0u16;
        for hyperlink_id in self.entry_by_id.keys() {
            highest_hyperlink_id_number =
                highest_hyperlink_id_number.max(hyperlink_id.get_number());
        }
        for hyperlink_id_number in 1..highest_hyperlink_id_number {
            let Some(hyperlink_id) = HyperlinkId::from_number(hyperlink_id_number) else {
                continue;
            };
            if !self.entry_by_id.contains_key(&hyperlink_id) {
                self.released_hyperlink_ids.insert(hyperlink_id);
            }
        }
        self.next_unused_hyperlink_number = highest_hyperlink_id_number + 1;
    }

    /// The stored form: the entries sorted by id, then the next link number.
    fn to_stored_table(&self) -> StoredHyperlinkTable {
        let mut stored_entries: Vec<StoredHyperlinkEntry> = self
            .entry_by_id
            .iter()
            .map(|(hyperlink_id, hyperlink_entry)| StoredHyperlinkEntry {
                hyperlink_id: *hyperlink_id,
                uri: hyperlink_entry.uri.to_string(),
                program_link_id: hyperlink_entry
                    .program_link_id
                    .as_ref()
                    .map(|program_link_id| program_link_id.to_string()),
                link_number: hyperlink_entry.link_number,
            })
            .collect();
        stored_entries.sort_unstable_by_key(|stored_entry| stored_entry.hyperlink_id);
        StoredHyperlinkTable {
            entries: stored_entries,
            next_link_number: self.next_link_number,
        }
    }

    /// The table `stored_hyperlink_table` names, or the message that names the
    /// rule it breaks.
    fn from_stored_table(
        stored_hyperlink_table: StoredHyperlinkTable,
    ) -> Result<Self, StoredHyperlinkTableError> {
        if stored_hyperlink_table.entries.len() > usize::from(MAX_HYPERLINK_ENTRY_COUNT) {
            return Err(StoredHyperlinkTableError::TooManyEntries {
                entry_count: stored_hyperlink_table.entries.len(),
            });
        }
        if stored_hyperlink_table.next_link_number == 0 {
            return Err(StoredHyperlinkTableError::ZeroNextLinkNumber);
        }
        let mut hyperlink_table = HyperlinkTable {
            entry_by_id: HashMap::with_capacity(stored_hyperlink_table.entries.len()),
            id_by_uri_by_program_link_id: HashMap::new(),
            released_hyperlink_ids: BTreeSet::new(),
            next_unused_hyperlink_number: 1,
            next_link_number: stored_hyperlink_table.next_link_number,
        };
        let mut seen_link_numbers = std::collections::HashSet::new();
        for stored_entry in stored_hyperlink_table.entries {
            hyperlink_table.insert_stored_entry(stored_entry, &mut seen_link_numbers)?;
        }
        hyperlink_table.rebuild_free_hyperlink_ids();
        Ok(hyperlink_table)
    }

    /// Add one stored entry, refusing every rule it can break.
    fn insert_stored_entry(
        &mut self,
        stored_entry: StoredHyperlinkEntry,
        seen_link_numbers: &mut std::collections::HashSet<u64>,
    ) -> Result<(), StoredHyperlinkTableError> {
        let hyperlink_id = stored_entry.hyperlink_id;
        if stored_entry.link_number == 0 {
            return Err(StoredHyperlinkTableError::ZeroLinkNumber);
        }
        if stored_entry.link_number >= self.next_link_number {
            return Err(StoredHyperlinkTableError::LinkNumberPastNext {
                link_number: stored_entry.link_number,
                next_link_number: self.next_link_number,
            });
        }
        if !seen_link_numbers.insert(stored_entry.link_number) {
            return Err(StoredHyperlinkTableError::RepeatedLinkNumber {
                link_number: stored_entry.link_number,
            });
        }
        if !is_stored_text(&stored_entry.uri, MAX_HYPERLINK_URI_BYTE_COUNT) {
            return Err(StoredHyperlinkTableError::InvalidUri);
        }
        if let Some(program_link_id) = &stored_entry.program_link_id {
            if !is_stored_text(program_link_id, MAX_HYPERLINK_PROGRAM_ID_BYTE_COUNT) {
                return Err(StoredHyperlinkTableError::InvalidProgramLinkId);
            }
        }
        let uri: Arc<str> = Arc::from(stored_entry.uri.as_str());
        let program_link_id: Option<Arc<str>> =
            stored_entry.program_link_id.as_deref().map(Arc::from);
        if let Some(program_link_id) = &program_link_id {
            let id_by_uri = self
                .id_by_uri_by_program_link_id
                .entry(Arc::clone(program_link_id))
                .or_default();
            if id_by_uri.insert(Arc::clone(&uri), hyperlink_id).is_some() {
                return Err(StoredHyperlinkTableError::RepeatedProgramLink);
            }
        }
        if self
            .entry_by_id
            .insert(
                hyperlink_id,
                HyperlinkEntry {
                    uri,
                    program_link_id,
                    link_number: stored_entry.link_number,
                },
            )
            .is_some()
        {
            return Err(StoredHyperlinkTableError::RepeatedHyperlinkId { hyperlink_id });
        }
        Ok(())
    }
}

/// Whether `stored_text` is 1 or more bytes, at most `maximum_byte_count`, and
/// every byte in `32..=126`.
fn is_stored_text(stored_text: &str, maximum_byte_count: usize) -> bool {
    !stored_text.is_empty()
        && stored_text.len() <= maximum_byte_count
        && is_printable_ascii(stored_text.as_bytes())
}

/// The rule a stored link table breaks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StoredHyperlinkTableError {
    /// The table holds more entries than a pane can.
    TooManyEntries {
        /// The count the table names.
        entry_count: usize,
    },
    /// A stored link number is 0.
    ZeroLinkNumber,
    /// The stored next link number is 0.
    ZeroNextLinkNumber,
    /// Two entries name one link number.
    RepeatedLinkNumber {
        /// The link number both entries name.
        link_number: u64,
    },
    /// An entry's link number is not below the next link number.
    LinkNumberPastNext {
        /// The entry's link number.
        link_number: u64,
        /// The table's next link number.
        next_link_number: u64,
    },
    /// Two entries name one hyperlink id.
    RepeatedHyperlinkId {
        /// The id both entries name.
        hyperlink_id: HyperlinkId,
    },
    /// Two entries name one program id and URI pair.
    RepeatedProgramLink,
    /// An entry's URI is empty, too long, or holds a byte outside `32..=126`.
    InvalidUri,
    /// An entry's program id is empty, too long, or holds a byte outside
    /// `32..=126`.
    InvalidProgramLinkId,
}

impl std::fmt::Display for StoredHyperlinkTableError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooManyEntries { entry_count } => write!(
                formatter,
                "the link table holds {entry_count} entries, more than {MAX_HYPERLINK_ENTRY_COUNT}"
            ),
            Self::ZeroLinkNumber => formatter.write_str("a link number is 0"),
            Self::ZeroNextLinkNumber => formatter.write_str("the next link number is 0"),
            Self::RepeatedLinkNumber { link_number } => {
                write!(formatter, "two links name the link number {link_number}")
            }
            Self::LinkNumberPastNext {
                link_number,
                next_link_number,
            } => write!(
                formatter,
                "the link number {link_number} is not below the next link number {next_link_number}"
            ),
            Self::RepeatedHyperlinkId { hyperlink_id } => write!(
                formatter,
                "two links name the hyperlink id {hyperlink_id:?}"
            ),
            Self::RepeatedProgramLink => {
                formatter.write_str("two links name the same program id and URI")
            }
            Self::InvalidUri => {
                formatter.write_str("a link URI is empty, too long, or unprintable")
            }
            Self::InvalidProgramLinkId => {
                formatter.write_str("a link program id is empty, too long, or unprintable")
            }
        }
    }
}

impl std::error::Error for StoredHyperlinkTableError {}

/// The stored form of a [`HyperlinkTable`]: the entries sorted by id, then the
/// next link number.
#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct StoredHyperlinkTable {
    /// The entries, sorted by hyperlink id.
    entries: Vec<StoredHyperlinkEntry>,
    /// The number the next entry takes.
    next_link_number: u64,
}

/// The stored form of one [`HyperlinkEntry`].
#[derive(Debug, Serialize, Deserialize)]
struct StoredHyperlinkEntry {
    /// The id a cell names.
    hyperlink_id: HyperlinkId,
    /// The link target.
    uri: String,
    /// The program's `id` value, when the open gave one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    program_link_id: Option<String>,
    /// The entry's link number.
    link_number: u64,
}

impl Serialize for HyperlinkTable {
    fn serialize<SerializerType>(
        &self,
        serializer: SerializerType,
    ) -> Result<SerializerType::Ok, SerializerType::Error>
    where
        SerializerType: Serializer,
    {
        self.to_stored_table().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for HyperlinkTable {
    fn deserialize<DeserializerType>(
        deserializer: DeserializerType,
    ) -> Result<Self, DeserializerType::Error>
    where
        DeserializerType: Deserializer<'de>,
    {
        let stored_hyperlink_table = StoredHyperlinkTable::deserialize(deserializer)?;
        Self::from_stored_table(stored_hyperlink_table).map_err(DeserializerType::Error::custom)
    }
}

/// Add every hyperlink id that a cell of `grid` names to `hyperlink_ids`.
fn add_cell_hyperlink_ids(hyperlink_ids: &mut HashSet<HyperlinkId>, grid: &Grid) {
    for row_cells in grid.list_row_cells() {
        for cell in row_cells {
            if let Some(hyperlink_id) = cell.get_style().get_hyperlink_id() {
                hyperlink_ids.insert(hyperlink_id);
            }
        }
    }
}

impl TerminalState {
    /// Apply one finished OSC 8 text: open or join the link it names, or close
    /// the open link. The cells printed after it carry the link until the next
    /// open or close. An altered text opens no link and closes the open one.
    ///
    /// Example: the text `;https://example.com` opens a link, the cells printed
    /// after it carry it, and a second text `;` closes it.
    pub(super) fn apply_osc8_hyperlink_text(&mut self, argument_bytes: &[u8], is_altered: bool) {
        if is_altered {
            self.close_hyperlink();
            return;
        }
        match parse_osc8_hyperlink_text(argument_bytes) {
            Osc8HyperlinkText::Open {
                program_link_id,
                uri,
            } => self.open_hyperlink(program_link_id, uri),
            Osc8HyperlinkText::Close | Osc8HyperlinkText::Refuse => self.close_hyperlink(),
        }
    }

    /// Open the link `program_link_id` and `uri` name, or replace the open one,
    /// and put it on the pen. An open with the same program id and URI as a
    /// held entry joins that entry; every other open makes a new entry, and a
    /// full table sweeps first.
    fn open_hyperlink(&mut self, program_link_id: Option<&str>, uri: &str) {
        let hyperlink_id = match self.hyperlink_table.find_joined_id(program_link_id, uri) {
            Some(joined_hyperlink_id) => Some(joined_hyperlink_id),
            None => {
                if self.hyperlink_table.get_free_id_count() == 0 {
                    self.sweep_hyperlink_table();
                }
                self.hyperlink_table.insert_entry(program_link_id, uri)
            }
        };
        self.get_active_render_mut()
            .style
            .set_hyperlink_id(hyperlink_id);
    }

    /// Close the open link: the cells printed after it carry no link.
    pub(super) fn close_hyperlink(&mut self) {
        self.get_active_render_mut().style.set_hyperlink_id(None);
    }

    /// Remove every link entry that no cell, pen or saved cursor names, then
    /// the oldest entries until [`MIN_FREE_HYPERLINK_ENTRY_COUNT_AFTER_SWEEP`]
    /// ids are free. A pen and a saved cursor never lose their link, and a
    /// cell whose entry is removed keeps its text and loses its link.
    ///
    /// Example: a table of 4096 entries that 4096 cells name, one of them the
    /// open link, removes the oldest 1024 entries that the pen does not name,
    /// and clears those 1024 links from their cells.
    fn sweep_hyperlink_table(&mut self) {
        let mut named_hyperlink_ids: HashSet<HyperlinkId> = HashSet::new();
        add_cell_hyperlink_ids(&mut named_hyperlink_ids, &self.primary);
        if let AlternateScreen::Allocated(alternate_grid) = &self.alternate {
            add_cell_hyperlink_ids(&mut named_hyperlink_ids, alternate_grid);
        }
        for retained_line in self.scrollback.list_retained_lines() {
            named_hyperlink_ids.extend(retained_line.list_row_hyperlink_ids());
        }
        let mut protected_hyperlink_ids: HashSet<HyperlinkId> = HashSet::new();
        for render_state in [self.primary_render, self.alternate_render] {
            protected_hyperlink_ids.extend(render_state.style.get_hyperlink_id());
        }
        for cursor in [self.primary_cursor, self.alternate_cursor] {
            if let Some(saved_cursor) = cursor.saved {
                protected_hyperlink_ids.extend(saved_cursor.render.style.get_hyperlink_id());
            }
        }
        // A pen and a saved cursor name their entry as a cell does.
        named_hyperlink_ids.extend(protected_hyperlink_ids.iter().copied());

        // No grid cell and no history row names an entry this removes.
        self.hyperlink_table
            .remove_unreferenced_entries(&named_hyperlink_ids);
        let mut cleared_hyperlink_ids: HashSet<HyperlinkId> = HashSet::new();
        if self.hyperlink_table.get_free_id_count() < MIN_FREE_HYPERLINK_ENTRY_COUNT_AFTER_SWEEP {
            for hyperlink_id in self.hyperlink_table.list_ids_by_ascending_link_number() {
                if self.hyperlink_table.get_free_id_count()
                    >= MIN_FREE_HYPERLINK_ENTRY_COUNT_AFTER_SWEEP
                {
                    break;
                }
                if protected_hyperlink_ids.contains(&hyperlink_id) {
                    continue;
                }
                self.hyperlink_table.remove_entry(hyperlink_id);
                cleared_hyperlink_ids.insert(hyperlink_id);
            }
        }
        if cleared_hyperlink_ids.is_empty() {
            return;
        }

        self.primary.clear_hyperlink_ids(&cleared_hyperlink_ids);
        if let AlternateScreen::Allocated(alternate_grid) = &mut self.alternate {
            alternate_grid.clear_hyperlink_ids(&cleared_hyperlink_ids);
        }
        for row_index in 0..self.scrollback.get_retained_line_count() {
            let Some(retained_line) = self
                .scrollback
                .list_retained_lines()
                .get(row_index)
                .cloned()
            else {
                break;
            };
            let Some(cleared_line) =
                retained_line.rebuild_without_hyperlink_ids(&cleared_hyperlink_ids)
            else {
                continue;
            };
            self.scrollback
                .replace_retained_row(row_index, Arc::new(cleared_line));
        }
    }

    /// The URI of the link that cells name with `hyperlink_id`, or `None` for an
    /// id the table does not hold.
    #[must_use]
    pub fn find_hyperlink_uri(&self, hyperlink_id: HyperlinkId) -> Option<&str> {
        self.hyperlink_table
            .get_entry(hyperlink_id)
            .map(|hyperlink_entry| &*hyperlink_entry.uri)
    }

    /// The link entries the rows `row_snapshots` name, top row first and left
    /// to right in each row, each entry once. A row that names no link costs
    /// nothing, and an id the table does not hold is left out.
    ///
    /// Example: a pane of two rows, the first naming link 3 and the second
    /// naming links 4 and 3, gives the entries for link 3 then link 4.
    #[must_use]
    pub fn list_hyperlink_entries_for_rows(
        &self,
        row_snapshots: &[Arc<RowSnapshot>],
    ) -> Vec<HyperlinkSnapshot> {
        let mut listed_hyperlink_ids: HashSet<HyperlinkId> = HashSet::new();
        let mut hyperlink_snapshots = Vec::new();
        for row_snapshot in row_snapshots {
            for hyperlink_id in row_snapshot.list_row_hyperlink_ids() {
                if !listed_hyperlink_ids.insert(hyperlink_id) {
                    continue;
                }
                let Some(hyperlink_entry) = self.hyperlink_table.get_entry(hyperlink_id) else {
                    continue;
                };
                hyperlink_snapshots.push(HyperlinkSnapshot {
                    hyperlink_id,
                    link_number: hyperlink_entry.link_number,
                    uri: Arc::clone(&hyperlink_entry.uri),
                });
            }
        }
        hyperlink_snapshots
    }
}

#[cfg(test)]
mod tests;
