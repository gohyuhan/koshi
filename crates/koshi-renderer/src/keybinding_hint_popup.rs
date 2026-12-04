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
//! leaves out, such as `Alt+/`. The bindings of a section fill as many
//! columns as fit the popup's text width. When one binding does not fit the
//! width whole, the section takes one column, and a heading, a key or a label
//! too wide for its column wraps onto the next rows.
//!
//! ```text
//!  Normal (current)
//! Ctrl+p  PANE        Alt+/  Toggle Keybinding Hint Popup
//! Ctrl+q  Quit
//!
//! Normal › Ctrl+p PANE
//! ←|↓|↑|→  Focus Pane    x  Close Pane
//! n     New Pane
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

/// The blank cells between a binding's key column and its label.
pub(crate) const KEY_LABEL_GAP_COLUMN_COUNT: u16 = 2;

/// The blank cells between two bindings on one row.
pub(crate) const BINDING_COLUMN_GAP_COLUMN_COUNT: u16 = 3;

/// The cells a mode heading spends around its text: one blank cell on each
/// side, inside its colored block.
pub(crate) const MODE_HEADING_PADDING_COLUMN_COUNT: u16 = 2;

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

/// The rows the popup lists in one text width.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KeybindingHintPopupContent {
    /// Every row, top to bottom. Each row's text fits the text width the
    /// content was built for.
    pub rows: Vec<KeybindingHintPopupRow>,
    /// The first row of each prefix section, in row order.
    pub prefix_section_starts: Vec<PrefixSectionStart>,
}

impl KeybindingHintPopupContent {
    /// The first heading row of the section that lists the keys after
    /// `prefix_chords` in the mode named `mode_keymap_name`, or `None` when
    /// the content has no such section. Example: `normal` with `[<C-p>]`
    /// gives the row of `Normal › Ctrl+p PANE`.
    #[must_use]
    pub fn find_prefix_section_row_index(
        &self,
        mode_keymap_name: &str,
        prefix_chords: &[KeyChord],
    ) -> Option<usize> {
        self.prefix_section_starts
            .iter()
            .find(|prefix_section_start| {
                prefix_section_start.mode_keymap_name == mode_keymap_name
                    && prefix_section_start.prefix_chords == prefix_chords
            })
            .map(|prefix_section_start| prefix_section_start.heading_row_index)
    }
}

/// Where the section of the keys after one prefix starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefixSectionStart {
    /// The keymap name of the mode the section belongs to: `normal`.
    pub mode_keymap_name: String,
    /// The keys pressed before the keys the section lists: `[<C-p>]`.
    pub prefix_chords: Vec<KeyChord>,
    /// The row of the section's first heading row.
    pub heading_row_index: usize,
}

/// One row of the popup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeybindingHintPopupRow {
    /// One row of the heading of a mode's first section: `Normal (current)`
    /// on the first mode, `Locked` on another.
    ModeHeading {
        /// The heading text on this row.
        heading_text: String,
        /// Whether the heading names the mode under the popup, the first mode
        /// listed.
        is_current_mode: bool,
    },
    /// One row of the heading of a section that lists the keys after a
    /// prefix key: `Normal › Ctrl+p PANE`.
    PrefixHeading {
        /// The heading text on this row.
        heading_text: String,
    },
    /// One row of the bindings of a section, one binding per column, left to
    /// right.
    Bindings {
        /// The cells of the key column and of one binding, the same on every
        /// binding row of the section.
        binding_columns: BindingColumns,
        /// The bindings on this row, one per column.
        binding_cells: Vec<BindingCell>,
    },
    /// The blank row between two sections.
    Blank,
}

/// The cells every binding row of one section gives a binding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BindingColumns {
    /// The cells of the key column. Each label starts this many cells plus
    /// two after the binding's first cell.
    pub key_column_count: u16,
    /// The cells of one binding: the key column, the two-cell gap and the
    /// label column. Three blank cells separate two bindings on one row.
    pub binding_column_count: u16,
}

/// One binding on one row: its keys and its label, or one wrapped row of
/// them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BindingCell {
    /// The keys with their modifiers: `Ctrl+p`, `←|↓|↑|→`, `Shift+Tab`. Empty
    /// on a wrapped row past the last row of the keys.
    pub key_text: String,
    /// The action label, or the prefix label: `New Pane`, `PANE`, `+3`.
    /// Empty on a wrapped row past the last row of the label.
    pub action_label: String,
    /// Whether a key of the binding opens longer bindings, listed in a
    /// section of their own.
    pub is_prefix_key: bool,
}

/// One section of the popup, before it is laid out in the text width.
struct PopupSection {
    /// The heading over the section's bindings.
    section_heading: SectionHeading,
    /// The section's bindings, in the hint bar's order. Never empty.
    popup_bindings: Vec<PopupBinding>,
}

/// The heading of one section.
enum SectionHeading {
    /// A mode's first section, titled `Normal (current)` or `Locked`.
    Mode {
        /// The heading text.
        heading_text: String,
        /// Whether the section is the first mode's.
        is_current_mode: bool,
    },
    /// The section of the keys after a prefix key, titled
    /// `Normal › Ctrl+p PANE`.
    Prefix {
        /// The heading text.
        heading_text: String,
        /// The keys pressed before the keys the section lists.
        prefix_chords: Vec<KeyChord>,
    },
}

/// One ribbon of the hint bar, before it is laid out in the text width.
struct PopupBinding {
    /// The pieces of the key text, in order, each a place where the key text
    /// may wrap after it: `Ctrl+`, `PageUp|`, `Ctrl+`, `PageDown`. Each key
    /// carries its own modifiers.
    key_text_pieces: Vec<String>,
    /// The action label, or the prefix label.
    action_label: String,
    /// Whether a key of the ribbon opens longer bindings.
    is_prefix_key: bool,
}

/// The popup's rows for `mode_keymap_hints`, each mode's keymap name with
/// the hint data of that mode, the current mode first, in rows
/// `text_column_count` cells wide.
///
/// Each mode with at least one binding gives, in this order:
///
/// 1. A section headed with the mode's name in title case, `(current)` after
///    the first mode's name, that lists the entries of every binding with no
///    key pressed, the keys the hint bar leaves out included: one binding per
///    ribbon, the modifier groups in the hint bar's order.
/// 2. For each key of that section that opens longer bindings, in binding
///    order, a section headed `<mode> › <keys> <label>` that lists the
///    entries after that key, then the sections of the keys it opens in turn.
///
/// A blank row separates two sections. A mode with no binding gives no
/// section. The content records the first row of each prefix section
/// ([`KeybindingHintPopupContent::find_prefix_section_row_index`]). A mode heading wraps at its spaces in `text_column_count` less
/// two cells, and a prefix heading in `text_column_count` cells
/// ([`wrap_text_rows`]).
///
/// The bindings of one section then take one of two shapes:
///
/// - When the widest key text, the two-cell gap and the widest label fit
///   `text_column_count`, that sum is the width of one binding. The bindings
///   fill as many columns as fit with three blank cells between two columns,
///   top to bottom, then left to right, in the fewest rows. 9 bindings in 4
///   columns take 3 rows and fill 3 columns.
/// - Otherwise they take one column. The key column is the widest key text,
///   at most half of `text_column_count` less the two-cell gap, rounded down,
///   and the label column takes the rest. The keys wrap after a modifier
///   prefix or a key name, and the label at its spaces. A word or a key name
///   wider than its column is cut between two graphemes. A binding takes one
///   row per wrapped row of the taller of the two.
///
/// Example: `normal` with `<C-p> n` bound to `core:new-pane` gives the
/// heading `Normal (current)`, the binding `Ctrl+p` `PANE`, a blank row, the
/// heading `Normal › Ctrl+p PANE` and the binding `n` `New Pane`. In 12
/// cells, `PageUp|PageDown` with `Move` gives the rows `PageU` `Move`,
/// `p|`, `PageD` and `own`.
#[must_use]
pub fn build_keybinding_hint_popup_content(
    mode_keymap_hints: &[(&str, &KeymapHints)],
    text_column_count: u16,
) -> KeybindingHintPopupContent {
    let mut rows = Vec::new();
    let mut prefix_section_starts = Vec::new();
    for (mode_index, (mode_keymap_name, keymap_hints)) in mode_keymap_hints.iter().enumerate() {
        let mode_title = format_mode_title(mode_keymap_name);
        let is_current_mode = mode_index == 0;
        let heading_text = if is_current_mode {
            format!("{mode_title} (current)")
        } else {
            mode_title.clone()
        };
        let prefix_key_sequences = list_prefix_key_sequences(keymap_hints);
        let mut mode_sections = Vec::new();
        append_key_sections(
            &mut mode_sections,
            keymap_hints,
            &prefix_key_sequences,
            &mode_title,
            SectionHeading::Mode {
                heading_text,
                is_current_mode,
            },
            &[],
        );
        for popup_section in mode_sections {
            if !rows.is_empty() {
                rows.push(KeybindingHintPopupRow::Blank);
            }
            if let SectionHeading::Prefix { prefix_chords, .. } = &popup_section.section_heading {
                prefix_section_starts.push(PrefixSectionStart {
                    mode_keymap_name: (*mode_keymap_name).to_owned(),
                    prefix_chords: prefix_chords.clone(),
                    heading_row_index: rows.len(),
                });
            }
            append_heading_rows(&mut rows, popup_section.section_heading, text_column_count);
            append_binding_rows(&mut rows, popup_section.popup_bindings, text_column_count);
        }
    }
    KeybindingHintPopupContent {
        rows,
        prefix_section_starts,
    }
}

/// Append the rows of `section_heading` wrapped at its spaces: a mode
/// heading in `text_column_count` less two cells, and a prefix heading in
/// `text_column_count` cells.
fn append_heading_rows(
    rows: &mut Vec<KeybindingHintPopupRow>,
    section_heading: SectionHeading,
    text_column_count: u16,
) {
    match section_heading {
        SectionHeading::Mode {
            heading_text,
            is_current_mode,
        } => rows.extend(
            wrap_text_rows(
                &heading_text,
                text_column_count.saturating_sub(MODE_HEADING_PADDING_COLUMN_COUNT),
            )
            .into_iter()
            .map(|heading_row_text| KeybindingHintPopupRow::ModeHeading {
                heading_text: heading_row_text,
                is_current_mode,
            }),
        ),
        SectionHeading::Prefix { heading_text, .. } => rows.extend(
            wrap_text_rows(&heading_text, text_column_count)
                .into_iter()
                .map(|heading_row_text| KeybindingHintPopupRow::PrefixHeading {
                    heading_text: heading_row_text,
                }),
        ),
    }
}

/// Append the rows of `popup_bindings`, one section's bindings, in rows
/// `text_column_count` cells wide: in columns when one binding fits the
/// width whole, else in one column with its keys and its label wrapped
/// ([`build_keybinding_hint_popup_content`]).
fn append_binding_rows(
    rows: &mut Vec<KeybindingHintPopupRow>,
    popup_bindings: Vec<PopupBinding>,
    text_column_count: u16,
) {
    let widest_key_column_count = popup_bindings
        .iter()
        .map(|popup_binding| get_text_width(&popup_binding.key_text_pieces.concat()))
        .max()
        .unwrap_or(0);
    let widest_label_column_count = popup_bindings
        .iter()
        .map(|popup_binding| get_text_width(&popup_binding.action_label))
        .max()
        .unwrap_or(0);
    let whole_binding_column_count = widest_key_column_count
        .saturating_add(KEY_LABEL_GAP_COLUMN_COUNT)
        .saturating_add(widest_label_column_count);
    if whole_binding_column_count <= text_column_count {
        let binding_columns = BindingColumns {
            key_column_count: widest_key_column_count,
            binding_column_count: whole_binding_column_count,
        };
        let column_count = usize::from(
            (text_column_count + BINDING_COLUMN_GAP_COLUMN_COUNT)
                / (whole_binding_column_count + BINDING_COLUMN_GAP_COLUMN_COUNT),
        );
        let binding_row_count = popup_bindings.len().div_ceil(column_count);
        for binding_row_index in 0..binding_row_count {
            rows.push(KeybindingHintPopupRow::Bindings {
                binding_columns,
                binding_cells: popup_bindings
                    .iter()
                    .skip(binding_row_index)
                    .step_by(binding_row_count)
                    .map(|popup_binding| BindingCell {
                        key_text: popup_binding.key_text_pieces.concat(),
                        action_label: popup_binding.action_label.clone(),
                        is_prefix_key: popup_binding.is_prefix_key,
                    })
                    .collect(),
            });
        }
        return;
    }
    let key_column_count = widest_key_column_count
        .min(text_column_count.saturating_sub(KEY_LABEL_GAP_COLUMN_COUNT) / 2);
    let label_column_count =
        text_column_count.saturating_sub(key_column_count + KEY_LABEL_GAP_COLUMN_COUNT);
    let binding_columns = BindingColumns {
        key_column_count,
        binding_column_count: text_column_count,
    };
    for popup_binding in popup_bindings {
        let key_rows = wrap_word_rows_up_to(
            popup_binding.key_text_pieces.iter().map(String::as_str),
            "",
            key_column_count,
            usize::MAX,
        );
        let label_rows = wrap_text_rows(&popup_binding.action_label, label_column_count);
        let binding_row_count = key_rows.len().max(label_rows.len());
        let mut key_rows = key_rows.into_iter();
        let mut label_rows = label_rows.into_iter();
        for _ in 0..binding_row_count {
            rows.push(KeybindingHintPopupRow::Bindings {
                binding_columns,
                binding_cells: vec![BindingCell {
                    key_text: key_rows.next().unwrap_or_default(),
                    action_label: label_rows.next().unwrap_or_default(),
                    is_prefix_key: popup_binding.is_prefix_key,
                }],
            });
        }
    }
}

/// Append the section of the entries that continue `pending_chords` in
/// `keymap_hints`, headed `section_heading`, then the section of each listed
/// key that `prefix_key_sequences` holds after `pending_chords`, in binding
/// order. Appends nothing when no entry continues `pending_chords`.
fn append_key_sections(
    popup_sections: &mut Vec<PopupSection>,
    keymap_hints: &KeymapHints,
    prefix_key_sequences: &BTreeSet<Vec<KeyChord>>,
    mode_title: &str,
    section_heading: SectionHeading,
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
    let mut popup_bindings = Vec::new();
    let mut opened_prefixes: Vec<(Vec<KeyChord>, String)> = Vec::new();
    for modifier_group in &modifier_groups {
        let modifier_names = format_modifier_names(modifier_group.modifier_flags);
        for action_ribbon in &modifier_group.action_ribbons {
            let mut is_prefix_key = false;
            for key in &action_ribbon.keys {
                let mut prefix_chords = pending_chords.to_vec();
                prefix_chords.push(KeyChord::from_parts(modifier_group.modifier_flags, *key));
                if prefix_key_sequences.contains(&prefix_chords) {
                    is_prefix_key = true;
                    opened_prefixes.push((prefix_chords, action_ribbon.action_label.clone()));
                }
            }
            popup_bindings.push(PopupBinding {
                key_text_pieces: list_ribbon_key_text_pieces(&modifier_names, &action_ribbon.keys),
                action_label: action_ribbon.action_label.clone(),
                is_prefix_key,
            });
        }
    }
    popup_sections.push(PopupSection {
        section_heading,
        popup_bindings,
    });
    for (prefix_chords, prefix_label) in opened_prefixes {
        let heading_text = format!(
            "{mode_title} › {} {prefix_label}",
            format_chord_sequence_text(&prefix_chords)
        );
        append_key_sections(
            popup_sections,
            keymap_hints,
            prefix_key_sequences,
            mode_title,
            SectionHeading::Prefix {
                heading_text,
                prefix_chords: prefix_chords.clone(),
            },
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
pub(crate) fn format_chord_sequence_text(key_chords: &[KeyChord]) -> String {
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
