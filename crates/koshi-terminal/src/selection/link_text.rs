//! Finding the link that a program printed as plain text under one cell of a
//! pane: a URL, or a file path with an optional line and column.
//!
//! The text around the cell is read across soft wraps, at most
//! [`MAX_HYPERLINK_URI_BYTE_COUNT`] cells on each side. A URL that covers the cell
//! wins over a file path.
//!
//! # How a file path is read
//!
//! The session and an attached terminal read the same line text with
//! [`list_file_paths_at`]. Each text around the click gives its own readings, the
//! longest text first:
//!
//! 1. each quoted text that holds the click. The quotes are `"`, `'` and `` ` ``.
//!    Every character between them is part of the path, a blank and a `\` too.
//!    A `:line` or `:line:column` right after the closing quote belongs to it;
//! 2. the word that holds the click. Off Windows, a `\` outside quotes takes the
//!    character after it into the word, a blank too.
//!
//! Example: a cell in `src/main.rs:42:7:` gives the file path `src/main.rs`,
//! line 42, column 7. A cell of `report` in `"/work/my report.pdf":3` gives
//! `/work/my report.pdf`, line 3, then `report.pdf`.

use std::num::NonZeroU32;
use std::ops::Range;

use super::TextView;
use crate::state::MAX_HYPERLINK_URI_BYTE_COUNT;

#[cfg(test)]
mod tests;

/// The text a plain URL starts with.
const PLAIN_URL_PREFIXES: [&str; 3] = ["http://", "https://", "file://"];

/// The quotes that stand around a path.
const QUOTES: [char; 3] = ['"', '\'', '`'];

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
    /// column. A `\` that takes the character after it is part of it.
    pub path_text: String,
    /// The bytes of the line text that hold `path_text`.
    pub path_range: Range<usize>,
    /// The path that `path_text` names, with no shell escapes. It starts in the
    /// home folder when `is_in_home_folder` is `true`, and holds no `~/` then.
    ///
    /// Example: `~/my\ notes.md` names `my notes.md` in the home folder.
    pub named_path: String,
    /// Whether `path_text` starts with `~/`.
    pub is_in_home_folder: bool,
    /// The line number after the path, counted from 1.
    pub line_number: Option<NonZeroU32>,
    /// The column number after the line number, counted from 1. `None`
    /// whenever `line_number` is `None`.
    pub column_number: Option<NonZeroU32>,
    /// Whether the path stands in a longer text that may be the name of another
    /// file ([`is_part_of_longer_text`]).
    ///
    /// Example: `report.pdf` in `"my report.pdf draft"`.
    pub is_part_of_longer_text: bool,
}

/// A part of a logical line, and the byte index in it of one cell's own text.
struct LineText {
    /// The text, across soft wraps.
    text: String,
    /// Where the text of the cell starts in `text`.
    cell_byte_index: usize,
}

/// The line and the column after a path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PathLocation {
    line_number: Option<NonZeroU32>,
    /// `None` whenever `line_number` is `None`.
    column_number: Option<NonZeroU32>,
}

/// Which ends of a line text are cut. More text of the same line may stand past
/// a cut end, where nobody sees it.
///
/// Example: the pane shows `src/main.r` and a floating pane covers the rest of
/// the line. Its end is cut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineCuts {
    /// Whether more text may stand before the line text.
    pub is_start_cut: bool,
    /// Whether more text may stand after the line text.
    pub is_end_cut: bool,
}

/// What a `\` in a printed path does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackslashRule {
    /// It is a character of the path.
    Literal,
    /// It takes the character after it, as outside quotes in a POSIX shell.
    TakesAnyCharacter,
    /// It takes a `"`, `\`, `$` or `` ` `` after it, as between `"` in a POSIX
    /// shell.
    TakesSpecialCharacter,
}

/// A text between two quotes.
#[derive(Debug, Clone, PartialEq, Eq)]
struct QuotedText {
    /// The quote on both sides.
    quote: char,
    /// The bytes between the quotes.
    text_range: Range<usize>,
    /// The line and the column right after the closing quote.
    location: PathLocation,
    /// The bytes of that line and that column, with the `:` before each.
    location_range: Range<usize>,
    /// Whether text that touches the quotes from outside can belong to the same
    /// path.
    ///
    /// Example: `/tmp/'my report.pdf'`.
    is_joined_to_text: bool,
}

/// The quotes of a line text.
struct LineQuotes {
    /// The quoted texts. One can stand in another.
    quoted_texts: Vec<QuotedText>,
    /// The first quote that opens a text which no quote closes.
    first_unclosed_quote_index: Option<usize>,
    /// The last quote that closes a text which no quote opened.
    last_unopened_quote_index: Option<usize>,
}

impl TextView<'_> {
    /// The URL or the file path that covers the cell at
    /// `row_index`/`column_index`, or `None` when the row is gone, or the text of
    /// the cell names neither.
    ///
    /// The file paths are those of [`list_file_paths_at`] that read as a file path:
    /// text with a `/`, text with a `\` when `has_windows_paths` is `true`, and
    /// text that ends in an extension such as `.rs`.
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
        if let Some(url) = find_url_at(&line_text, cell_byte_index) {
            return Some(LinkText::Url(url.to_string()));
        }
        let mut file_paths = list_file_paths_at(&line_text, cell_byte_index, has_windows_paths);
        file_paths.retain(|file_path| is_path_like(&file_path.path_text, has_windows_paths));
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

/// The readings of the text at the byte `clicked_byte_index` of `line_text` as a
/// file path: those of each quoted text that holds the click, the longest first,
/// then those of the word that holds it. The click is on the path, or on the line
/// and the column after it. A click on a quote gives none.
///
/// `has_windows_paths` says that a `\` separates folders and that a path may
/// start with a drive.
///
/// Example: `'my report.pdf': gone` with the click on `report` gives
/// `my report.pdf`, then `report.pdf`, which is part of a longer text.
#[must_use]
pub fn list_file_paths_at(
    line_text: &str,
    clicked_byte_index: usize,
    has_windows_paths: bool,
) -> Vec<FilePathText> {
    let line_quotes = LineQuotes::read(line_text, has_windows_paths);
    let quoted_texts = line_quotes.list_quoted_texts_at(clicked_byte_index);
    let mut file_paths: Vec<FilePathText> = quoted_texts
        .iter()
        .flat_map(|quoted_text| {
            list_quoted_path_readings(
                line_text,
                quoted_text,
                clicked_byte_index,
                has_windows_paths,
                line_quotes.is_part_of_longer_text(line_text, &quoted_text.text_range),
            )
        })
        .collect();
    let (word_limits, word_backslash_rule) = match quoted_texts.last() {
        Some(quoted_text) => (quoted_text.text_range.clone(), BackslashRule::Literal),
        None if has_windows_paths => (0..line_text.len(), BackslashRule::Literal),
        None => (0..line_text.len(), BackslashRule::TakesAnyCharacter),
    };
    let Some(word_range) = line_quotes.find_word_range(
        line_text,
        &word_limits,
        clicked_byte_index,
        word_backslash_rule,
    ) else {
        return file_paths;
    };
    let word_file_paths = list_word_path_readings(
        line_text,
        &word_range,
        word_backslash_rule,
        clicked_byte_index,
        has_windows_paths,
        !quoted_texts.is_empty() || line_quotes.is_part_of_longer_text(line_text, &word_range),
    );
    for word_file_path in word_file_paths {
        if file_paths.iter().all(|file_path| {
            file_path.path_range != word_file_path.path_range
                || file_path.named_path != word_file_path.named_path
        }) {
            file_paths.push(word_file_path);
        }
    }
    file_paths
}

/// Whether the bytes `text_range` of `line_text` stand in a longer text that may
/// be the name of another file:
///
/// - a longer quoted text holds them;
/// - they fill a quoted text, and more text of a path touches its quotes;
/// - no quoted text holds them, and a quote touches them, a quote before them
///   opens a text that nothing closes, or a quote after them closes a text that
///   nothing opened.
///
/// Example: `report.pdf` in `"my report.pdf draft"`, in `'my report.pdf` and in
/// `/tmp/'report.pdf'`.
#[must_use]
pub fn is_part_of_longer_text(
    line_text: &str,
    text_range: &Range<usize>,
    has_windows_paths: bool,
) -> bool {
    LineQuotes::read(line_text, has_windows_paths).is_part_of_longer_text(line_text, text_range)
}

/// Whether the text past a cut end of `line_text` may belong to the same name as
/// the bytes `text_range`:
///
/// - the start is cut, and no character before the bytes surely ends a word;
/// - the start is cut, and a quote after the bytes can close a text that a hidden
///   quote opens. The quote that closes a shown text around the bytes does not
///   count;
/// - the end is cut, and no character after the bytes surely ends a word;
/// - both ends are cut: a hidden quote on each side can hold the whole text.
///
/// A blank, `<`, `>` and `|` end a word. Off Windows, one that a `\` takes or may
/// take does not.
///
/// Example: `run.sh` in `run.sh` with a cut end may be the start of `run.sh.pdf`.
/// In `run.sh 4 KB` with a cut end it is a whole name.
#[must_use]
pub fn can_hidden_text_extend(
    line_text: &str,
    text_range: &Range<usize>,
    line_cuts: LineCuts,
    has_windows_paths: bool,
) -> bool {
    let LineCuts {
        is_start_cut,
        is_end_cut,
    } = line_cuts;
    let is_sure_word_end = |byte_index: usize, character: char| {
        let is_word_end_character =
            character.is_whitespace() || matches!(character, '<' | '>' | '|');
        let has_hidden_backslashes =
            is_start_cut && line_text[..byte_index].trim_end_matches('\\').is_empty();
        is_word_end_character
            && (has_windows_paths || !(has_hidden_backslashes || is_escaped(line_text, byte_index)))
    };
    let has_word_end = |searched_range: Range<usize>| {
        line_text[searched_range.clone()]
            .char_indices()
            .any(|(byte_offset, character)| {
                is_sure_word_end(searched_range.start + byte_offset, character)
            })
    };
    if is_start_cut && is_end_cut {
        return true;
    }
    if is_end_cut {
        return !has_word_end(text_range.end..line_text.len());
    }
    is_start_cut
        && (!has_word_end(0..text_range.start)
            || LineQuotes::read(line_text, has_windows_paths).has_closing_quote_after(
                line_text,
                text_range,
                has_windows_paths,
            ))
}

impl LineQuotes {
    /// The quotes of `line_text`.
    ///
    /// Each of the three quotes is paired by itself, from the left: a quote that
    /// can open a text ([`can_open_quoted_text`]) with the next one that can close
    /// it ([`can_close_quoted_text`]).
    ///
    /// Example: `don't open 'my report.pdf', it's bad` holds the quoted text
    /// `my report.pdf`, and its two apostrophes open and close nothing.
    fn read(line_text: &str, has_windows_paths: bool) -> LineQuotes {
        let mut line_quotes = LineQuotes {
            quoted_texts: Vec::new(),
            first_unclosed_quote_index: None,
            last_unopened_quote_index: None,
        };
        for quote in QUOTES {
            let mut opening_quote_index = None;
            for (quote_index, _) in line_text.match_indices(quote) {
                if let Some(opening_quote_index_before) = opening_quote_index {
                    if can_close_quoted_text(line_text, quote_index, quote, has_windows_paths) {
                        line_quotes.quoted_texts.push(QuotedText::read(
                            line_text,
                            quote,
                            opening_quote_index_before,
                            quote_index,
                        ));
                        opening_quote_index = None;
                    }
                } else if can_open_quoted_text(line_text, quote_index, has_windows_paths) {
                    opening_quote_index = Some(quote_index);
                } else if (has_windows_paths || !is_escaped(line_text, quote_index))
                    && can_close_quoted_text(line_text, quote_index, quote, has_windows_paths)
                {
                    line_quotes.last_unopened_quote_index =
                        line_quotes.last_unopened_quote_index.max(Some(quote_index));
                }
            }
            if let Some(unclosed_quote_index) = opening_quote_index {
                line_quotes.first_unclosed_quote_index = Some(
                    line_quotes
                        .first_unclosed_quote_index
                        .map_or(unclosed_quote_index, |first_quote_index| {
                            first_quote_index.min(unclosed_quote_index)
                        }),
                );
            }
        }
        line_quotes
    }

    /// The quoted texts that hold the byte `byte_index`, or whose line and column
    /// do, the longest first.
    fn list_quoted_texts_at(&self, byte_index: usize) -> Vec<&QuotedText> {
        let mut quoted_texts: Vec<&QuotedText> = self
            .quoted_texts
            .iter()
            .filter(|quoted_text| {
                quoted_text.text_range.contains(&byte_index)
                    || quoted_text.location_range.contains(&byte_index)
            })
            .collect();
        quoted_texts.sort_by_key(|quoted_text| std::cmp::Reverse(quoted_text.text_range.len()));
        quoted_texts
    }

    /// Whether the quote at `quote_index` stands at an end of a quoted text.
    fn is_quote_paired(&self, quote_index: usize) -> bool {
        self.quoted_texts.iter().any(|quoted_text| {
            quoted_text.text_range.start == quote_index + 1
                || quoted_text.text_range.end == quote_index
        })
    }

    /// Whether a quote after the bytes `text_range` of `line_text` can close a
    /// quoted text. One that closes a quoted text around the bytes does not count.
    fn has_closing_quote_after(
        &self,
        line_text: &str,
        text_range: &Range<usize>,
        has_windows_paths: bool,
    ) -> bool {
        line_text[text_range.end..]
            .match_indices(QUOTES)
            .map(|(byte_offset, quote_text)| (text_range.end + byte_offset, quote_text))
            .any(|(quote_index, quote_text)| {
                let is_closing_text_around = self.quoted_texts.iter().any(|quoted_text| {
                    quoted_text.text_range.start <= text_range.start
                        && quoted_text.text_range.end == quote_index
                });
                !is_closing_text_around
                    && quote_text.starts_with(|quote| {
                        can_close_quoted_text(line_text, quote_index, quote, has_windows_paths)
                    })
            })
    }

    /// See [`is_part_of_longer_text`].
    fn is_part_of_longer_text(&self, line_text: &str, text_range: &Range<usize>) -> bool {
        let mut is_whole_quoted_text = false;
        for quoted_text in &self.quoted_texts {
            if quoted_text.text_range == *text_range {
                if quoted_text.is_joined_to_text {
                    return true;
                }
                is_whole_quoted_text = true;
            } else if quoted_text.text_range.start <= text_range.start
                && text_range.end <= quoted_text.text_range.end
            {
                return true;
            }
        }
        !is_whole_quoted_text
            && (line_text[..text_range.start].ends_with(QUOTES)
                || line_text[text_range.end..].starts_with(QUOTES)
                || self
                    .first_unclosed_quote_index
                    .is_some_and(|quote_index| quote_index < text_range.start)
                || self
                    .last_unopened_quote_index
                    .is_some_and(|quote_index| text_range.end <= quote_index))
    }

    /// The word of `line_text` that holds the byte `clicked_byte_index`, inside
    /// `word_limits`. A blank, a quote, `<`, `>` and `|` end it. A character that
    /// a `\` takes does not, and neither does an apostrophe between two letters
    /// or digits. `None` when one of those that end it is at the click, or the
    /// click is outside `word_limits`.
    ///
    /// Example: `cat my\ notes.md` with the click on `notes` gives
    /// `my\ notes.md`.
    fn find_word_range(
        &self,
        line_text: &str,
        word_limits: &Range<usize>,
        clicked_byte_index: usize,
        backslash_rule: BackslashRule,
    ) -> Option<Range<usize>> {
        let is_word_end = |byte_index: usize, character: char| {
            let is_word_end_character = character.is_whitespace()
                || QUOTES.contains(&character)
                || matches!(character, '<' | '>' | '|');
            if !is_word_end_character
                || (backslash_rule == BackslashRule::TakesAnyCharacter
                    && is_escaped(line_text, byte_index))
            {
                return false;
            }
            let is_apostrophe_in_word = character == '\''
                && line_text[..byte_index].ends_with(char::is_alphanumeric)
                && line_text[byte_index + 1..].starts_with(char::is_alphanumeric)
                && !self.is_quote_paired(byte_index);
            !is_apostrophe_in_word
        };
        if !word_limits.contains(&clicked_byte_index) {
            return None;
        }
        let word_start = line_text[word_limits.start..clicked_byte_index]
            .char_indices()
            .rev()
            .map(|(byte_offset, character)| (word_limits.start + byte_offset, character))
            .find(|(byte_index, character)| is_word_end(*byte_index, *character))
            .map_or(word_limits.start, |(byte_index, character)| {
                byte_index + character.len_utf8()
            });
        let word_end = line_text[clicked_byte_index..word_limits.end]
            .char_indices()
            .map(|(byte_offset, character)| (clicked_byte_index + byte_offset, character))
            .find(|(byte_index, character)| is_word_end(*byte_index, *character))
            .map_or(word_limits.end, |(byte_index, _)| byte_index);
        (clicked_byte_index < word_end).then_some(word_start..word_end)
    }
}

impl QuotedText {
    /// The text between the `quote` at `opening_quote_index` and the one at
    /// `closing_quote_index` of `line_text`.
    fn read(
        line_text: &str,
        quote: char,
        opening_quote_index: usize,
        closing_quote_index: usize,
    ) -> QuotedText {
        let location_start = closing_quote_index + 1;
        let text_after = &line_text[location_start..];
        let location_run_byte_count = text_after
            .find(|character: char| character != ':' && !character.is_alphanumeric())
            .unwrap_or(text_after.len());
        let (location, location_byte_count) =
            parse_path_location(&text_after[..location_run_byte_count]);
        let mut characters_after = text_after[location_byte_count..].chars();
        let is_path_character = |character| {
            matches!(character, '_' | '-' | '/' | '\\' | '~') || QUOTES.contains(&character)
        };
        let is_joined_after = match characters_after.next() {
            Some('.') => characters_after.next().is_some_and(char::is_alphanumeric),
            Some(character) => is_path_character(character),
            None => false,
        };
        let is_joined_before = line_text[..opening_quote_index]
            .ends_with(|character| character == '.' || is_path_character(character));
        QuotedText {
            quote,
            text_range: opening_quote_index + 1..closing_quote_index,
            location,
            location_range: location_start..location_start + location_byte_count,
            is_joined_to_text: is_joined_before || is_joined_after,
        }
    }
}

/// Whether the quote at `quote_index` of `line_text` can open a quoted text. It
/// cannot:
///
/// - after a letter or a digit, other than a string prefix such as the `b` of
///   `b'my report.pdf'`;
/// - before a blank or the end of the line, when it stands after a character other
///   than a blank, `=`, `:`, `,`, an opening bracket or a quote. Example: the `"`
///   of `report (old)" is gone`;
/// - off Windows, when a `\` takes it.
fn can_open_quoted_text(line_text: &str, quote_index: usize, has_windows_paths: bool) -> bool {
    if !has_windows_paths && is_escaped(line_text, quote_index) {
        return false;
    }
    let text_before = &line_text[..quote_index];
    let text_after = &line_text[quote_index + 1..];
    let Some(character_before) = text_before.chars().next_back() else {
        return true;
    };
    if character_before.is_alphanumeric() {
        let word_start = text_before
            .trim_end_matches(|character: char| character.is_alphanumeric() || character == '_')
            .len();
        let word_before = &text_before[word_start..];
        return word_before.len() <= 2
            && word_before
                .bytes()
                .all(|byte| matches!(byte.to_ascii_lowercase(), b'b' | b'f' | b'r' | b'u'));
    }
    let is_before_blank = text_after.is_empty() || text_after.starts_with(char::is_whitespace);
    !is_before_blank
        || character_before.is_whitespace()
        || QUOTES.contains(&character_before)
        || matches!(character_before, '=' | ':' | ',' | '(' | '[' | '{' | '<')
}

/// Whether the `quote` at `quote_index` of `line_text` can close a quoted text:
/// no letter and no digit stands after it, and, off Windows, no `\` takes a `"`.
fn can_close_quoted_text(
    line_text: &str,
    quote_index: usize,
    quote: char,
    has_windows_paths: bool,
) -> bool {
    let is_taken = quote == '"' && !has_windows_paths && is_escaped(line_text, quote_index);
    !is_taken && !line_text[quote_index + 1..].starts_with(char::is_alphanumeric)
}

/// Whether a `\` takes the character at `byte_index` of `line_text`: an odd
/// number of `\` stands right before it.
///
/// Example: the blank of `my\ notes` is taken, and the blank of `old\\ new` is
/// not.
fn is_escaped(line_text: &str, byte_index: usize) -> bool {
    let text_before = &line_text[..byte_index];
    let backslash_count = text_before.len() - text_before.trim_end_matches('\\').len();
    backslash_count % 2 == 1
}

/// The plain URL of `line_text` that covers the byte `clicked_byte_index`.
///
/// A URL starts with a prefix such as `https://`, at the start of the text or
/// after a character that is not an ASCII letter or digit. It ends before the
/// first character that no plain URL holds, such as a blank or a quote, less the
/// punctuation that closes the sentence around it.
#[must_use]
pub fn find_url_at(line_text: &str, clicked_byte_index: usize) -> Option<&str> {
    let mut search_start = 0;
    for (url_start, _) in line_text.char_indices() {
        if url_start > clicked_byte_index {
            break;
        }
        let url_and_rest = &line_text[url_start..];
        let is_inside_word = line_text[..url_start]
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
        let url =
            trim_closing_punctuation(&url_and_rest[..url_run_byte_count], BackslashRule::Literal);
        if clicked_byte_index < url_start + url.len() {
            return (url.len() <= MAX_HYPERLINK_URI_BYTE_COUNT).then_some(url);
        }
        search_start = url_start + url_run_byte_count;
    }
    None
}

/// Whether the plain URL that starts at the byte `url_start` of `line_text`
/// ends at a character that is neither ASCII nor a blank.
///
/// Example: `https://evil.test/аpple`, with a Cyrillic `а`, gives `true`: the
/// plain URL there is `https://evil.test/`. `https://good.test/a b` gives
/// `false`.
#[must_use]
pub fn is_url_cut_by_non_ascii_character(line_text: &str, url_start: usize) -> bool {
    line_text[url_start..]
        .chars()
        .find(|character| !is_url_character(*character))
        .is_some_and(|end_character| !end_character.is_ascii() && !end_character.is_whitespace())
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
/// left. A character that a `\` takes under `backslash_rule` stays.
///
/// Example: `https://example.com/a_(b)).` gives `https://example.com/a_(b)`.
fn trim_closing_punctuation(link_text: &str, backslash_rule: BackslashRule) -> &str {
    let mut unmatched_parenthesis_count = link_text
        .matches(')')
        .count()
        .saturating_sub(link_text.matches('(').count());
    let mut unmatched_bracket_count = link_text
        .matches(']')
        .count()
        .saturating_sub(link_text.matches('[').count());
    let mut trimmed_text = link_text;
    while let Some(last_character) = trimmed_text.chars().next_back() {
        let last_character_index = trimmed_text.len() - last_character.len_utf8();
        let is_closing_punctuation = match last_character {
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
        };
        if !is_closing_punctuation
            || (backslash_rule == BackslashRule::TakesAnyCharacter
                && is_escaped(trimmed_text, last_character_index))
        {
            break;
        }
        trimmed_text = &trimmed_text[..last_character_index];
    }
    trimmed_text
}

/// The readings of `quoted_text` for a click at `clicked_byte_index`:
///
/// 1. the text before its first `:`, when a line number follows that `:` and the
///    click is not after the line and the column;
/// 2. the whole text, with the line and the column after the closing quote.
fn list_quoted_path_readings(
    line_text: &str,
    quoted_text: &QuotedText,
    clicked_byte_index: usize,
    has_windows_paths: bool,
    is_part_of_longer_text: bool,
) -> Vec<FilePathText> {
    let backslash_rule = if quoted_text.quote == '"' && !has_windows_paths {
        BackslashRule::TakesSpecialCharacter
    } else {
        BackslashRule::Literal
    };
    let text_range = &quoted_text.text_range;
    let whole_text = &line_text[text_range.clone()];
    let (path_byte_count, location, location_byte_count) =
        parse_located_path(whole_text, has_windows_paths, backslash_rule);
    let mut path_ranges = Vec::new();
    let located_text_end = text_range.start + path_byte_count + location_byte_count;
    if location.line_number.is_some() && clicked_byte_index < located_text_end {
        path_ranges.push((
            text_range.start..text_range.start + path_byte_count,
            location,
        ));
    }
    path_ranges.push((text_range.clone(), quoted_text.location));
    list_named_file_paths(
        line_text,
        path_ranges,
        backslash_rule,
        is_part_of_longer_text,
    )
}

/// The readings of the word `word_range` of `line_text` that cover the byte
/// `clicked_byte_index`, the most likely first:
///
/// 1. the text before its first `:`, with the line and the column after it.
///    The `:` of a drive does not count when `has_windows_paths` is `true`;
/// 2. the whole word.
///
/// One bracket pair around the word and its closing punctuation are not part of
/// it.
///
/// Example: `src/main.rs:42:fn` with the click on `main` gives `src/main.rs` at
/// line 42, then `src/main.rs:42:fn`.
fn list_word_path_readings(
    line_text: &str,
    word_range: &Range<usize>,
    backslash_rule: BackslashRule,
    clicked_byte_index: usize,
    has_windows_paths: bool,
    is_part_of_longer_text: bool,
) -> Vec<FilePathText> {
    let enclosed_text = trim_closing_punctuation(&line_text[word_range.clone()], backslash_rule);
    let unbracketed_text = strip_opening_bracket(enclosed_text);
    let whole_text = trim_closing_punctuation(unbracketed_text, backslash_rule);
    let text_start = word_range.start + enclosed_text.len() - unbracketed_text.len();
    let text_range = text_start..text_start + whole_text.len();
    if !text_range.contains(&clicked_byte_index) {
        return Vec::new();
    }
    let (path_byte_count, location, location_byte_count) =
        parse_located_path(whole_text, has_windows_paths, backslash_rule);
    let mut path_ranges = Vec::new();
    if clicked_byte_index < text_start + path_byte_count + location_byte_count {
        path_ranges.push((text_start..text_start + path_byte_count, location));
    }
    if path_byte_count < whole_text.len() {
        path_ranges.push((
            text_range,
            PathLocation {
                line_number: None,
                column_number: None,
            },
        ));
    }
    list_named_file_paths(
        line_text,
        path_ranges,
        backslash_rule,
        is_part_of_longer_text,
    )
}

/// One reading for each path that each of `path_ranges` of `line_text` can name
/// under `backslash_rule` ([`list_named_paths`]).
fn list_named_file_paths(
    line_text: &str,
    path_ranges: Vec<(Range<usize>, PathLocation)>,
    backslash_rule: BackslashRule,
    is_part_of_longer_text: bool,
) -> Vec<FilePathText> {
    let mut file_paths = Vec::new();
    for (path_range, location) in path_ranges {
        let path_text = &line_text[path_range.clone()];
        let is_in_home_folder = path_text.starts_with("~/");
        for named_path in list_named_paths(path_text, backslash_rule) {
            let named_path = if is_in_home_folder {
                named_path[1..].trim_start_matches('/').to_string()
            } else {
                named_path
            };
            file_paths.push(FilePathText {
                path_text: path_text.to_string(),
                path_range: path_range.clone(),
                named_path,
                is_in_home_folder,
                line_number: location.line_number,
                column_number: location.column_number,
                is_part_of_longer_text,
            });
        }
    }
    file_paths
}

/// The paths that `path_text` can name, the most likely first: the text as it is,
/// then the text without each `\` that takes a character under `backslash_rule`.
/// The first is missing when a `\` outside quotes takes a blank. The second is
/// missing when no `\` takes a character, and when a `\` outside quotes ends the
/// text.
///
/// Example: `my\ notes\(1\).md` outside quotes gives `my notes(1).md` alone, and
/// `a\(1\).md` gives `a\(1\).md`, then `a(1).md`.
fn list_named_paths(path_text: &str, backslash_rule: BackslashRule) -> Vec<String> {
    let mut unescaped_text = String::with_capacity(path_text.len());
    let mut has_taken_blank = false;
    let mut characters = path_text.chars().peekable();
    while let Some(character) = characters.next() {
        let taken_character = match (character, backslash_rule) {
            ('\\', BackslashRule::TakesAnyCharacter) => characters.next(),
            ('\\', BackslashRule::TakesSpecialCharacter) => characters
                .next_if(|next_character| matches!(next_character, '"' | '\\' | '$' | '`')),
            _ => None,
        };
        has_taken_blank |= taken_character.is_some_and(char::is_whitespace);
        if character == '\\'
            && backslash_rule == BackslashRule::TakesAnyCharacter
            && taken_character.is_none()
        {
            return vec![path_text.to_string()];
        }
        unescaped_text.push(taken_character.unwrap_or(character));
    }
    if unescaped_text == path_text || has_taken_blank {
        vec![unescaped_text]
    } else {
        vec![path_text.to_string(), unescaped_text]
    }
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

/// The byte count of the path before the first `:` of `path_and_location`, the
/// line and the column after it, and the byte count of those two. A `:` that a
/// `\` takes under `backslash_rule` is part of the path, and so is the `:` of a
/// drive when `has_windows_paths` is `true`. A text with no `:` is all path.
///
/// Example: `src/main.rs:42:7` gives 11, line 42 and column 7, and 5.
fn parse_located_path(
    path_and_location: &str,
    has_windows_paths: bool,
    backslash_rule: BackslashRule,
) -> (usize, PathLocation, usize) {
    let drive_byte_count = if has_windows_paths
        && path_and_location.starts_with(|character: char| character.is_ascii_alphabetic())
        && path_and_location[1..].starts_with(':')
    {
        2
    } else {
        0
    };
    let path_byte_count = path_and_location
        .match_indices(':')
        .map(|(colon_index, _)| colon_index)
        .find(|colon_index| {
            *colon_index >= drive_byte_count
                && (backslash_rule != BackslashRule::TakesAnyCharacter
                    || !is_escaped(path_and_location, *colon_index))
        })
        .unwrap_or(path_and_location.len());
    let (location, location_byte_count) =
        parse_path_location(&path_and_location[path_byte_count..]);
    (path_byte_count, location, location_byte_count)
}

/// The line and the column at the start of `location_text`, each after a `:`, and
/// how many bytes the two cover. A number is 1 to 4294967295 in decimal digits.
///
/// Example: `:42:7` gives line 42 and column 7, and 5. `:42:fn` gives line 42,
/// and 3.
fn parse_path_location(location_text: &str) -> (PathLocation, usize) {
    let mut location_byte_count = 0;
    let mut location_numbers = location_text
        .split(':')
        .skip(1)
        .map_while(|number_text| {
            let location_number = parse_location_number(number_text)?;
            Some((location_number, number_text.len() + 1))
        })
        .take(2);
    let mut take_location_number = || {
        let (location_number, number_byte_count) = location_numbers.next()?;
        location_byte_count += number_byte_count;
        Some(location_number)
    };
    let location = PathLocation {
        line_number: take_location_number(),
        column_number: take_location_number(),
    };
    (location, location_byte_count)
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
/// letters and digits with at least one letter. Blanks after the extension do not
/// count.
///
/// Example: `src/lib`, `main.rs` and `clip.mp4` do. `main`, `1.5` and `etc.`
/// do not.
fn is_path_like(path_text: &str, has_windows_paths: bool) -> bool {
    if path_text.contains('/') || (has_windows_paths && path_text.contains('\\')) {
        return true;
    }
    path_text
        .trim_end()
        .rsplit_once('.')
        .is_some_and(|(_, extension)| {
            extension.bytes().all(|byte| byte.is_ascii_alphanumeric())
                && extension.bytes().any(|byte| byte.is_ascii_alphabetic())
        })
}
