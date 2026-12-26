//! Finding the link that a program printed as plain text under one cell of a
//! pane: a URL, or a file path with an optional line and column.
//!
//! The text around the cell is read up to the nearest whitespace on each side,
//! across soft wraps, and at most [`MAX_HYPERLINK_URI_BYTE_COUNT`] cells on each
//! side. A URL that covers the cell wins over a file path.
//!
//! Example: a cell in `src/main.rs:42:7:` gives the file path `src/main.rs`,
//! line 42, column 7.

use std::num::NonZeroU32;

use koshi_core::text::remove_refused_characters;

use super::TextView;
use crate::grid::state::Cell;
use crate::state::MAX_HYPERLINK_URI_BYTE_COUNT;

#[cfg(test)]
mod tests;

/// The text a plain URL starts with.
const PLAIN_URL_PREFIXES: [&str; 3] = ["http://", "https://", "file://"];

/// What the plain text under a cell names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LinkText {
    /// A URL that starts with `http://`, `https://` or `file://`, at most
    /// [`MAX_HYPERLINK_URI_BYTE_COUNT`] bytes long.
    Url(String),
    /// One or two readings of the text as a file path, the most likely first.
    /// Nothing here says that a file exists.
    FilePaths(Vec<FilePathText>),
}

/// One reading of a text as a file path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilePathText {
    /// The path as the program printed it, without its line and column.
    pub path_text: String,
    /// The line number after the path, counted from 1.
    pub line_number: Option<NonZeroU32>,
    /// The column number after the line number, counted from 1. `None`
    /// whenever `line_number` is `None`.
    pub column_number: Option<NonZeroU32>,
}

/// The text around one clicked cell, and the byte index in it of that cell's own
/// text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClickedText {
    /// The text, across soft wraps.
    text: String,
    /// Where the text of the clicked cell starts in `text`.
    clicked_byte_index: usize,
    /// The character of the cell that ended the text on its left. `None` at the
    /// start of the logical line.
    character_before: Option<char>,
    /// The character of the cell that ended the text on its right. `None` at
    /// the end of the logical line.
    character_after: Option<char>,
}

impl TextView<'_> {
    /// The URL or the file path that covers the cell at
    /// `row_index`/`column_index`, or `None` when the row is gone, the cell is
    /// blank, or its text names neither.
    ///
    /// `has_windows_paths` says that a `\` separates folders and that a path
    /// may start with a drive, such as `C:\src\main.rs:42`.
    ///
    /// Example: every cell of `https://example.com/a_(b)` in
    /// `(see https://example.com/a_(b)).` gives that URL, and the cell of the
    /// last `.` gives `None`.
    #[must_use]
    pub fn find_link_text(
        &self,
        row_index: u64,
        column_index: u16,
        has_windows_paths: bool,
    ) -> Option<LinkText> {
        let ClickedText {
            text: unspaced_text,
            clicked_byte_index,
            ..
        } = self.read_text_around(self.find_glyph_position(row_index, column_index)?, |cell| {
            !cell.get_character().is_whitespace()
        })?;
        if let Some(url) = find_url_at(&unspaced_text, clicked_byte_index) {
            return Some(LinkText::Url(url.to_string()));
        }
        let file_paths = list_file_paths_at(&unspaced_text, clicked_byte_index, has_windows_paths);
        (!file_paths.is_empty()).then_some(LinkText::FilePaths(file_paths))
    }

    /// The text around the cell at `row_index`/`column_index` whose cells all
    /// have that cell's style: its colors, its attributes and its link. Blanks
    /// are part of it. `None` when the row is gone.
    ///
    /// Example: in `see main.rs` with `main.rs` in red, every cell of
    /// `main.rs` gives `main.rs`.
    #[must_use]
    pub fn read_clicked_text(&self, row_index: u64, column_index: u16) -> Option<ClickedText> {
        let clicked_position = self.find_glyph_position(row_index, column_index)?;
        let clicked_style = self.read_cell(clicked_position.0, clicked_position.1, |cell| {
            cell.get_style()
        })?;
        self.read_text_around(clicked_position, |cell| cell.get_style() == clicked_style)
    }

    /// The cell whose glyph stands at `row_index`/`column_index`: the cell
    /// itself, or the glyph before a cell that holds layout.
    fn find_glyph_position(&self, row_index: u64, column_index: u16) -> Option<(u64, u16)> {
        if self.is_layout_cell(row_index, column_index) {
            self.find_previous_text_cell(row_index, column_index)
        } else {
            Some((row_index, column_index))
        }
    }

    /// The text of the cell at `clicked_position`, a row and a column, and of
    /// the cells on each side of it up to the first one that `is_wanted_cell`
    /// refuses. `None` when the row is gone or the cell itself is refused.
    fn read_text_around(
        &self,
        clicked_position: (u64, u16),
        is_wanted_cell: impl Fn(&Cell) -> bool,
    ) -> Option<ClickedText> {
        let read_wanted_text = |cell_position: (u64, u16)| {
            self.read_cell(cell_position.0, cell_position.1, |cell| {
                if !is_wanted_cell(cell) {
                    return Err(cell.get_character());
                }
                let mut cell_text = String::from(cell.get_character());
                cell_text.extend(cell.list_combining_characters());
                Ok(cell_text)
            })
        };
        let clicked_cell_text = read_wanted_text(clicked_position)?.ok()?;

        let mut cell_texts_before = Vec::new();
        let mut character_before = None;
        let mut cell_position = clicked_position;
        while cell_texts_before.len() < MAX_HYPERLINK_URI_BYTE_COUNT {
            let Some(previous_position) =
                self.find_previous_text_cell(cell_position.0, cell_position.1)
            else {
                break;
            };
            match read_wanted_text(previous_position) {
                Some(Ok(cell_text)) => cell_texts_before.push(cell_text),
                Some(Err(refused_character)) => {
                    character_before = Some(refused_character);
                    break;
                }
                None => break,
            }
            cell_position = previous_position;
        }
        let mut text: String = cell_texts_before.into_iter().rev().collect();
        let clicked_byte_index = text.len();
        text.push_str(&clicked_cell_text);

        let mut character_after = None;
        cell_position = clicked_position;
        for _ in 0..MAX_HYPERLINK_URI_BYTE_COUNT {
            let Some(next_position) = self.find_next_text_cell(cell_position.0, cell_position.1)
            else {
                break;
            };
            match read_wanted_text(next_position) {
                Some(Ok(cell_text)) => text.push_str(&cell_text),
                Some(Err(refused_character)) => {
                    character_after = Some(refused_character);
                    break;
                }
                None => break,
            }
            cell_position = next_position;
        }
        Some(ClickedText {
            text,
            clicked_byte_index,
            character_before,
            character_after,
        })
    }
}

impl ClickedText {
    /// Whether this text shows `file_name` as the name of the clicked file:
    ///
    /// - the whole name stands in the text, and no letter, digit, `_` or `-`
    ///   touches it. No `.` stands before it, and none that starts another
    ///   extension stands after it;
    /// - the click is on the name, on the folders written before it, or on the
    ///   line and the column after it;
    /// - the name holds no character that
    ///   [`remove_refused_characters`]
    ///   removes, and no two blanks in a row.
    ///
    /// Example: a click on `src` in `src/main.rs:42` shows `main.rs`. A click on
    /// `report.pdf` shows `report.pdf`, and neither `pdf` nor `run.sh`.
    #[must_use]
    pub fn has_file_name(&self, file_name: &str) -> bool {
        let has_two_blanks_in_a_row =
            file_name
                .chars()
                .zip(file_name.chars().skip(1))
                .any(|(character, next_character)| {
                    character.is_whitespace() && next_character.is_whitespace()
                });
        !file_name.is_empty()
            && !has_two_blanks_in_a_row
            && remove_refused_characters(file_name) == file_name
            && self
                .text
                .match_indices(file_name)
                .any(|(name_start, _)| self.is_clicked_name(name_start, file_name.len()))
    }

    /// Whether the `name_byte_count` bytes at `name_start` are a whole file name
    /// that the click is on, as [`has_file_name`](Self::has_file_name) states.
    fn is_clicked_name(&self, name_start: usize, name_byte_count: usize) -> bool {
        let is_name_character =
            |character: char| character.is_alphanumeric() || matches!(character, '_' | '-');
        let text_before = &self.text[..name_start];
        let text_after = &self.text[name_start + name_byte_count..];

        let is_name_start = text_before
            .chars()
            .next_back()
            .or(self.character_before)
            .is_none_or(|character| character != '.' && !is_name_character(character));
        let mut characters_after = text_after.chars().chain(self.character_after);
        let is_name_end = match characters_after.next() {
            Some('.') => !characters_after.next().is_some_and(is_name_character),
            Some(character) => !is_name_character(character),
            None => true,
        };

        let path_start = if text_before.ends_with(['/', '\\']) {
            text_before
                .rfind(|character: char| {
                    character.is_whitespace()
                        || matches!(character, '<' | '>' | '"' | '\'' | '`' | '|' | ',' | ';')
                })
                .map_or(0, |separator_index| separator_index + 1)
        } else {
            name_start
        };
        let location_byte_count = text_after
            .find(|character: char| character != ':' && !character.is_ascii_digit())
            .unwrap_or(text_after.len());
        let path_end = name_start + name_byte_count + location_byte_count;

        is_name_start && is_name_end && (path_start..path_end).contains(&self.clicked_byte_index)
    }
}

/// The plain URL of `unspaced_text` that covers the byte
/// `clicked_byte_index`. A URL starts with one of [`PLAIN_URL_PREFIXES`], at
/// the start of the text or after a character that is not an ASCII letter or
/// digit. It ends before the first character [`is_url_character`] refuses, less
/// its closing punctuation ([`trim_closing_punctuation`]).
fn find_url_at(unspaced_text: &str, clicked_byte_index: usize) -> Option<&str> {
    let mut search_start = 0;
    for (url_start, _) in unspaced_text.char_indices() {
        if url_start > clicked_byte_index {
            break;
        }
        let url_and_rest = &unspaced_text[url_start..];
        let is_inside_word = unspaced_text[..url_start]
            .ends_with(|previous_character: char| previous_character.is_ascii_alphanumeric());
        if url_start < search_start
            || is_inside_word
            || !PLAIN_URL_PREFIXES
                .iter()
                .any(|url_prefix| url_and_rest.starts_with(url_prefix))
        {
            continue;
        }
        let url_run_byte_count = url_and_rest
            .find(|character| !is_url_character(character))
            .unwrap_or(url_and_rest.len());
        let url = trim_closing_punctuation(&url_and_rest[..url_run_byte_count]);
        if clicked_byte_index < url_start + url.len() {
            return (url.len() <= MAX_HYPERLINK_URI_BYTE_COUNT).then_some(url);
        }
        search_start = url_start + url_run_byte_count;
    }
    None
}

/// Whether a plain URL may hold `character`: U+0021 to U+007E, other than
/// `<`, `>`, `"`, `'`, `` ` ``, `{`, `}`, `|`, `\` and `^`.
fn is_url_character(character: char) -> bool {
    character.is_ascii_graphic()
        && !matches!(
            character,
            '<' | '>' | '"' | '\'' | '`' | '{' | '}' | '|' | '\\' | '^'
        )
}

/// `link_text` without the punctuation that closes the sentence around it: a
/// last `.`, `,`, `:`, `;`, `!` or `?`, a last `)` while the text holds more `)`
/// than `(`, and a last `]` while it holds more `]` than `[`, until none is
/// left.
///
/// Example: `https://example.com/a_(b)).` gives `https://example.com/a_(b)`.
fn trim_closing_punctuation(link_text: &str) -> &str {
    let mut unmatched_parenthesis_count = link_text
        .matches(')')
        .count()
        .saturating_sub(link_text.matches('(').count());
    let mut unmatched_bracket_count = link_text
        .matches(']')
        .count()
        .saturating_sub(link_text.matches('[').count());
    link_text.trim_end_matches(|last_character: char| match last_character {
        '.' | ',' | ':' | ';' | '!' | '?' => true,
        ')' if unmatched_parenthesis_count > 0 => {
            unmatched_parenthesis_count -= 1;
            true
        }
        ']' if unmatched_bracket_count > 0 => {
            unmatched_bracket_count -= 1;
            true
        }
        _ => false,
    })
}

/// The readings of `unspaced_text` as a file path that cover the byte
/// `clicked_byte_index`, the most likely first:
///
/// 1. the text before its first `:`, with the line and the column after it.
///    The `:` of a drive does not count when `has_windows_paths` is `true`;
/// 2. the whole text.
///
/// The text ends at a quote, `<`, `>` or `|` on each side. One bracket pair
/// around it and its closing punctuation are not part of it. Only a reading
/// that [`is_path_like`] accepts is listed.
///
/// Example: `src/main.rs:42:fn` with the click on `main` gives `src/main.rs` at
/// line 42, then `src/main.rs:42:fn`.
fn list_file_paths_at(
    unspaced_text: &str,
    clicked_byte_index: usize,
    has_windows_paths: bool,
) -> Vec<FilePathText> {
    let is_text_end = |character| matches!(character, '<' | '>' | '"' | '\'' | '`' | '|');
    let text_start = unspaced_text[..clicked_byte_index]
        .rfind(is_text_end)
        .map_or(0, |end_character_index| end_character_index + 1);
    let text_end = unspaced_text[clicked_byte_index..]
        .find(is_text_end)
        .map_or(unspaced_text.len(), |byte_count| {
            clicked_byte_index + byte_count
        });
    let enclosed_text = trim_closing_punctuation(&unspaced_text[text_start..text_end]);
    let unbracketed_text = strip_opening_bracket(enclosed_text);
    let whole_text = trim_closing_punctuation(unbracketed_text);
    let whole_text_start = text_start + enclosed_text.len() - unbracketed_text.len();
    let Some(clicked_byte_offset) = clicked_byte_index
        .checked_sub(whole_text_start)
        .filter(|clicked_byte_offset| *clicked_byte_offset < whole_text.len())
    else {
        return Vec::new();
    };

    let mut file_paths = Vec::new();
    let (located_path, located_path_byte_count) = parse_located_path(whole_text, has_windows_paths);
    if clicked_byte_offset < located_path_byte_count {
        file_paths.push(located_path);
    }
    if file_paths
        .iter()
        .all(|file_path| file_path.path_text != whole_text)
    {
        file_paths.push(FilePathText {
            path_text: whole_text.to_string(),
            line_number: None,
            column_number: None,
        });
    }
    file_paths.retain(|file_path| is_path_like(&file_path.path_text, has_windows_paths));
    file_paths
}

/// `enclosed_text` without its first character, when that is a `(` or `[` whose
/// closing bracket ends the text or is missing from it. Every other text comes
/// back as it is.
///
/// Example: `(src/main.rs:42)` gives `src/main.rs:42)`, and
/// `(group)/page.tsx` stays.
fn strip_opening_bracket(enclosed_text: &str) -> &str {
    for (opening_bracket, closing_bracket) in [('(', ')'), ('[', ']')] {
        let Some(text_after_bracket) = enclosed_text.strip_prefix(opening_bracket) else {
            continue;
        };
        if enclosed_text.ends_with(closing_bracket)
            || enclosed_text.matches(opening_bracket).count()
                > enclosed_text.matches(closing_bracket).count()
        {
            return text_after_bracket;
        }
    }
    enclosed_text
}

/// The path before the first `:` of `path_and_location` with the line and the
/// column after it, and how many bytes of the text the three cover. A number
/// is 1 to 4294967295 in decimal digits. A text with no `:` is all path.
///
/// Example: `src/main.rs:42:7` gives `src/main.rs`, 42 and 7, and 16 bytes.
fn parse_located_path(path_and_location: &str, has_windows_paths: bool) -> (FilePathText, usize) {
    let drive_byte_count = if has_windows_paths
        && path_and_location.starts_with(|character: char| character.is_ascii_alphabetic())
        && path_and_location[1..].starts_with(':')
    {
        2
    } else {
        0
    };
    let path_byte_count = path_and_location[drive_byte_count..]
        .find(':')
        .map_or(path_and_location.len(), |byte_count| {
            drive_byte_count + byte_count
        });
    let mut covered_byte_count = path_byte_count;
    let mut location_numbers = path_and_location[path_byte_count..]
        .split(':')
        .skip(1)
        .map_while(|number_text| {
            let location_number = parse_location_number(number_text)?;
            Some((location_number, number_text.len() + 1))
        })
        .take(2);
    let mut take_location_number = || {
        let (location_number, number_byte_count) = location_numbers.next()?;
        covered_byte_count += number_byte_count;
        Some(location_number)
    };
    let line_number = take_location_number();
    let column_number = take_location_number();
    (
        FilePathText {
            path_text: path_and_location[..path_byte_count].to_string(),
            line_number,
            column_number,
        },
        covered_byte_count,
    )
}

/// The number `number_text` holds in decimal digits alone, or `None` for any
/// other text, for `0`, and for a number over 4294967295.
fn parse_location_number(number_text: &str) -> Option<NonZeroU32> {
    if !number_text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    number_text.parse().ok()
}

/// Whether `path_text` reads as a file path: it holds a `/`, or a `\` when
/// `has_windows_paths` is `true`, or it ends in `.` and an extension of ASCII
/// letters and digits with at least one letter.
///
/// Example: `src/lib`, `main.rs` and `clip.mp4` do. `main`, `1.5` and `etc.`
/// do not.
fn is_path_like(path_text: &str, has_windows_paths: bool) -> bool {
    if path_text.contains('/') || (has_windows_paths && path_text.contains('\\')) {
        return true;
    }
    path_text.rsplit_once('.').is_some_and(|(_, extension)| {
        extension.bytes().all(|byte| byte.is_ascii_alphanumeric())
            && extension.bytes().any(|byte| byte.is_ascii_alphabetic())
    })
}
