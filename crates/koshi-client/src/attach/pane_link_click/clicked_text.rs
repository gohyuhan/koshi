//! The text that this terminal shows around a clicked cell, and whether that text
//! names a file.
//!
//! The text comes from the frame this terminal painted last, so it is what the
//! person saw at the click. The session's answer never changes it.
//!
//! Example: the pane shows `src/main.rs:42: error`, and the click is on `main`.
//! The text names the file `main.rs` that the session read from `src/main.rs`. It
//! does not name `run.sh`, whatever the session answers.

use std::ops::Range;
use std::sync::Arc;

use koshi_core::command::GridPosition;
use koshi_core::geometry::{Point, Rect};
use koshi_core::ids::PaneId;
use koshi_core::text::remove_refused_characters;
use koshi_ipc::transfer::OsFamily;
use koshi_renderer::hit_test::{find_pane_content_rect, resolve_hit_region, HitRegion};
use koshi_renderer::snapshot::{FrameLayout, GridView, MouseFrame, PaneSnapshot, RenderSnapshot};
use koshi_terminal::grid::state::RowEnd;
use koshi_terminal::state::MAX_HYPERLINK_URI_BYTE_COUNT;
use koshi_terminal::style::Style;

use crate::attach::local_echo::PredictedEcho;
use crate::paste_classifier::{format_quoted_path, WordQuoting};

#[cfg(test)]
pub(super) mod tests;

/// The content of the frame this terminal painted last.
#[derive(Debug, Clone, Copy)]
pub(in crate::attach) struct ShownFrame<'a> {
    /// The session's frame.
    pub(in crate::attach) render_snapshot: &'a RenderSnapshot,
    /// What the paint drew over it for keys the session had not answered.
    pub(in crate::attach) predicted_echo: Option<&'a PredictedEcho>,
}

/// The text shown around one clicked cell of a pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::attach) struct ClickedText {
    /// The text of the cell's logical line, across soft wraps. It ends on each
    /// side at the first cell that the terminal does not show.
    text: String,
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

/// One pane of a painted frame, with what decides which of its cells show.
struct ShownPane<'a> {
    pane_snapshot: &'a PaneSnapshot,
    grid_view: &'a GridView,
    frame_layout: FrameLayout<'a>,
    /// Where the pane's content sits on the screen.
    content_rect: Rect,
}

/// The text that `shown_frame` shows around the cell `grid_position` of
/// `pane_id`. `mouse_frame` holds the layout of the same paint. `None` when that
/// paint does not show the cell.
pub(in crate::attach) fn read_clicked_text(
    shown_frame: ShownFrame<'_>,
    mouse_frame: &MouseFrame,
    pane_id: PaneId,
    grid_position: GridPosition,
) -> Option<ClickedText> {
    let echoed_snapshot = shown_frame.predicted_echo.and_then(|predicted_echo| {
        predicted_echo.build_echoed_snapshot(shown_frame.render_snapshot)
    });
    let pane_snapshot = echoed_snapshot
        .as_ref()
        .unwrap_or(shown_frame.render_snapshot)
        .pane_snapshots
        .iter()
        .find(|pane_snapshot| pane_snapshot.pane_id == pane_id)?;
    let frame_layout = mouse_frame.build_frame_layout();
    let shown_pane = ShownPane {
        pane_snapshot,
        grid_view: pane_snapshot.terminal_grid_view.as_ref()?,
        content_rect: find_pane_content_rect(frame_layout.clone(), pane_id)?,
        frame_layout,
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
        for (text_row_index, text_column_index) in self.list_line_cells(row_index) {
            if !self.is_cell_shown(text_row_index, text_column_index) {
                if clicked_byte_index.is_some() {
                    break;
                }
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
            text,
        })
    }

    /// The cells that hold text on the logical line of `row_index`, in reading
    /// order.
    fn list_line_cells(&self, row_index: u16) -> impl Iterator<Item = (u16, u16)> + '_ {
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
        (first_row_index..=last_row_index)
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
    /// pane's content, and no floating pane, no part of koshi and no image
    /// covers it.
    fn is_cell_shown(&self, row_index: u16, column_index: u16) -> bool {
        let screen_point = Point {
            column: self.content_rect.origin.column.saturating_add(column_index),
            row: self.content_rect.origin.row.saturating_add(row_index),
        };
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
        !is_covered_by_image
            && self.content_rect.is_point_inside(screen_point)
            && resolve_hit_region(self.frame_layout.clone(), screen_point)
                == HitRegion::PaneContent {
                    pane_id: self.pane_snapshot.pane_id,
                }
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
    ///
    /// - A clicked cell with an OSC 8 link: the link's URI is `link_text`, and
    ///   the name stands in the text.
    /// - Any other cell: `link_text` stands in the text and ends in the name. It
    ///   may not be one part of a quoted or escaped name with blanks
    ///   ([`is_part_of_name_with_blanks`](Self::is_part_of_name_with_blanks)).
    ///
    /// In both cases the click is on the name, on the folders written before
    /// it, or on the line and the column after it
    /// ([`is_clicked_name`](Self::is_clicked_name)). A name with a character that
    /// [`remove_refused_characters`] removes, or with two blanks in a row, is
    /// never shown. The name `my notes.md` may also stand as `my\ notes.md`.
    pub(super) fn is_file_shown(&self, link_text: &str, file_name: &str) -> bool {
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
        let shown_names = [
            file_name.to_string(),
            format_quoted_path(file_name, WordQuoting::Bare, OsFamily::Posix),
        ];
        match &self.clicked_link {
            ClickedLink::UnknownUri => false,
            ClickedLink::Uri(uri) => {
                **uri == *link_text
                    && shown_names.iter().any(|shown_name| {
                        self.text
                            .match_indices(shown_name.as_str())
                            .any(|(name_start, _)| {
                                self.is_clicked_name(
                                    self.find_path_start(name_start),
                                    name_start..name_start + shown_name.len(),
                                )
                            })
                    })
            }
            ClickedLink::NoLink => self.text.match_indices(link_text).any(|(path_start, _)| {
                let path_end = path_start + link_text.len();
                !self.is_part_of_name_with_blanks(path_start, path_end)
                    && shown_names.iter().any(|shown_name| {
                        link_text.ends_with(shown_name.as_str())
                            && self
                                .is_clicked_name(path_start, path_end - shown_name.len()..path_end)
                    })
            }),
        }
    }

    /// Where the folders written before the name at `name_start` begin, or
    /// `name_start` when no folder stands before it. A blank, a quote, `<`, `>`,
    /// `|`, `,` and `;` end the folders.
    fn find_path_start(&self, name_start: usize) -> usize {
        let text_before = &self.text[..name_start];
        if !text_before.ends_with(['/', '\\']) {
            return name_start;
        }
        text_before
            .char_indices()
            .rev()
            .find(|(_, character)| {
                character.is_whitespace()
                    || is_quote(*character)
                    || matches!(character, '<' | '>' | '|' | ',' | ';')
            })
            .map_or(0, |(byte_index, character)| {
                byte_index + character.len_utf8()
            })
    }

    /// Whether the bytes `name_range` are a whole file name of one style that the
    /// click is on, in a path that starts at `path_start`:
    ///
    /// - no `.` or `~` stands right before the path, and no letter, digit, `_`,
    ///   `-`, `/` or `\` stands between the path and the nearest blank, quote,
    ///   `<`, `>` or `|` before it;
    /// - the name starts the path, or a `/` or `\` stands before it;
    /// - no letter, digit, `_`, `-`, `/` or `\` stands between the name and the
    ///   nearest blank, quote, `<`, `>`, `|` or `:` after it;
    /// - the click is on the path, or on the line and the column after it;
    /// - every cell from the name to the click has the clicked cell's style.
    ///
    /// Example: in `run.sh.pdf` and in `run.sh(1).pdf`, `run.sh` is no whole
    /// name, whatever the style of the text after it.
    fn is_clicked_name(&self, path_start: usize, name_range: Range<usize>) -> bool {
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
        let is_name_start =
            name_range.start == path_start || self.text[..name_range.start].ends_with(['/', '\\']);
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
            && self.clicked_style_range.start <= name_range.start
            && name_range.end <= self.clicked_style_range.end
    }

    /// Whether the path in the bytes `path_start` to `path_end` can be one part
    /// of a name with blanks: it stands between a quote and a blank, or a `\`
    /// and a blank stand before it.
    ///
    /// Example: `report.pdf` in `'my report.pdf'` and in `my\ report.pdf`.
    fn is_part_of_name_with_blanks(&self, path_start: usize, path_end: usize) -> bool {
        let text_before = &self.text[..path_start];
        let text_after = &self.text[path_end..];
        (text_before.ends_with(is_quote) && text_after.starts_with(char::is_whitespace))
            || (text_before.ends_with(char::is_whitespace) && text_after.starts_with(is_quote))
            || text_before.ends_with("\\ ")
    }
}

/// Whether `character` is one of the quotes that stand around a path: `"`, `'`
/// or `` ` ``.
fn is_quote(character: char) -> bool {
    matches!(character, '"' | '\'' | '`')
}
