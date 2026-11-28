//! The keybinding hint popup: where it sits, and the rows it lists.
//!
//! The popup takes 80% of the viewer's columns and 90% of its rows, centered,
//! and draws the floating chrome: a border ring, the title `Keybindings` and the
//! close button `✕` on the titlebar row, a separator, and the body rows.
//!
//! [`build_keybinding_hint_popup_content`] lists the keys of every mode it is
//! given, the current mode first. Each mode gives one section with the keys
//! of that mode in the hint bar's order, then one section per prefix key with
//! the keys that continue it. The popup also lists the keys the hint bar
//! leaves out, such as `Alt+/`. Every row fits the popup's text width: a
//! title, a key or a label too wide for its column wraps onto the next rows.
//!
//! ```text
//! Normal (current)
//! Ctrl+p    PANE
//! Ctrl+q    Quit
//! Alt+/     Toggle Keybinding Hint Popup
//!
//! Normal · Ctrl+p PANE
//! n         New Pane
//! ←↓↑→      Focus Pane
//! ```

use std::collections::BTreeSet;

use koshi_core::geometry::{Rect, Size};
use koshi_core::key::KeyChord;

use crate::floating_chrome::{
    compute_floating_content_rect, compute_floating_titlebar, FLOATING_CHROME_SIZE,
};
use crate::notification::{wrap_text_rows, wrap_word_rows_up_to};
use crate::render::get_text_width;
use crate::snapshot::KeymapHints;
use crate::statusline_hints::{
    format_modifier_names, format_ribbon_key_text, group_hint_entries, list_hint_entries,
    list_ribbon_key_text_pieces, HintListing,
};

/// The title the popup's titlebar shows.
pub const KEYBINDING_HINT_POPUP_TITLE_TEXT: &str = "Keybindings";

/// The share of the viewer's columns the popup takes, in percent.
const POPUP_WIDTH_PERCENT: u32 = 80;

/// The share of the viewer's rows the popup takes, in percent.
const POPUP_HEIGHT_PERCENT: u32 = 90;

/// The fewest columns the popup is drawn in.
const MIN_POPUP_COLUMN_COUNT: u16 = 10;

/// The fewest rows the popup is drawn in: the floating chrome's four rows and
/// one body row.
const MIN_POPUP_ROW_COUNT: u16 = FLOATING_CHROME_SIZE.row_count + 1;

/// The blank cells between a row's key column and its label.
pub(crate) const KEY_LABEL_GAP_COLUMN_COUNT: u16 = 2;

/// Where the popup and its parts sit on the viewer's screen. Every rect counts
/// screen cells from the viewer's top-left cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeybindingHintPopupLayout {
    /// The popup's whole box, its border ring included.
    pub popup_rect: Rect,
    /// The cells the title may take. `None` when the titlebar has no room.
    pub title_rect: Option<Rect>,
    /// The close button `✕`. `None` when the titlebar has no room.
    pub close_button_rect: Option<Rect>,
    /// The rows the content shows in, at least one row tall.
    pub body_rect: Rect,
}

impl KeybindingHintPopupLayout {
    /// The cells of one body row that text takes: the body's columns less one
    /// blank column on each side. A `78`-column body gives `76`.
    #[must_use]
    pub fn get_text_column_count(&self) -> u16 {
        self.body_rect.size.column_count.saturating_sub(2)
    }
}

/// The popup's layout on a viewer of `viewport_size`: `popup_rect` is 80% of
/// its columns and 90% of its rows, each rounded down, centered. `None` when
/// that box is narrower than 10 columns or shorter than 5 rows.
///
/// A `100x30` viewer gives `popup_rect` `(10, 1)` `80x27` and `body_rect`
/// `(11, 4)` `78x23`. A `12x30` viewer gives `None`.
#[must_use]
pub fn find_keybinding_hint_popup_layout(viewport_size: Size) -> Option<KeybindingHintPopupLayout> {
    let popup_size = Size {
        column_count: scale_cell_count(viewport_size.column_count, POPUP_WIDTH_PERCENT),
        row_count: scale_cell_count(viewport_size.row_count, POPUP_HEIGHT_PERCENT),
    };
    if popup_size.column_count < MIN_POPUP_COLUMN_COUNT
        || popup_size.row_count < MIN_POPUP_ROW_COUNT
    {
        return None;
    }
    let popup_rect = Rect::from_origin_and_size(
        viewport_size.compute_centered_origin(popup_size),
        popup_size,
    );
    let titlebar = compute_floating_titlebar(popup_rect);
    Some(KeybindingHintPopupLayout {
        popup_rect,
        title_rect: titlebar.title_rect,
        close_button_rect: titlebar.close_button_rect,
        body_rect: compute_floating_content_rect(popup_rect),
    })
}

/// `percent` percent of `cell_count`, rounded down: 80% of `13` is `10`.
fn scale_cell_count(cell_count: u16, percent: u32) -> u16 {
    let scaled_cell_count = u32::from(cell_count) * percent / 100;
    u16::try_from(scaled_cell_count).expect("a share of a u16 cell count fits in a u16")
}

/// The rows the popup lists in one text width, and the width of its key
/// column.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeybindingHintPopupContent {
    /// Every row, top to bottom. Each row's text fits the text width the
    /// content was built for.
    pub rows: Vec<KeybindingHintPopupRow>,
    /// The cells of the key column: the widest key text of every ribbon, at
    /// most half of the text width less the two-cell gap, rounded down. Each
    /// label starts this many cells plus two after the key column's first
    /// cell.
    pub key_column_count: u16,
}

/// One row of the popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeybindingHintPopupRow {
    /// One row of the title of a section: `Normal (current)`, or
    /// `Normal · Ctrl+p PANE`.
    SectionTitle {
        /// The title text on this row.
        title_text: String,
    },
    /// One row of a ribbon of the hint bar: a row of its keys, then a row of
    /// the label they show. A ribbon whose keys or label wrap takes one row
    /// per wrapped row of the taller of the two. A row past the last row of
    /// the keys has an empty `key_text`, and a row past the last row of the
    /// label an empty `action_label`.
    Binding {
        /// The keys with their modifiers on this row: `Ctrl+p`, `←↓↑→`,
        /// `Shift+Tab`.
        key_text: String,
        /// The action label, or the prefix label, on this row: `New Pane`,
        /// `PANE`, `+3`.
        action_label: String,
    },
    /// The blank row between two sections.
    Blank,
}

/// One section title, ribbon or blank row of the popup, before it is wrapped
/// to the text width.
enum PopupEntry {
    /// The title of a section.
    SectionTitle {
        /// The title text.
        title_text: String,
    },
    /// One ribbon of the hint bar.
    Binding {
        /// The pieces of the key text, in order, each a place where the key
        /// text may wrap after it: `Ctrl+`, `PageUp|`, `PageDown`.
        key_text_pieces: Vec<String>,
        /// The action label, or the prefix label.
        action_label: String,
    },
    /// The blank row between two sections.
    Blank,
}

/// The popup's rows for `mode_keymap_hints`, each mode's keymap name with
/// the hint data of that mode, the current mode first, in rows
/// `text_column_count` cells wide.
///
/// Each mode with at least one binding gives, in this order:
///
/// 1. A section titled with the mode's name in title case, `(current)` after
///    the first mode's name, that lists the entries of every binding with no
///    key pressed, the keys the hint bar leaves out included: one row per
///    ribbon, the modifier groups in the hint bar's order.
/// 2. For each key of that section that opens longer bindings, in row order, a
///    section titled `<mode> · <keys> <label>` that lists the entries after
///    that key, then the sections of the keys it opens in turn.
///
/// A blank row separates two sections. A mode with no binding gives no
/// section. Example: `normal` with `<C-p> n` bound to `core:new-pane` gives
/// `Normal (current)`, `Ctrl+p PANE`, a blank row, `Normal · Ctrl+p PANE` and
/// `n New Pane`.
///
/// Every row then wraps to fit ([`wrap_text_rows`]): a title at its spaces in
/// `text_column_count` cells, a label at its spaces in the cells right of the
/// key column and its gap, and the keys after a modifier prefix or a key name
/// in the key column ([`KeybindingHintPopupContent::key_column_count`]). A
/// word or a key name wider than its column is cut between two graphemes.
/// Example: in 12 cells, the key column is 5 cells, and `PageUp|PageDown`
/// with `Move` gives the rows `PageU` `Move`, `p|`, `PageD` and `own`.
#[must_use]
pub fn build_keybinding_hint_popup_content(
    mode_keymap_hints: &[(&str, &KeymapHints)],
    text_column_count: u16,
) -> KeybindingHintPopupContent {
    let mut popup_entries = Vec::new();
    for (mode_index, (mode_keymap_name, keymap_hints)) in mode_keymap_hints.iter().enumerate() {
        let mode_title = format_mode_title(mode_keymap_name);
        let mode_section_title = if mode_index == 0 {
            format!("{mode_title} (current)")
        } else {
            mode_title.clone()
        };
        let prefix_key_sequences = list_prefix_key_sequences(keymap_hints);
        append_key_sections(
            &mut popup_entries,
            keymap_hints,
            &prefix_key_sequences,
            &mode_title,
            mode_section_title,
            &[],
        );
    }
    let widest_key_column_count = popup_entries
        .iter()
        .filter_map(|popup_entry| match popup_entry {
            PopupEntry::Binding {
                key_text_pieces, ..
            } => Some(get_text_width(&key_text_pieces.concat())),
            PopupEntry::SectionTitle { .. } | PopupEntry::Blank => None,
        })
        .max()
        .unwrap_or(0);
    let key_column_count = widest_key_column_count
        .min(text_column_count.saturating_sub(KEY_LABEL_GAP_COLUMN_COUNT) / 2);
    let label_column_count =
        text_column_count.saturating_sub(key_column_count + KEY_LABEL_GAP_COLUMN_COUNT);
    let mut rows = Vec::new();
    for popup_entry in popup_entries {
        match popup_entry {
            PopupEntry::SectionTitle { title_text } => rows.extend(
                wrap_text_rows(&title_text, text_column_count)
                    .into_iter()
                    .map(|title_row_text| KeybindingHintPopupRow::SectionTitle {
                        title_text: title_row_text,
                    }),
            ),
            PopupEntry::Binding {
                key_text_pieces,
                action_label,
            } => {
                let key_rows = wrap_word_rows_up_to(
                    key_text_pieces.iter().map(String::as_str),
                    "",
                    key_column_count,
                    usize::MAX,
                );
                let label_rows = wrap_text_rows(&action_label, label_column_count);
                let ribbon_row_count = key_rows.len().max(label_rows.len());
                let mut key_rows = key_rows.into_iter();
                let mut label_rows = label_rows.into_iter();
                for _ in 0..ribbon_row_count {
                    rows.push(KeybindingHintPopupRow::Binding {
                        key_text: key_rows.next().unwrap_or_default(),
                        action_label: label_rows.next().unwrap_or_default(),
                    });
                }
            }
            PopupEntry::Blank => rows.push(KeybindingHintPopupRow::Blank),
        }
    }
    KeybindingHintPopupContent {
        rows,
        key_column_count,
    }
}

/// Append the section of the entries that continue `pending_chords` in
/// `keymap_hints`, titled `section_title`, then the section of each listed key
/// that `prefix_key_sequences` holds after `pending_chords`, in row order. Appends
/// nothing when no entry continues `pending_chords`.
fn append_key_sections(
    popup_entries: &mut Vec<PopupEntry>,
    keymap_hints: &KeymapHints,
    prefix_key_sequences: &BTreeSet<Vec<KeyChord>>,
    mode_title: &str,
    section_title: String,
    pending_chords: &[KeyChord],
) {
    let modifier_groups = group_hint_entries(list_hint_entries(
        keymap_hints,
        pending_chords,
        HintListing::EveryBinding,
    ));
    if modifier_groups.is_empty() {
        return;
    }
    if !popup_entries.is_empty() {
        popup_entries.push(PopupEntry::Blank);
    }
    popup_entries.push(PopupEntry::SectionTitle {
        title_text: section_title,
    });
    let mut opened_prefixes: Vec<(Vec<KeyChord>, String)> = Vec::new();
    for modifier_group in &modifier_groups {
        for action_ribbon in &modifier_group.action_ribbons {
            let modifier_names = format_modifier_names(modifier_group.modifier_flags);
            let modifier_prefix =
                (!modifier_names.is_empty()).then(|| format!("{modifier_names}+"));
            popup_entries.push(PopupEntry::Binding {
                key_text_pieces: modifier_prefix
                    .into_iter()
                    .chain(list_ribbon_key_text_pieces(&action_ribbon.keys))
                    .collect(),
                action_label: action_ribbon.action_label.clone(),
            });
            for key in &action_ribbon.keys {
                let mut prefix_chords = pending_chords.to_vec();
                prefix_chords.push(KeyChord::from_parts(modifier_group.modifier_flags, *key));
                if prefix_key_sequences.contains(&prefix_chords) {
                    opened_prefixes.push((prefix_chords, action_ribbon.action_label.clone()));
                }
            }
        }
    }
    for (prefix_chords, prefix_label) in opened_prefixes {
        let prefix_section_title = format!(
            "{mode_title} · {} {prefix_label}",
            format_chord_sequence_text(&prefix_chords)
        );
        append_key_sections(
            popup_entries,
            keymap_hints,
            prefix_key_sequences,
            mode_title,
            prefix_section_title,
            &prefix_chords,
        );
    }
}

/// Every proper start of every binding of `keymap_hints`: the key sequences
/// that open a longer binding. `<C-p> n` gives `[<C-p>]`.
fn list_prefix_key_sequences(keymap_hints: &KeymapHints) -> BTreeSet<Vec<KeyChord>> {
    let mut prefix_key_sequences = BTreeSet::new();
    for hint_binding in keymap_hints.hint_bindings.iter() {
        let binding_chords = hint_binding.key_sequence.list_chords();
        for prefix_chord_count in 1..binding_chords.len() {
            prefix_key_sequences.insert(binding_chords[..prefix_chord_count].to_vec());
        }
    }
    prefix_key_sequences
}

/// `<modifier names>+<key text>`, or the key text alone with no modifier:
/// `Ctrl` and `p` give `Ctrl+p`, and no modifier and `Tab` give `Tab`.
fn format_chord_text(modifier_names: &str, key_text: &str) -> String {
    if modifier_names.is_empty() {
        key_text.to_owned()
    } else {
        format!("{modifier_names}+{key_text}")
    }
}

/// Each chord of `key_chords` as [`format_chord_text`] gives it, joined by a
/// space: `<C-p> <S-u>` gives `Ctrl+p Shift+u`.
fn format_chord_sequence_text(key_chords: &[KeyChord]) -> String {
    key_chords
        .iter()
        .map(|key_chord| {
            format_chord_text(
                &format_modifier_names(key_chord.modifier_flags),
                &format_ribbon_key_text(&[key_chord.key]),
            )
        })
        .collect::<Vec<String>>()
        .join(" ")
}

/// `mode_keymap_name` with each `-`-separated word capitalized and the words
/// joined by a space: `pane-placement` gives `Pane Placement`.
fn format_mode_title(mode_keymap_name: &str) -> String {
    mode_keymap_name
        .split('-')
        .map(|mode_word| {
            let mut mode_word_characters = mode_word.chars();
            match mode_word_characters.next() {
                Some(first_character) => first_character
                    .to_uppercase()
                    .chain(mode_word_characters)
                    .collect(),
                None => String::new(),
            }
        })
        .collect::<Vec<String>>()
        .join(" ")
}

#[cfg(test)]
mod tests;
