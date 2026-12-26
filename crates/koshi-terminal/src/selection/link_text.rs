//! Finding the link that a program printed as plain text under one cell of a
//! pane: a URL, or a file path with an optional line and column.
//!
//! The text around the cell is read across soft wraps, at most
//! [`MAX_HYPERLINK_URI_BYTE_COUNT`] cells on each side. A URL that covers the cell
//! wins over a file path. A path that holds blanks is read whole when quotes stand
//! around it, or a `\` before each blank.
//!
//! Example: a cell in `src/main.rs:42:7:` gives the file path `src/main.rs`,
//! line 42, column 7. A cell of `report` in `"/work/my report.pdf"` gives
//! `/work/my report.pdf`.

use std::num::NonZeroU32;
use std::ops::Range;

use super::TextView;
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
    /// The readings of the text as a file path, the most likely first.
    /// Nothing here says that a file exists.
    FilePaths(Vec<FilePathText>),
}

/// One reading of a text as a file path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilePathText {
    /// The path as the program printed it, without its quotes, its line and its
    /// column. A `\` before a blank is part of it.
    pub path_text: String,
    /// The line number after the path, counted from 1.
    pub line_number: Option<NonZeroU32>,
    /// The column number after the line number, counted from 1. `None`
    /// whenever `line_number` is `None`.
    pub column_number: Option<NonZeroU32>,
}

/// A part of a logical line, and the byte index in it of one cell's own text.
struct LineText {
    /// The text, across soft wraps.
    text: String,
    /// Where the text of the cell starts in `text`.
    cell_byte_index: usize,
}

impl TextView<'_> {
    /// The URL or the file path that covers the cell at
    /// `row_index`/`column_index`, or `None` when the row is gone, the cell is
    /// blank, or its text names neither.
    ///
    /// The URL is read from the word that holds the cell. The file paths are
    /// read from the quoted text that holds the cell, then from the word.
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
        let LineText {
            text: line_text,
            cell_byte_index,
        } = self.read_line_text_around(row_index, column_index)?;
        let word_range = find_word_range(&line_text, cell_byte_index, has_windows_paths)?;
        let word_byte_index = cell_byte_index - word_range.start;
        let word = &line_text[word_range];
        if let Some(url) = find_url_at(word, word_byte_index) {
            return Some(LinkText::Url(url.to_string()));
        }
        let mut file_paths = Vec::new();
        for (quoted_text, quoted_byte_index) in list_quoted_texts_at(&line_text, cell_byte_index) {
            file_paths.extend(list_path_readings(
                quoted_text,
                quoted_byte_index,
                has_windows_paths,
            ));
        }
        file_paths.extend(list_file_paths_at(word, word_byte_index, has_windows_paths));
        (!file_paths.is_empty()).then_some(LinkText::FilePaths(file_paths))
    }

    /// The text of the cell at `row_index`/`column_index`, and of at most
    /// [`MAX_HYPERLINK_URI_BYTE_COUNT`] cells of its logical line on each side. A
    /// cell that holds layout stands for the glyph before it. `None` when the
    /// row is gone.
    fn read_line_text_around(&self, row_index: u64, column_index: u16) -> Option<LineText> {
        let cell_position = if self.is_layout_cell(row_index, column_index) {
            self.find_previous_text_cell(row_index, column_index)?
        } else {
            (row_index, column_index)
        };
        let read_cell_text = |(row_index, column_index): (u64, u16)| {
            self.read_cell(row_index, column_index, |cell| {
                let mut cell_text = String::from(cell.get_character());
                cell_text.extend(cell.list_combining_characters());
                cell_text
            })
        };
        let list_cell_texts = |find_next_position: &dyn Fn((u64, u16)) -> Option<(u64, u16)>| {
            std::iter::successors(find_next_position(cell_position), |text_position| {
                find_next_position(*text_position)
            })
            .take(MAX_HYPERLINK_URI_BYTE_COUNT)
            .map_while(read_cell_text)
            .collect::<Vec<String>>()
        };
        let cell_text = read_cell_text(cell_position)?;
        let mut texts_before = list_cell_texts(&|(row_index, column_index)| {
            self.find_previous_text_cell(row_index, column_index)
        });
        texts_before.reverse();
        let texts_after = list_cell_texts(&|(row_index, column_index)| {
            self.find_next_text_cell(row_index, column_index)
        });
        let mut text = texts_before.concat();
        let cell_byte_index = text.len();
        text.push_str(&cell_text);
        text.push_str(&texts_after.concat());
        Some(LineText {
            text,
            cell_byte_index,
        })
    }
}

/// The word of `line_text` that holds the byte `cell_byte_index`: the text up to
/// the nearest blank on each side. A blank right after a `\` belongs to the word
/// when `has_windows_paths` is `false`. `None` when a blank that belongs to no
/// word stands at `cell_byte_index`.
///
/// Example: `cat my\ notes.md` with the cell on `notes` gives `my\ notes.md`.
fn find_word_range(
    line_text: &str,
    cell_byte_index: usize,
    has_windows_paths: bool,
) -> Option<Range<usize>> {
    let is_word_end = |byte_index: usize, character: char| {
        character.is_whitespace() && (has_windows_paths || !line_text[..byte_index].ends_with('\\'))
    };
    let word_start = line_text[..cell_byte_index]
        .char_indices()
        .rev()
        .find(|(byte_index, character)| is_word_end(*byte_index, *character))
        .map_or(0, |(byte_index, character)| {
            byte_index + character.len_utf8()
        });
    let word_end = line_text[cell_byte_index..]
        .char_indices()
        .map(|(byte_offset, character)| (cell_byte_index + byte_offset, character))
        .find(|(byte_index, character)| is_word_end(*byte_index, *character))
        .map_or(line_text.len(), |(byte_index, _)| byte_index);
    (cell_byte_index < word_end).then_some(word_start..word_end)
}

/// The texts with a blank in them that stand between two quotes around the byte
/// `cell_byte_index` of `line_text`, each with the index of that byte in it. The
/// quotes are `"`, `'` and `` ` ``. A quote that touches a letter or a digit
/// outside the text, and a text that starts or ends with a blank, make no quoted
/// text.
///
/// Example: `cannot open 'my report.pdf': gone` with the cell on `report` gives
/// `my report.pdf` and 3.
fn list_quoted_texts_at(line_text: &str, cell_byte_index: usize) -> Vec<(&str, usize)> {
    let mut quoted_texts = Vec::new();
    for quote in ['"', '\'', '`'] {
        let Some(opening_quote_index) = line_text[..cell_byte_index].rfind(quote) else {
            continue;
        };
        let Some(byte_count_to_quote) = line_text[cell_byte_index..].find(quote) else {
            continue;
        };
        let text_start = opening_quote_index + 1;
        let text_end = cell_byte_index + byte_count_to_quote;
        let quoted_text = &line_text[text_start..text_end];
        let is_quote_inside_word = line_text[..opening_quote_index]
            .ends_with(char::is_alphanumeric)
            || line_text[text_end + 1..].starts_with(char::is_alphanumeric);
        if !is_quote_inside_word
            && quoted_text.contains(char::is_whitespace)
            && quoted_text.trim() == quoted_text
        {
            quoted_texts.push((quoted_text, cell_byte_index - text_start));
        }
    }
    quoted_texts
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
/// `clicked_byte_index` ([`list_path_readings`]).
///
/// The text ends at a quote, `<`, `>` or `|` on each side. One bracket pair
/// around it and its closing punctuation are not part of it.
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
    clicked_byte_index
        .checked_sub(whole_text_start)
        .map_or_else(Vec::new, |clicked_byte_offset| {
            list_path_readings(whole_text, clicked_byte_offset, has_windows_paths)
        })
}

/// The readings of `whole_text` as a file path that cover the byte
/// `clicked_byte_offset`, the most likely first:
///
/// 1. the text before its first `:`, with the line and the column after it.
///    The `:` of a drive does not count when `has_windows_paths` is `true`;
/// 2. the whole text.
///
/// Only a reading that [`is_path_like`] accepts is listed. An offset past the
/// text gives none.
///
/// Example: `src/main.rs:42:fn` with the click on `main` gives `src/main.rs` at
/// line 42, then `src/main.rs:42:fn`.
fn list_path_readings(
    whole_text: &str,
    clicked_byte_offset: usize,
    has_windows_paths: bool,
) -> Vec<FilePathText> {
    if clicked_byte_offset >= whole_text.len() {
        return Vec::new();
    }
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
