//! The text that this terminal shows around a clicked cell, and whether that text
//! names a file.
//!
//! The text comes from the cells on the terminal, so it is what the person saw at
//! the click. The session's answer never changes it. A path in it is read as the
//! session reads one ([`list_file_paths_at`]).
//!
//! Example: the pane shows `src/main.rs:42: error`, and the click is on `main`.
//! The text names the file `main.rs` that the session read from `src/main.rs`. It
//! does not name `run.sh`, whatever the session answers.

use std::ops::{Range, RangeInclusive};
use std::sync::Arc;

use koshi_core::command::GridPosition;
use koshi_core::geometry::{Point, Rect};
use koshi_core::ids::PaneId;
use koshi_core::text::remove_refused_characters;
use koshi_ipc::transfer::OsFamily;
use koshi_renderer::hit_test::find_pane_content_rect;
use koshi_renderer::snapshot::{GridView, MouseFrame, PaneSnapshot, RenderSnapshot};
use koshi_terminal::grid::state::RowEnd;
use koshi_terminal::selection::link_text::{
    can_hidden_text_extend, find_url_at, is_part_of_longer_text, is_url_cut_by_non_ascii_character,
    list_file_paths_at, LineCuts,
};
use koshi_terminal::state::MAX_HYPERLINK_URI_BYTE_COUNT;
use koshi_terminal::style::Style;
use ratatui::buffer::Buffer;

use crate::paste_classifier::{format_quoted_path, WordQuoting};
use crate::terminal::get_drawn_glyph;

#[cfg(test)]
pub(super) mod tests;

/// The frame on the terminal.
#[derive(Debug, Clone, Copy)]
pub(in crate::attach) struct ShownFrame<'a> {
    /// The frame the cells were drawn from.
    pub(in crate::attach) render_snapshot: &'a RenderSnapshot,
    /// The cells on the terminal.
    pub(in crate::attach) shown_buffer: &'a Buffer,
}

/// The text shown around one clicked cell of a pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::attach) struct ClickedText {
    /// The text of the cell's logical line, across soft wraps. It ends on each
    /// side at the first cell that the terminal does not show.
    text: String,
    /// The ends of `text` past which the line may go on.
    line_cuts: LineCuts,
    /// Where the text of the clicked cell starts in `text`.
    clicked_byte_index: usize,
    /// The bytes of `text` around the click whose cells all have the clicked
    /// cell's style: its colors, its attributes and its link.
    clicked_style_range: Range<usize>,
    /// The OSC 8 link of the clicked cell.
    clicked_link: ClickedLink,
}

/// The OSC 8 link of a clicked cell.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ClickedLink {
    /// The cell carries no link.
    NoLink,
    /// The cell carries a link to this URI.
    Uri(Arc<str>),
    /// The cell carries a link whose URI the frame did not bring.
    UnknownUri,
}

/// One pane of the frame on the terminal, with what decides which of its cells
/// show.
struct ShownPane<'a> {
    pane_snapshot: &'a PaneSnapshot,
    grid_view: &'a GridView,
    /// Where the pane's content sits on the screen.
    content_rect: Rect,
    /// The cells on the terminal.
    shown_buffer: &'a Buffer,
}

/// The text that `shown_frame` shows around the cell `grid_position` of
/// `pane_id`. `mouse_frame` is the frame whose layout gave the cell under the
/// pointer. `None` when the terminal does not show the cell there.
pub(in crate::attach) fn read_clicked_text(
    shown_frame: ShownFrame<'_>,
    mouse_frame: &MouseFrame,
    pane_id: PaneId,
    grid_position: GridPosition,
) -> Option<ClickedText> {
    let pane_snapshot = shown_frame
        .render_snapshot
        .pane_snapshots
        .iter()
        .find(|pane_snapshot| pane_snapshot.pane_id == pane_id)?;
    let shown_pane = ShownPane {
        pane_snapshot,
        grid_view: pane_snapshot.terminal_grid_view.as_ref()?,
        content_rect: find_pane_content_rect(mouse_frame.build_frame_layout(), pane_id)?,
        shown_buffer: shown_frame.shown_buffer,
    };
    let clicked_row_index = grid_position
        .row_index
        .checked_sub(pane_snapshot.view_top_row_index)?;
    shown_pane.read_text_around(
        u16::try_from(clicked_row_index).ok()?,
        grid_position.column_index,
    )
}

impl ShownPane<'_> {
    /// The text around the cell at `row_index`/`column_index` of the view. It
    /// reaches at most the rows that hold [`MAX_HYPERLINK_URI_BYTE_COUNT`] cells
    /// on each side. `None` when the terminal does not show the cell.
    fn read_text_around(&self, row_index: u16, column_index: u16) -> Option<ClickedText> {
        let glyph_column_index = (0..=column_index)
            .rev()
            .find(|column_index| !self.is_layout_cell(row_index, *column_index))?;
        let clicked_style = self.get_cell_style(row_index, glyph_column_index);
        let mut text = String::new();
        let mut clicked_byte_index = None;
        let mut style_start = 0;
        let mut style_end = None;
        let (line_row_range, mut line_cuts) = self.find_line_rows(row_index);
        for (text_row_index, text_column_index) in self.list_row_cells(line_row_range) {
            if !self.is_cell_shown(text_row_index, text_column_index) {
                if clicked_byte_index.is_some() {
                    line_cuts.is_end_cut = true;
                    break;
                }
                line_cuts.is_start_cut = true;
                text.clear();
                style_start = 0;
                continue;
            }
            let cell_start = text.len();
            if (text_row_index, text_column_index) == (row_index, glyph_column_index) {
                clicked_byte_index = Some(cell_start);
            }
            self.push_cell_text(text_row_index, text_column_index, &mut text);
            if self.get_cell_style(text_row_index, text_column_index) == clicked_style {
                continue;
            }
            if clicked_byte_index.is_none() {
                style_start = text.len();
            } else {
                style_end.get_or_insert(cell_start);
            }
        }
        Some(ClickedText {
            clicked_byte_index: clicked_byte_index?,
            clicked_style_range: style_start..style_end.unwrap_or(text.len()),
            clicked_link: self.find_link(clicked_style),
            line_cuts,
            text,
        })
    }

    /// The rows of the view that hold the logical line of `row_index`, at most
    /// those that hold [`MAX_HYPERLINK_URI_BYTE_COUNT`] cells on each side, and the
    /// ends where the line may go on past them.
    ///
    /// The frame does not say whether the row above the view goes on into the
    /// first row of the view. A line on the first row has a cut start when the
    /// pane has rows above the view. The alternate screen has none.
    fn find_line_rows(&self, row_index: u16) -> (RangeInclusive<u16>, LineCuts) {
        let (row_count, column_count) = self.grid_view.get_view_dimensions();
        let reached_row_count = u16::try_from(MAX_HYPERLINK_URI_BYTE_COUNT).unwrap_or(u16::MAX)
            / column_count.max(1)
            + 1;
        let first_row_index = (row_index.saturating_sub(reached_row_count)..row_index)
            .rev()
            .take_while(|row_index| self.is_soft_wrapped(*row_index))
            .last()
            .unwrap_or(row_index);
        let last_reached_row_index = row_index
            .saturating_add(reached_row_count)
            .min(row_count.saturating_sub(1));
        let last_row_index = (row_index..last_reached_row_index)
            .find(|row_index| !self.is_soft_wrapped(*row_index))
            .unwrap_or(last_reached_row_index);
        let is_start_cut = match first_row_index.checked_sub(1) {
            Some(row_index_before) => self.is_soft_wrapped(row_index_before),
            None => {
                self.pane_snapshot.view_top_row_index > 0
                    && !self.pane_snapshot.is_on_alternate_screen
            }
        };
        let line_cuts = LineCuts {
            is_start_cut,
            is_end_cut: self.is_soft_wrapped(last_row_index),
        };
        (first_row_index..=last_row_index, line_cuts)
    }

    /// The cells that hold text on the rows `row_range`, in reading order.
    fn list_row_cells(
        &self,
        row_range: RangeInclusive<u16>,
    ) -> impl Iterator<Item = (u16, u16)> + '_ {
        let column_count = self.grid_view.column_count;
        row_range
            .flat_map(move |row_index| {
                (0..column_count).map(move |column_index| (row_index, column_index))
            })
            .filter(|(row_index, column_index)| !self.is_layout_cell(*row_index, *column_index))
    }

    /// How the row `row_index` of the view ends. A row past the view ends its
    /// line.
    fn get_row_end(&self, row_index: u16) -> RowEnd {
        self.grid_view
            .row_snapshots
            .get(usize::from(row_index))
            .map_or(RowEnd::Hard, |row_snapshot| {
                row_snapshot.get_row_metadata().row_end
            })
    }

    /// Whether the row `row_index` and the row below it hold one logical line.
    fn is_soft_wrapped(&self, row_index: u16) -> bool {
        matches!(self.get_row_end(row_index), RowEnd::Soft | RowEnd::SoftWide)
    }

    /// Whether the cell holds layout and no text: the right half of a wide
    /// glyph, or the blank last column of a row whose wide glyph wrapped.
    fn is_layout_cell(&self, row_index: u16, column_index: u16) -> bool {
        let is_wide_wrap_spacer = self.get_row_end(row_index) == RowEnd::SoftWide
            && column_index + 1 == self.grid_view.column_count;
        is_wide_wrap_spacer
            || self
                .grid_view
                .get_cell(row_index, column_index)
                .is_some_and(|cell| cell.get_display_width() == 0)
    }

    /// The style of the cell. A cell past the row's last cell has the default
    /// style.
    fn get_cell_style(&self, row_index: u16, column_index: u16) -> Style {
        self.grid_view
            .get_cell(row_index, column_index)
            .map_or_else(Style::default, |cell| cell.get_style())
    }

    /// Add the text of the cell to `text`. A cell past the row's last cell is a
    /// blank.
    fn push_cell_text(&self, row_index: u16, column_index: u16, text: &mut String) {
        let Some(cell) = self.grid_view.get_cell(row_index, column_index) else {
            text.push(' ');
            return;
        };
        text.push(cell.get_character());
        text.extend(cell.list_combining_characters());
    }

    /// Whether the terminal shows the cell's own text: the cell is inside the
    /// pane's content, no image of the pane covers it, and the glyph on the
    /// terminal at its place is the text of the cell.
    ///
    /// Example: a cell under a floating pane or a tooltip shows another glyph, and
    /// so does a wide glyph with one half past the pane's last column.
    fn is_cell_shown(&self, row_index: u16, column_index: u16) -> bool {
        let is_covered_by_image =
            self.pane_snapshot
                .image_placement_snapshots
                .iter()
                .any(|image_placement_snapshot| {
                    let (first_row_index, first_column_index) =
                        image_placement_snapshot.get_anchor_cell();
                    let (row_count, column_count) = image_placement_snapshot.get_cell_dimensions();
                    row_index
                        .checked_sub(first_row_index)
                        .is_some_and(|row_offset| row_offset < row_count)
                        && column_index
                            .checked_sub(first_column_index)
                            .is_some_and(|column_offset| column_offset < column_count)
                });
        if is_covered_by_image {
            return false;
        }
        let mut cell_text = String::new();
        self.push_cell_text(row_index, column_index, &mut cell_text);
        self.find_shown_glyph(row_index, column_index) == Some(cell_text.as_str())
    }

    /// The glyph on the terminal at the place of the cell, or `None` for a cell
    /// outside the pane's content.
    fn find_shown_glyph(&self, row_index: u16, column_index: u16) -> Option<&str> {
        let screen_point = Point {
            column: self.content_rect.origin.column.saturating_add(column_index),
            row: self.content_rect.origin.row.saturating_add(row_index),
        };
        if !self.content_rect.is_point_inside(screen_point) {
            return None;
        }
        self.shown_buffer
            .cell((screen_point.column, screen_point.row))
            .map(|screen_cell| get_drawn_glyph(screen_cell.symbol()))
    }

    /// The OSC 8 link of a cell with the style `cell_style`.
    fn find_link(&self, cell_style: Style) -> ClickedLink {
        let Some(hyperlink_id) = cell_style.get_hyperlink_id() else {
            return ClickedLink::NoLink;
        };
        self.pane_snapshot
            .hyperlinks
            .iter()
            .find(|pane_hyperlink| pane_hyperlink.hyperlink_id == hyperlink_id)
            .map_or(ClickedLink::UnknownUri, |pane_hyperlink| {
                ClickedLink::Uri(Arc::clone(&pane_hyperlink.uri))
            })
    }
}

impl ClickedText {
    /// Whether this text names the file `file_name` that the session found
    /// through `link_text`, the path, the URL or the link URI under the click.
    /// `has_windows_paths` says that the session runs on Windows.
    ///
    /// - A clicked cell with an OSC 8 link: the link's URI is `link_text`. A path
    ///   at the click ends in the name, or the whole link does.
    /// - A plain URL: it is `link_text` and ends in the name.
    /// - Any other text: `link_text` is a path at the click and ends in the name.
    ///
    /// A path that may be one part of the name of another file names no file
    /// ([`is_part_of_longer_text`]), and neither does one that text off the screen
    /// may make longer ([`can_hidden_text_extend`]). The whole name has the clicked
    /// cell's style. A name with a character that [`remove_refused_characters`]
    /// removes, or with two blanks in a row, is never shown.
    pub(super) fn is_file_shown(
        &self,
        link_text: &str,
        file_name: &str,
        has_windows_paths: bool,
    ) -> bool {
        let has_two_blanks_in_a_row =
            file_name
                .chars()
                .zip(file_name.chars().skip(1))
                .any(|(character, next_character)| {
                    character.is_whitespace() && next_character.is_whitespace()
                });
        if file_name.is_empty()
            || link_text.is_empty()
            || has_two_blanks_in_a_row
            || remove_refused_characters(file_name) != file_name
        {
            return false;
        }
        match &self.clicked_link {
            ClickedLink::UnknownUri => false,
            ClickedLink::Uri(uri) => {
                **uri == *link_text
                    && (self.is_path_shown(None, file_name, has_windows_paths)
                        || self.is_whole_link_file(file_name, has_windows_paths))
            }
            ClickedLink::NoLink => match find_url_at(&self.text, self.clicked_byte_index) {
                Some(url) => {
                    url == link_text && self.is_url_file(url, file_name, has_windows_paths)
                }
                None => self.is_path_shown(Some(link_text), file_name, has_windows_paths),
            },
        }
    }

    /// Whether a path at the click ends in `file_name`, stands in no longer text,
    /// and has a name in the clicked cell's style. The path is printed as
    /// `printed_path`, or as any text for `None`.
    fn is_path_shown(
        &self,
        printed_path: Option<&str>,
        file_name: &str,
        has_windows_paths: bool,
    ) -> bool {
        let is_folder_end =
            |character: char| character == '/' || (has_windows_paths && character == '\\');
        list_file_paths_at(&self.text, self.clicked_byte_index, has_windows_paths)
            .iter()
            .any(|file_path| {
                // A folder may be printed with a separator at its end.
                let name_start = file_path.path_range.start
                    + file_path
                        .path_text
                        .trim_end_matches(is_folder_end)
                        .rfind(is_folder_end)
                        .map_or(0, |separator_index| separator_index + 1);
                !file_path.is_part_of_longer_text
                    && !self.can_hidden_text_extend(&file_path.path_range, has_windows_paths)
                    && printed_path.is_none_or(|printed_path| file_path.path_text == printed_path)
                    && file_path
                        .named_path
                        .trim_end_matches(is_folder_end)
                        .rsplit(is_folder_end)
                        .next()
                        == Some(file_name)
                    && self.has_clicked_style(&(name_start..file_path.path_range.end))
            })
    }

    /// Whether the text of the clicked link is `file_name`, with or without
    /// folders before it, and stands in no longer text. The name `my notes.md` may
    /// also stand as `my\ notes.md`.
    fn is_whole_link_file(&self, file_name: &str, has_windows_paths: bool) -> bool {
        let link_range = &self.clicked_style_range;
        !is_part_of_longer_text(&self.text, link_range, has_windows_paths)
            && !self.can_hidden_text_extend(link_range, has_windows_paths)
            && [
                file_name.to_string(),
                format_quoted_path(file_name, WordQuoting::Bare, OsFamily::Posix),
            ]
            .iter()
            .any(|shown_name| {
                self.text[link_range.clone()].ends_with(shown_name.as_str())
                    && self.is_clicked_name(
                        link_range.start,
                        link_range.end - shown_name.len()..link_range.end,
                        has_windows_paths,
                    )
            })
    }

    /// Whether this text names `uri`, the address that the session found under
    /// the click:
    ///
    /// - A clicked cell with an OSC 8 link: the link's URI is `uri`, and the
    ///   text in the clicked cell's style shows no other address
    ///   ([`is_other_address_shown`]).
    /// - Any other cell: `uri` is the plain URL at the click, no character that
    ///   is neither ASCII nor a blank ends it
    ///   ([`is_url_cut_by_non_ascii_character`]), and no text off the screen may
    ///   make it longer ([`can_hidden_text_extend`]).
    pub(super) fn is_url_shown(&self, uri: &str, has_windows_paths: bool) -> bool {
        match &self.clicked_link {
            ClickedLink::UnknownUri => false,
            ClickedLink::Uri(link_uri) => {
                **link_uri == *uri
                    && !is_other_address_shown(&self.text[self.clicked_style_range.clone()], uri)
            }
            ClickedLink::NoLink => {
                find_url_at(&self.text, self.clicked_byte_index) == Some(uri)
                    && self.text.match_indices(uri).any(|(url_start, _)| {
                        let url_range = url_start..url_start + uri.len();
                        url_range.contains(&self.clicked_byte_index)
                            && !is_url_cut_by_non_ascii_character(&self.text, url_start)
                            && !self.can_hidden_text_extend(&url_range, has_windows_paths)
                    })
            }
        }
    }

    /// Whether `url`, the plain URL at the click, ends in `file_name`, with or
    /// without a `/` after it.
    fn is_url_file(&self, url: &str, file_name: &str, has_windows_paths: bool) -> bool {
        url.trim_end_matches('/').ends_with(file_name)
            && self.text.match_indices(url).any(|(url_start, _)| {
                let url_end = url_start + url.trim_end_matches('/').len();
                !self.can_hidden_text_extend(&(url_start..url_end), has_windows_paths)
                    && self.is_clicked_name(
                        url_start,
                        url_end - file_name.len()..url_end,
                        has_windows_paths,
                    )
            })
    }

    /// Whether text of the line off the screen may belong to the same name as the
    /// bytes `text_range` ([`can_hidden_text_extend`]).
    fn can_hidden_text_extend(&self, text_range: &Range<usize>, has_windows_paths: bool) -> bool {
        can_hidden_text_extend(&self.text, text_range, self.line_cuts, has_windows_paths)
    }

    /// Whether every cell of the bytes `text_range` has the clicked cell's style,
    /// and so has every cell between them and the click.
    fn has_clicked_style(&self, text_range: &Range<usize>) -> bool {
        self.clicked_style_range.start <= text_range.start
            && text_range.end <= self.clicked_style_range.end
    }

    /// Whether the bytes `name_range` are a whole file name of one style that the
    /// click is on, in a path that starts at `path_start`:
    ///
    /// - no `.` or `~` stands right before the path, and no letter, digit, `_`,
    ///   `-`, `/` or `\` stands between the path and the nearest blank, quote,
    ///   `<`, `>` or `|` before it;
    /// - the name starts the path, or a `/` stands before it, or a `\` when
    ///   `has_windows_paths` is `true`;
    /// - no letter, digit, `_`, `-`, `/` or `\` stands between the name and the
    ///   nearest blank, quote, `<`, `>`, `|` or `:` after it;
    /// - the click is on the path, or on the line and the column after it;
    /// - every cell from the name to the click has the clicked cell's style.
    ///
    /// Example: in `run.sh.pdf` and in `run.sh(1).pdf`, `run.sh` is no whole
    /// name, whatever the style of the text after it.
    fn is_clicked_name(
        &self,
        path_start: usize,
        name_range: Range<usize>,
        has_windows_paths: bool,
    ) -> bool {
        let is_path_character = |character: char| {
            character.is_alphanumeric() || matches!(character, '_' | '-' | '/' | '\\')
        };
        let is_word_end = |character: char| {
            character.is_whitespace() || is_quote(character) || matches!(character, '<' | '>' | '|')
        };
        let text_before = &self.text[..path_start];
        let is_path_start = !text_before.ends_with(['.', '~'])
            && !text_before
                .chars()
                .rev()
                .take_while(|character| !is_word_end(*character))
                .any(is_path_character);
        let is_name_start = name_range.start == path_start
            || self.text[..name_range.start].ends_with(|character| {
                character == '/' || (has_windows_paths && character == '\\')
            });
        let text_after = &self.text[name_range.end..];
        let is_name_end = !text_after
            .chars()
            .take_while(|character| !is_word_end(*character) && *character != ':')
            .any(is_path_character);
        let location_byte_count = text_after
            .find(|character: char| character != ':' && !character.is_ascii_digit())
            .unwrap_or(text_after.len());
        is_path_start
            && is_name_start
            && is_name_end
            && (path_start..name_range.end + location_byte_count).contains(&self.clicked_byte_index)
            && self.has_clicked_style(&name_range)
    }
}

/// The ends of host names that [`is_other_address_shown`] reads as an address
/// with no scheme, no `www.` and no path.
const COMMON_HOST_ENDS: [&str; 8] = ["ai", "app", "co", "com", "dev", "io", "net", "org"];

/// Whether `link_text`, the text of a link to `uri`, shows an address that
/// `uri` is not:
///
/// - a word with `://` that is not `uri`, a last `/` aside;
/// - a word that reads as a host, such as `www.good.test`, `good.test/x` or
///   `good.com`, whose host is not the host of `uri`.
///
/// Example: the text `https://good.test` of a link to `https://evil.test` does,
/// and the text `pull request 5` does not.
fn is_other_address_shown(link_text: &str, uri: &str) -> bool {
    let uri_host = uri
        .split_once("://")
        .map(|(_, after_scheme)| {
            let authority = after_scheme
                .split(['/', '?', '#', '\\'])
                .next()
                .unwrap_or("");
            strip_port(authority.rsplit('@').next().unwrap_or(authority))
        })
        .unwrap_or("");
    link_text.split_whitespace().any(|word| {
        let word = word.trim_matches(|character: char| {
            is_quote(character) || "()[]<>{}.,:;!?|".contains(character)
        });
        if word.contains("://") {
            return !word
                .trim_end_matches('/')
                .eq_ignore_ascii_case(uri.trim_end_matches('/'));
        }
        let (host_and_port, path) = match word.split_once('/') {
            Some((host_and_port, path)) => (host_and_port, Some(path)),
            None => (word, None),
        };
        let host = strip_port(host_and_port);
        let Some((name, host_end)) = host.rsplit_once('.') else {
            return false;
        };
        let is_host_text = !name.is_empty()
            && host_end.chars().count() >= 2
            && host_end.chars().all(char::is_alphabetic)
            && host
                .chars()
                .all(|character| character.is_alphanumeric() || matches!(character, '.' | '-'));
        let reads_as_address = is_host_text
            && (path.is_some()
                || host.starts_with("www.")
                || COMMON_HOST_ENDS
                    .iter()
                    .any(|common_end| common_end.eq_ignore_ascii_case(host_end)));
        reads_as_address && !host.eq_ignore_ascii_case(uri_host)
    })
}

/// `host_and_port` without a `:` and a number at its end.
fn strip_port(host_and_port: &str) -> &str {
    match host_and_port.rsplit_once(':') {
        Some((host, port)) if port.bytes().all(|byte| byte.is_ascii_digit()) => host,
        _ => host_and_port,
    }
}

/// Whether `character` is one of the quotes that stand around a path: `"`, `'`
/// or `` ` ``.
fn is_quote(character: char) -> bool {
    matches!(character, '"' | '\'' | '`')
}
