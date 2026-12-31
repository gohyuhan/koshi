//! The keybinding hint popup: where it sits, and the rows it lists.
//!
//! The popup fits its content: its widest row and its row count, plus one
//! blank column on each side of the text and the floating chrome, at most 80%
//! of the viewer's columns and 90% of its rows, centered. It draws the
//! floating chrome: a border ring with the title `Keybindings` and the close
//! button `✕` on its top border and the keys on its bottom border, around the
//! body rows.
//!
//! [`build_keybinding_hint_popup_content`] lists the keys of every mode it is
//! given, the current mode first. Each mode gives one section with the keys
//! of that mode in the hint bar's order, then one section per prefix key with
//! the keys that continue it. The popup also lists the keys the hint bar
//! leaves out, such as `Alt+/`. Each binding takes its own row: its keys in
//! the key column, which is as wide in every section, then its label.
//!
//! ```text
//! Normal  ● current
//! ────────────────────────────────────────
//! Ctrl+p   PANE
//! Alt+/    Toggle Keybinding Hint Popup
//!
//! Normal › Ctrl+p PANE
//! ←|↓|↑|→  Focus Pane
//! n        New Pane
//! ```

use std::collections::BTreeSet;

use koshi_core::geometry::{Rect, Size};
use koshi_core::key::KeyChord;

use crate::floating_chrome::{
    compute_floating_content_rect, compute_floating_frame_top, FLOATING_CHROME_SIZE,
};
use crate::notification::{wrap_text_rows, wrap_word_rows_up_to};
use crate::render::get_text_width;
use crate::snapshot::KeymapHints;
use crate::statusline_hints::{
    format_modifier_names, format_ribbon_key_text, group_hint_entries, list_hint_entries,
    list_ribbon_key_text_pieces, HintListing,
};

/// The title the popup's top border shows.
pub const KEYBINDING_HINT_POPUP_TITLE_TEXT: &str = "Keybindings";

/// The mark after the current mode's heading.
pub const CURRENT_MODE_MARK_TEXT: &str = "● current";

/// The share of the viewer's columns the popup takes at most, in percent.
const POPUP_WIDTH_PERCENT: u32 = 80;

/// The share of the viewer's rows the popup takes at most, in percent.
const POPUP_HEIGHT_PERCENT: u32 = 90;

/// The fewest columns the popup is drawn in.
const MIN_POPUP_COLUMN_COUNT: u16 = 10;

/// The fewest rows the popup is drawn in: the two border rows and one body
/// row.
const MIN_POPUP_ROW_COUNT: u16 = FLOATING_CHROME_SIZE.row_count + 1;

/// The blank cells of a body row around its text: one on each side.
const BODY_TEXT_PADDING_COLUMN_COUNT: u16 = 2;

/// The key column takes at most one part in this many of the text width.
const KEY_COLUMN_SHARE_DENOMINATOR: u16 = 3;

/// The blank cells between a binding's key column and its label.
pub(crate) const KEY_LABEL_GAP_COLUMN_COUNT: u16 = 2;

/// The blank cells between a mode heading and [`CURRENT_MODE_MARK_TEXT`].
pub(crate) const CURRENT_MODE_MARK_GAP_COLUMN_COUNT: u16 = 2;

/// Where the popup and its parts sit on the viewer's screen. Every rect counts
/// screen cells from the viewer's top-left cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeybindingHintPopupLayout {
    /// The popup's whole box, its border ring included.
    pub popup_rect: Rect,
    /// The cells the title may take. `None` when the top border has no room.
    pub title_rect: Option<Rect>,
    /// The close button `✕`. `None` when the top border has no room.
    pub close_button_rect: Option<Rect>,
    /// The rows the content shows in, at least one row tall.
    pub body_rect: Rect,
}

impl KeybindingHintPopupLayout {
    /// The cells of one body row that text takes: the body's columns less one
    /// blank column on each side. A `78`-column body gives `76`.
    #[must_use]
    pub fn get_text_column_count(&self) -> u16 {
        self.body_rect
            .size
            .column_count
            .saturating_sub(BODY_TEXT_PADDING_COLUMN_COUNT)
    }
}

/// The text width the popup takes at most on a viewer of `viewport_size`: the
/// text width of a popup of 80% of its columns, rounded down
/// ([`KeybindingHintPopupLayout::get_text_column_count`]). The content is built in
/// this width. `None` when the viewer has no room for the popup
/// ([`find_keybinding_hint_popup_layout`]).
///
/// A `100x30` viewer gives `76`. A `12x30` viewer gives `None`.
#[must_use]
pub fn compute_keybinding_hint_popup_text_column_count(viewport_size: Size) -> Option<u16> {
    let largest_popup_size = compute_largest_popup_size(viewport_size)?;
    Some(
        largest_popup_size
            .column_count
            .saturating_sub(FLOATING_CHROME_SIZE.column_count + BODY_TEXT_PADDING_COLUMN_COUNT),
    )
}

/// The popup's layout on a viewer of `viewport_size` for content of `content_size`
/// ([`KeybindingHintPopupContent::get_content_size`]), centered.
///
/// The popup takes the content's columns plus the two blank text columns and
/// the two border columns, and the content's rows plus the two border rows.
/// It takes at least 10 columns and 3 rows, and at most 80% of the viewer's
/// columns and 90% of its rows, each rounded down. `None` when that largest box
/// is narrower than 10 columns or shorter than 3 rows.
///
/// A `100x30` viewer with `40x12` content gives `popup_rect` `(28, 8)` `44x14`
/// and `body_rect` `(29, 9)` `42x12`. With `200x80` content it gives
/// `popup_rect` `(10, 1)` `80x27`. A `12x30` viewer gives `None`.
#[must_use]
pub fn find_keybinding_hint_popup_layout(
    viewport_size: Size,
    content_size: Size,
) -> Option<KeybindingHintPopupLayout> {
    let largest_popup_size = compute_largest_popup_size(viewport_size)?;
    let popup_size = Size {
        column_count: content_size
            .column_count
            .saturating_add(FLOATING_CHROME_SIZE.column_count + BODY_TEXT_PADDING_COLUMN_COUNT)
            .clamp(MIN_POPUP_COLUMN_COUNT, largest_popup_size.column_count),
        row_count: content_size
            .row_count
            .saturating_add(FLOATING_CHROME_SIZE.row_count)
            .clamp(MIN_POPUP_ROW_COUNT, largest_popup_size.row_count),
    };
    let popup_rect = Rect::from_origin_and_size(
        viewport_size.compute_centered_origin(popup_size),
        popup_size,
    );
    let frame_top = compute_floating_frame_top(popup_rect);
    Some(KeybindingHintPopupLayout {
        popup_rect,
        title_rect: frame_top.title_rect,
        close_button_rect: frame_top.close_button_rect,
        body_rect: compute_floating_content_rect(popup_rect),
    })
}

/// The largest popup on a viewer of `viewport_size`: 80% of its columns and 90% of
/// its rows, each rounded down. `None` when that box is narrower than 10 columns
/// or shorter than 3 rows.
fn compute_largest_popup_size(viewport_size: Size) -> Option<Size> {
    let largest_popup_size = Size {
        column_count: scale_cell_count(viewport_size.column_count, POPUP_WIDTH_PERCENT),
        row_count: scale_cell_count(viewport_size.row_count, POPUP_HEIGHT_PERCENT),
    };
    if largest_popup_size.column_count < MIN_POPUP_COLUMN_COUNT
        || largest_popup_size.row_count < MIN_POPUP_ROW_COUNT
    {
        return None;
    }
    Some(largest_popup_size)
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
    /// The cells of the key column of every binding row. Each label starts
    /// this many cells plus two after the text's first cell.
    pub key_column_count: u16,
    /// The cells the text of the widest row takes.
    pub content_column_count: u16,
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

    /// The cells the content takes: `content_column_count` columns, and one
    /// row per row, at most `u16::MAX` rows. The popup fits this size
    /// ([`find_keybinding_hint_popup_layout`]).
    #[must_use]
    pub fn get_content_size(&self) -> Size {
        Size {
            column_count: self.content_column_count,
            row_count: u16::try_from(self.rows.len()).unwrap_or(u16::MAX),
        }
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
    /// One row of the heading of a mode's first section: the mode's name in
    /// title case, `Normal`.
    ModeHeading {
        /// The heading text on this row. Empty on a row that holds only the
        /// current mode mark.
        heading_text: String,
        /// The text of [`CURRENT_MODE_MARK_TEXT`] on this row, after the heading
        /// text: the whole mark on one row of the first mode's heading, or one
        /// wrapped row of it on a row with no heading text. Empty on every
        /// other row.
        current_mode_mark_text: String,
    },
    /// The rule under a mode heading, across the text width.
    HeadingRule,
    /// One row of the heading of a section that lists the keys after a
    /// prefix key: `Normal › Ctrl+p PANE`, as `path_text` then
    /// `heading_text`.
    PrefixHeading {
        /// The start of the row that holds the mode's name and the `›` after
        /// it: `Normal ›` on the first row. Empty on a row past them.
        path_text: String,
        /// The rest of the row: ` Ctrl+p PANE`.
        heading_text: String,
    },
    /// One row of one binding: its keys in the key column and its label
    /// after them, or one wrapped row of them.
    Binding {
        /// The keys with their modifiers: `Ctrl+p`, `←|↓|↑|→`, `Shift+Tab`.
        /// Empty on a wrapped row past the last row of the keys.
        key_text: String,
        /// The action label, or the prefix label: `New Pane`, `PANE`, `+3`.
        /// Empty on a wrapped row past the last row of the label.
        action_label: String,
        /// Whether a key of the binding opens longer bindings, listed in a
        /// section of their own.
        is_prefix_key: bool,
    },
    /// The blank row between two sections.
    Blank,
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
    /// A mode's first section, titled with the mode's name: `Normal`.
    Mode {
        /// The heading text.
        heading_text: String,
        /// Whether the section is the first mode's, whose heading ends with
        /// [`CURRENT_MODE_MARK_TEXT`].
        is_current_mode: bool,
    },
    /// The section of the keys after a prefix key, titled
    /// `Normal › Ctrl+p PANE`.
    Prefix {
        /// The heading text.
        heading_text: String,
        /// The start of the heading text that names the mode: `Normal › `.
        path_text: String,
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
/// 1. A section headed with the mode's name in title case, followed by
///    [`CURRENT_MODE_MARK_TEXT`] on the first mode, and a rule row. It lists
///    the entries of every binding with no key pressed, the keys the hint bar
///    leaves out included: one binding per ribbon, the modifier groups in the
///    hint bar's order.
/// 2. For each key of that section that opens longer bindings, in binding
///    order, a section headed `<mode> › <keys> <label>` that lists the
///    entries after that key, then the sections of the keys it opens in turn.
///
/// A blank row separates two sections. A mode with no binding gives no
/// section. The content records the first row of each prefix section
/// ([`KeybindingHintPopupContent::find_prefix_section_row_index`]).
///
/// Headings wrap at their spaces in `text_column_count` cells
/// ([`wrap_text_rows`]). The current mode mark follows the heading's last row
/// two cells after its text, or takes rows of its own, wrapped the same way,
/// when it does not fit there.
///
/// Every binding takes its own rows. The key column is as wide in every
/// section: the widest key text of the content, at most a third of
/// `text_column_count`, rounded down. The label starts two cells after it
/// and takes the rest of the width. The keys wrap after a modifier prefix or
/// a key name, and the label at its spaces. A word or a key name wider than
/// its column is cut between two graphemes. A binding takes one row per
/// wrapped row of the taller of the two.
///
/// Example: `normal` with `<C-p> n` bound to `core:new-pane` gives the
/// heading `Normal` with the current mode mark, a rule row, the binding
/// `Ctrl+p` `PANE`, a blank row, the heading `Normal › Ctrl+p PANE` and the
/// binding `n` `New Pane`. In 15 cells, a key column of 5 cells gives
/// `PageUp|PageDown` with `Move` the rows `PageU` `Move`, `p|`, `PageD` and
/// `own`.
#[must_use]
pub fn build_keybinding_hint_popup_content(
    mode_keymap_hints: &[(&str, &KeymapHints)],
    text_column_count: u16,
) -> KeybindingHintPopupContent {
    let mut mode_sections: Vec<(&str, PopupSection)> = Vec::new();
    for (mode_index, (mode_keymap_name, keymap_hints)) in mode_keymap_hints.iter().enumerate() {
        let mode_title = format_mode_title(mode_keymap_name);
        let prefix_key_sequences = list_prefix_key_sequences(keymap_hints);
        let mut popup_sections = Vec::new();
        append_key_sections(
            &mut popup_sections,
            keymap_hints,
            &prefix_key_sequences,
            &mode_title,
            SectionHeading::Mode {
                heading_text: mode_title.clone(),
                is_current_mode: mode_index == 0,
            },
            &[],
        );
        mode_sections.extend(
            popup_sections
                .into_iter()
                .map(|popup_section| (*mode_keymap_name, popup_section)),
        );
    }

    let widest_key_column_count = mode_sections
        .iter()
        .flat_map(|(_, popup_section)| &popup_section.popup_bindings)
        .map(|popup_binding| get_text_width(&popup_binding.key_text_pieces.concat()))
        .max()
        .unwrap_or(0);
    let key_column_count =
        widest_key_column_count.min(text_column_count / KEY_COLUMN_SHARE_DENOMINATOR);

    let mut rows = Vec::new();
    let mut prefix_section_starts = Vec::new();
    for (mode_keymap_name, popup_section) in mode_sections {
        if !rows.is_empty() {
            rows.push(KeybindingHintPopupRow::Blank);
        }
        if let SectionHeading::Prefix { prefix_chords, .. } = &popup_section.section_heading {
            prefix_section_starts.push(PrefixSectionStart {
                mode_keymap_name: mode_keymap_name.to_owned(),
                prefix_chords: prefix_chords.clone(),
                heading_row_index: rows.len(),
            });
        }
        append_heading_rows(&mut rows, popup_section.section_heading, text_column_count);
        append_binding_rows(
            &mut rows,
            popup_section.popup_bindings,
            key_column_count,
            text_column_count,
        );
    }
    let content_column_count = rows
        .iter()
        .map(|popup_row| measure_row_column_count(popup_row, key_column_count))
        .max()
        .unwrap_or(0);
    KeybindingHintPopupContent {
        rows,
        prefix_section_starts,
        key_column_count,
        content_column_count,
    }
}

/// The cells the text of `popup_row` takes, with bindings in a key column of
/// `key_column_count` cells:
///
/// - a mode heading: its text, then the two-cell gap and its current mode
///   mark text when the row has one, or the mark text alone on a row with no
///   heading text;
/// - a prefix heading: its path text and its heading text;
/// - a binding: the key column, the two-cell gap and its label, or its keys
///   alone on a row with no label;
/// - a rule row and a blank row: `0`.
///
/// Example: the binding `Ctrl+p` `PANE` in a key column of 9 cells takes 15.
fn measure_row_column_count(popup_row: &KeybindingHintPopupRow, key_column_count: u16) -> u16 {
    match popup_row {
        KeybindingHintPopupRow::ModeHeading {
            heading_text,
            current_mode_mark_text,
        } => {
            let heading_column_count = get_text_width(heading_text);
            if current_mode_mark_text.is_empty() {
                return heading_column_count;
            }
            let mark_column_count = get_text_width(current_mode_mark_text);
            if heading_text.is_empty() {
                return mark_column_count;
            }
            heading_column_count
                .saturating_add(CURRENT_MODE_MARK_GAP_COLUMN_COUNT)
                .saturating_add(mark_column_count)
        }
        KeybindingHintPopupRow::PrefixHeading {
            path_text,
            heading_text,
        } => get_text_width(path_text).saturating_add(get_text_width(heading_text)),
        KeybindingHintPopupRow::Binding {
            key_text,
            action_label,
            ..
        } => {
            if action_label.is_empty() {
                return get_text_width(key_text);
            }
            key_column_count
                .saturating_add(KEY_LABEL_GAP_COLUMN_COUNT)
                .saturating_add(get_text_width(action_label))
        }
        KeybindingHintPopupRow::HeadingRule | KeybindingHintPopupRow::Blank => 0,
    }
}

/// Append the rows of `section_heading` wrapped at its spaces in
/// `text_column_count` cells.
///
/// A mode heading's rows come first. On the first mode, the current mode mark
/// follows the last of them when its text, the two-cell gap and the mark fit
/// `text_column_count`. Else the mark takes rows of its own after them,
/// wrapped at its space: in 6 cells, `●`, `curren` and `t`. A rule
/// row follows. Each row of a prefix heading splits into the start that holds
/// `<mode> ›` and the rest: in 10 cells, `Pane Placement › Ctrl+p PANE`
/// gives `Pane` and ``, `Placement` and ``, `›` and ` Ctrl+p`, and `` and
/// `PANE`.
fn append_heading_rows(
    rows: &mut Vec<KeybindingHintPopupRow>,
    section_heading: SectionHeading,
    text_column_count: u16,
) {
    match section_heading {
        SectionHeading::Mode {
            heading_text,
            is_current_mode,
        } => {
            let mut heading_rows: Vec<KeybindingHintPopupRow> =
                wrap_text_rows(&heading_text, text_column_count)
                    .into_iter()
                    .map(|heading_row_text| KeybindingHintPopupRow::ModeHeading {
                        heading_text: heading_row_text,
                        current_mode_mark_text: String::new(),
                    })
                    .collect();
            if is_current_mode {
                let mark_column_count = get_text_width(CURRENT_MODE_MARK_TEXT);
                match heading_rows.last_mut() {
                    Some(KeybindingHintPopupRow::ModeHeading {
                        heading_text,
                        current_mode_mark_text,
                    }) if get_text_width(heading_text)
                        .saturating_add(CURRENT_MODE_MARK_GAP_COLUMN_COUNT)
                        .saturating_add(mark_column_count)
                        <= text_column_count =>
                    {
                        *current_mode_mark_text = CURRENT_MODE_MARK_TEXT.to_owned();
                    }
                    _ => heading_rows.extend(
                        wrap_text_rows(CURRENT_MODE_MARK_TEXT, text_column_count)
                            .into_iter()
                            .map(|mark_row_text| KeybindingHintPopupRow::ModeHeading {
                                heading_text: String::new(),
                                current_mode_mark_text: mark_row_text,
                            }),
                    ),
                }
            }
            rows.extend(heading_rows);
            rows.push(KeybindingHintPopupRow::HeadingRule);
        }
        SectionHeading::Prefix {
            heading_text,
            path_text,
            ..
        } => {
            let mut unplaced_path_character_count = path_text
                .chars()
                .filter(|path_character| *path_character != ' ')
                .count();
            for heading_row_text in wrap_text_rows(&heading_text, text_column_count) {
                let mut path_byte_count = 0;
                for (byte_index, row_character) in heading_row_text.char_indices() {
                    if unplaced_path_character_count == 0 {
                        break;
                    }
                    if row_character != ' ' {
                        unplaced_path_character_count -= 1;
                    }
                    path_byte_count = byte_index + row_character.len_utf8();
                }
                let (path_row_text, heading_row_rest_text) =
                    heading_row_text.split_at(path_byte_count);
                rows.push(KeybindingHintPopupRow::PrefixHeading {
                    path_text: path_row_text.to_owned(),
                    heading_text: heading_row_rest_text.to_owned(),
                });
            }
        }
    }
}

/// Append one binding of `popup_bindings` after another, in rows
/// `text_column_count` cells wide with a key column of `key_column_count`
/// cells: the keys wrapped in the key column, the label wrapped in the rest
/// of the row after the two-cell gap, one row per wrapped row of the taller
/// of the two ([`build_keybinding_hint_popup_content`]).
fn append_binding_rows(
    rows: &mut Vec<KeybindingHintPopupRow>,
    popup_bindings: Vec<PopupBinding>,
    key_column_count: u16,
    text_column_count: u16,
) {
    let label_column_count =
        text_column_count.saturating_sub(key_column_count + KEY_LABEL_GAP_COLUMN_COUNT);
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
            rows.push(KeybindingHintPopupRow::Binding {
                key_text: key_rows.next().unwrap_or_default(),
                action_label: label_rows.next().unwrap_or_default(),
                is_prefix_key: popup_binding.is_prefix_key,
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
        let path_text = format!("{mode_title} › ");
        let heading_text = format!(
            "{path_text}{} {prefix_label}",
            format_chord_sequence_text(&prefix_chords)
        );
        append_key_sections(
            popup_sections,
            keymap_hints,
            prefix_key_sequences,
            mode_title,
            SectionHeading::Prefix {
                heading_text,
                path_text,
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
