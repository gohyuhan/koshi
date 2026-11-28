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
//! leaves out, such as `Alt+/`:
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
use crate::render::get_text_width;
use crate::snapshot::KeymapHints;
use crate::statusline_hints::{
    format_modifier_names, format_ribbon_key_text, group_hint_entries, list_hint_entries,
    HintListing,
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

/// The rows the popup lists, and the width of its key column.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeybindingHintPopupContent {
    /// Every row, top to bottom.
    pub rows: Vec<KeybindingHintPopupRow>,
    /// The widest `key_text` of every binding row, in cells. Each label
    /// starts this many cells plus two after the key column's first cell.
    pub key_column_count: u16,
}

/// One row of the popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeybindingHintPopupRow {
    /// The title of a section: `Normal (current)`, or `Normal · Ctrl+p PANE`.
    SectionTitle {
        /// The title text.
        title_text: String,
    },
    /// One ribbon of the hint bar: the keys, then the label they show.
    Binding {
        /// The keys with their modifiers: `Ctrl+p`, `←↓↑→`, `Shift+Tab`.
        key_text: String,
        /// The action label, or the prefix label: `New Pane`, `PANE`, `+3`.
        action_label: String,
    },
    /// The blank row between two sections.
    Blank,
}

/// The popup's rows for `mode_keymap_hints`, each mode's keymap name with
/// the hint data of that mode, the current mode first.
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
#[must_use]
pub fn build_keybinding_hint_popup_content(
    mode_keymap_hints: &[(&str, &KeymapHints)],
) -> KeybindingHintPopupContent {
    let mut rows = Vec::new();
    for (mode_index, (mode_keymap_name, keymap_hints)) in mode_keymap_hints.iter().enumerate() {
        let mode_title = format_mode_title(mode_keymap_name);
        let mode_section_title = if mode_index == 0 {
            format!("{mode_title} (current)")
        } else {
            mode_title.clone()
        };
        let prefix_key_sequences = list_prefix_key_sequences(keymap_hints);
        append_key_sections(
            &mut rows,
            keymap_hints,
            &prefix_key_sequences,
            &mode_title,
            mode_section_title,
            &[],
        );
    }
    let key_column_count = rows
        .iter()
        .filter_map(|popup_row| match popup_row {
            KeybindingHintPopupRow::Binding { key_text, .. } => Some(get_text_width(key_text)),
            KeybindingHintPopupRow::SectionTitle { .. } | KeybindingHintPopupRow::Blank => None,
        })
        .max()
        .unwrap_or(0);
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
    rows: &mut Vec<KeybindingHintPopupRow>,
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
    if !rows.is_empty() {
        rows.push(KeybindingHintPopupRow::Blank);
    }
    rows.push(KeybindingHintPopupRow::SectionTitle {
        title_text: section_title,
    });
    let mut opened_prefixes: Vec<(Vec<KeyChord>, String)> = Vec::new();
    for modifier_group in &modifier_groups {
        for action_ribbon in &modifier_group.action_ribbons {
            rows.push(KeybindingHintPopupRow::Binding {
                key_text: format_chord_text(
                    &format_modifier_names(modifier_group.modifier_flags),
                    &format_ribbon_key_text(&action_ribbon.keys),
                ),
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
            rows,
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
