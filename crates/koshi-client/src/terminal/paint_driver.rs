//! The client's paint driver and the output buffer every frame passes through.
//!
//! [`PaintDriver`] keeps the cells the terminal shows and writes the cells of
//! each new frame that differ from them. A frame whose caller lists the only
//! rows that can differ draws and compares those rows alone, and writes the
//! same bytes as a frame that draws every row. [`TerminalOutputBackend`]
//! writes each frame's cells and cursor into a [`TerminalOutput`]. It holds
//! the bytes and writes them to the terminal at its flush, or each time
//! [`TERMINAL_OUTPUT_SLICE_BYTE_COUNT`] bytes are held. Example: a frame of
//! 150 000 bytes leaves in three writes of 65 536, 65 536 and 18 928 bytes.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::io::{self, Write};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;

use ratatui::backend::{Backend, ClearType, CrosstermBackend, IntoCrossterm, WindowSize};
use ratatui::buffer::{Buffer, Cell, CellDiffOption, CellWidth};
use ratatui::crossterm::cursor::MoveTo;
use ratatui::crossterm::queue;
use ratatui::crossterm::style::{
    Color as CrosstermColor, Colors, Print, SetBackgroundColor, SetColors, SetForegroundColor,
    SetUnderlineColor,
};
use ratatui::layout::{Position, Rect, Size as RatatuiSize};
use ratatui::style::{Color, Modifier};

use koshi_core::display_width::compute_character_display_width;
use koshi_core::geometry::Size;
use koshi_renderer::render::hyperlink::{
    format_hyperlink_open_sequence, format_hyperlink_written_id, split_linked_cell_symbol,
    HYPERLINK_CLOSE_SEQUENCE,
};
use koshi_renderer::snapshot::RenderSnapshot;
use koshi_renderer::DrawnRows;

/// The most bytes one write to the terminal carries, and the most bytes a
/// [`TerminalOutput`] holds: 64 KiB.
pub(crate) const TERMINAL_OUTPUT_SLICE_BYTE_COUNT: usize = 65_536;

/// The bytes on their way to the terminal: `held_bytes`, then `terminal_sink`.
struct HeldTerminalOutput {
    /// The bytes not yet written to `terminal_sink`. Never more than
    /// [`TERMINAL_OUTPUT_SLICE_BYTE_COUNT`] bytes.
    held_bytes: Vec<u8>,
    /// The terminal the bytes go to: standard output in a running client.
    terminal_sink: Box<dyn Write>,
}

impl HeldTerminalOutput {
    /// Append `output_bytes` to the held bytes. Each time the held bytes reach
    /// [`TERMINAL_OUTPUT_SLICE_BYTE_COUNT`], they go to `terminal_sink` in one
    /// write, and the held bytes start again empty.
    ///
    /// # Errors
    /// The write error of `terminal_sink`. The held bytes and the rest of
    /// `output_bytes` are dropped.
    fn hold_output_bytes(&mut self, mut output_bytes: &[u8]) -> io::Result<()> {
        while self.held_bytes.len() + output_bytes.len() >= TERMINAL_OUTPUT_SLICE_BYTE_COUNT {
            let (slice_fill_bytes, remaining_output_bytes) =
                output_bytes.split_at(TERMINAL_OUTPUT_SLICE_BYTE_COUNT - self.held_bytes.len());
            let write_result = if self.held_bytes.is_empty() {
                self.terminal_sink.write_all(slice_fill_bytes)
            } else {
                self.held_bytes.extend_from_slice(slice_fill_bytes);
                self.terminal_sink.write_all(&self.held_bytes)
            };
            self.held_bytes.clear();
            write_result?;
            output_bytes = remaining_output_bytes;
        }
        self.held_bytes.extend_from_slice(output_bytes);
        Ok(())
    }

    /// Write every held byte to `terminal_sink` in one write, then flush
    /// `terminal_sink`. With no held byte, only the flush runs.
    ///
    /// # Errors
    /// The write or flush error of `terminal_sink`. The held bytes are dropped
    /// either way.
    fn write_out_held_bytes(&mut self) -> io::Result<()> {
        let write_result = self.terminal_sink.write_all(&self.held_bytes);
        self.held_bytes.clear();
        write_result?;
        self.terminal_sink.flush()
    }
}

/// One handle to the bytes this client writes to its terminal.
///
/// A write holds its bytes, and [`TERMINAL_OUTPUT_SLICE_BYTE_COUNT`] held
/// bytes go to the terminal at once. A flush writes every held byte to the
/// terminal. On a handle from [`TerminalOutput::build_held_flush_output`], a
/// flush writes nothing.
pub(crate) struct TerminalOutput {
    /// The held bytes and the terminal, shared by every handle built from one
    /// [`TerminalOutput::from_terminal_sink`].
    held_terminal_output: Rc<RefCell<HeldTerminalOutput>>,
    /// The URI each written link id of the frame being drawn names.
    hyperlink_uri_by_written_id: Rc<RefCell<HashMap<String, Arc<str>>>>,
    /// Whether a flush through this handle writes nothing.
    is_flush_held: bool,
}

impl TerminalOutput {
    /// A handle to an empty output in front of `terminal_sink`. It reserves
    /// [`TERMINAL_OUTPUT_SLICE_BYTE_COUNT`] bytes, and its flush writes every
    /// held byte to `terminal_sink`.
    pub(crate) fn from_terminal_sink(terminal_sink: Box<dyn Write>) -> Self {
        Self {
            held_terminal_output: Rc::new(RefCell::new(HeldTerminalOutput {
                held_bytes: Vec::with_capacity(TERMINAL_OUTPUT_SLICE_BYTE_COUNT),
                terminal_sink,
            })),
            hyperlink_uri_by_written_id: Rc::new(RefCell::new(HashMap::new())),
            is_flush_held: false,
        }
    }

    /// A second handle to the same held bytes, whose flush writes nothing. A
    /// [`TerminalOutputBackend`] over it writes a frame's cells and cursor
    /// commands into the held bytes, and they leave at this output's own
    /// flush.
    pub(crate) fn build_held_flush_output(&self) -> Self {
        Self {
            held_terminal_output: Rc::clone(&self.held_terminal_output),
            hyperlink_uri_by_written_id: Rc::clone(&self.hyperlink_uri_by_written_id),
            is_flush_held: true,
        }
    }

    /// Replace the URI written for each written link id of the frame drawn
    /// next. A written id the map does not hold draws its glyph with no link.
    pub(crate) fn set_hyperlink_uri_by_written_id(
        &self,
        hyperlink_uri_by_written_id: HashMap<String, Arc<str>>,
    ) {
        *self.hyperlink_uri_by_written_id.borrow_mut() = hyperlink_uri_by_written_id;
    }

    /// The handle to the URIs written for the frame drawn next.
    fn get_hyperlink_uri_by_written_id(&self) -> Rc<RefCell<HashMap<String, Arc<str>>>> {
        Rc::clone(&self.hyperlink_uri_by_written_id)
    }
}

/// The URI each written link id of `render_snapshot` names: one entry over
/// every pane's kept links, keyed by the id its cells draw.
///
/// Example: pane 4 at frame position 3, holding link number 17 toward
/// `https://example.com`, gives the key `koshi-4-17`.
pub(crate) fn build_hyperlink_uri_by_written_id(
    render_snapshot: &RenderSnapshot,
) -> HashMap<String, Arc<str>> {
    let mut hyperlink_uri_by_written_id = HashMap::new();
    for pane_snapshot in &render_snapshot.pane_snapshots {
        for pane_hyperlink in &pane_snapshot.hyperlinks {
            let Some(hyperlink_pane_number) = pane_snapshot.hyperlink_pane_number else {
                continue;
            };
            hyperlink_uri_by_written_id.insert(
                format_hyperlink_written_id(hyperlink_pane_number, pane_hyperlink.link_number),
                Arc::clone(&pane_hyperlink.uri),
            );
        }
    }
    hyperlink_uri_by_written_id
}

impl Write for TerminalOutput {
    fn write(&mut self, output_bytes: &[u8]) -> io::Result<usize> {
        self.held_terminal_output
            .borrow_mut()
            .hold_output_bytes(output_bytes)?;
        Ok(output_bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        if self.is_flush_held {
            return Ok(());
        }
        self.held_terminal_output
            .borrow_mut()
            .write_out_held_bytes()
    }
}

/// The backend a running client paints through. Its cells go into one handle
/// of a [`TerminalOutput`], and its cursor, clear and flush commands go
/// through a `CrosstermBackend` over a second handle to the same held bytes.
/// Every byte reaches the held bytes in call order. Neither handle's flush
/// writes anything.
///
/// [`Backend::draw`] writes the bytes `CrosstermBackend::draw` writes for the
/// cells in the order [`Backend::draw`] puts them in, and allocates nothing.
/// Example: one cell `x` in bold at `(3, 0)` writes
/// `ESC [ 1 ; 4 H`, `ESC [ 1 m`, `x`, then `ESC [ 39 m`, `ESC [ 49 m`,
/// `ESC [ 59 m` and `ESC [ 0 m`.
pub(crate) struct TerminalOutputBackend {
    /// The backend of every command other than the drawn cells.
    crossterm_backend: CrosstermBackend<TerminalOutput>,
    /// The handle the drawn cells are written into.
    cell_output: TerminalOutput,
}

impl TerminalOutputBackend {
    /// A backend whose two handles write into the held bytes of
    /// `terminal_output`.
    pub(crate) fn from_terminal_output(terminal_output: &TerminalOutput) -> Self {
        Self {
            crossterm_backend: CrosstermBackend::new(terminal_output.build_held_flush_output()),
            cell_output: terminal_output.build_held_flush_output(),
        }
    }
}

impl Backend for TerminalOutputBackend {
    type Error = io::Error;

    /// Write each of `cell_updates`, in order: `MoveTo` its cell unless it
    /// follows the last written cell on the same row, the attribute changes
    /// from the last written cell ([`write_modifier_change`]), `SetColors`
    /// when its foreground or background differs, `SetUnderlineColor` when its
    /// underline color differs, then its symbol. The first cell is compared
    /// with no attribute and reset colors. The foreground, background and
    /// underline colors and the attributes are reset after the last cell.
    ///
    /// The cells of one hyperlink form one run: the open sequence is written
    /// once, when the run starts, then each cell writes its glyph alone while
    /// the next cell is the next column of the same row in the same link. The
    /// open sequence names the run's written id and the URI the output holds
    /// for it. A written id the output holds no URI for writes its glyph with
    /// no link. The close sequence is written before a `MoveTo`, before a cell
    /// of another link or of no link, and before the resets. A frame with no
    /// link writes the bytes it wrote before links existed.
    ///
    /// The cells are written in the order of `cell_updates`, except the cells
    /// that follow a glyph and lie under it ([`is_cell_under_glyph`]): they
    /// are written before the glyph, and the cell after the glyph gets its
    /// own `MoveTo`. Example: `⚠️` (`U+26A0` `U+FE0F`) at `(0, 0)`, a blank at
    /// `(1, 0)` and `x` at `(2, 0)` write `ESC [ 1 ; 2 H`, the blank,
    /// `ESC [ 1 ; 1 H`, `⚠️`, `ESC [ 1 ; 3 H`, then `x`.
    ///
    /// The cell after a cell of uncertain drawn width
    /// ([`find_uncertain_drawn_width`]) gets its own `MoveTo` too. Example:
    /// `⌚︎` (`U+231A` `U+FE0E`) at `(0, 0)` and `x` at `(1, 0)` write
    /// `ESC [ 1 ; 1 H`, `⌚︎`, `ESC [ 1 ; 2 H`, then `x`.
    fn draw<'a, I>(&mut self, cell_updates: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        let mut foreground_color = Color::Reset;
        let mut background_color = Color::Reset;
        let mut underline_color = Color::Reset;
        let mut modifier = Modifier::empty();
        let mut last_position: Option<Position> = None;
        let mut cell_updates = cell_updates.peekable();
        let mut held_glyph_update: Option<(u16, u16, &'a Cell)> = None;
        let ordered_cell_updates = std::iter::from_fn(|| {
            let glyph_update = match held_glyph_update.take() {
                Some(glyph_update) => glyph_update,
                None => cell_updates.next()?,
            };
            match cell_updates
                .next_if(|cell_update| is_cell_under_glyph(*cell_update, glyph_update))
            {
                Some(covered_cell_update) => {
                    held_glyph_update = Some(glyph_update);
                    Some(covered_cell_update)
                }
                None => Some(glyph_update),
            }
        });
        let hyperlink_uri_by_written_id = self.cell_output.get_hyperlink_uri_by_written_id();
        let hyperlink_uri_by_written_id = hyperlink_uri_by_written_id.borrow();
        let mut open_written_id: Option<&'a str> = None;
        for (column_index, row_index, cell) in ordered_cell_updates {
            let is_after_last_cell = last_position.is_some_and(|last_position| {
                last_position.y == row_index && last_position.x.checked_add(1) == Some(column_index)
            });
            let linked_cell = split_linked_cell_symbol(cell.symbol());
            let continues_open_link = is_after_last_cell
                && match (open_written_id, linked_cell) {
                    (Some(open_written_id), Some((cell_written_id, _))) => {
                        cell_written_id == open_written_id
                    }
                    _ => false,
                };
            if !continues_open_link && open_written_id.take().is_some() {
                self.cell_output
                    .write_all(HYPERLINK_CLOSE_SEQUENCE.as_bytes())?;
            }
            if !is_after_last_cell {
                queue!(self.cell_output, MoveTo(column_index, row_index))?;
            }
            last_position = Some(Position::new(column_index, row_index));
            if cell.modifier != modifier {
                write_modifier_change(&mut self.cell_output, modifier, cell.modifier)?;
                modifier = cell.modifier;
            }
            if cell.fg != foreground_color || cell.bg != background_color {
                queue!(
                    self.cell_output,
                    SetColors(Colors::new(
                        cell.fg.into_crossterm(),
                        cell.bg.into_crossterm()
                    ))
                )?;
                foreground_color = cell.fg;
                background_color = cell.bg;
            }
            if cell.underline_color != underline_color {
                queue!(
                    self.cell_output,
                    SetUnderlineColor(cell.underline_color.into_crossterm())
                )?;
                underline_color = cell.underline_color;
            }
            match linked_cell {
                Some((cell_written_id, glyph)) => {
                    if open_written_id.is_none() {
                        if let Some(uri) = hyperlink_uri_by_written_id.get(cell_written_id) {
                            let open_sequence =
                                format_hyperlink_open_sequence(cell_written_id, uri);
                            self.cell_output.write_all(open_sequence.as_bytes())?;
                            open_written_id = Some(cell_written_id);
                        }
                    }
                    queue!(self.cell_output, Print(glyph))?;
                }
                None => queue!(self.cell_output, Print(cell.symbol()))?,
            }
            if find_uncertain_drawn_width(cell).is_some() {
                last_position = None;
            }
        }
        if open_written_id.take().is_some() {
            self.cell_output
                .write_all(HYPERLINK_CLOSE_SEQUENCE.as_bytes())?;
        }
        queue!(
            self.cell_output,
            SetForegroundColor(CrosstermColor::Reset),
            SetBackgroundColor(CrosstermColor::Reset),
            SetUnderlineColor(CrosstermColor::Reset),
        )?;
        self.cell_output.write_all(b"\x1b[0m")
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        self.crossterm_backend.hide_cursor()
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        self.crossterm_backend.show_cursor()
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        self.crossterm_backend.get_cursor_position()
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        self.crossterm_backend.set_cursor_position(position)
    }

    fn clear(&mut self) -> io::Result<()> {
        self.crossterm_backend.clear()
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        self.crossterm_backend.clear_region(clear_type)
    }

    fn size(&self) -> io::Result<RatatuiSize> {
        self.crossterm_backend.size()
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        self.crossterm_backend.window_size()
    }

    fn flush(&mut self) -> io::Result<()> {
        Backend::flush(&mut self.crossterm_backend)
    }
}

/// Return whether `cell_update` lies under the glyph of `glyph_update`: on the
/// glyph's row, right of the glyph's column, and inside the columns of the
/// glyph's cell width ([`CellWidth::cell_width`]). Example: with `漢` at
/// `(4, 1)`, the cell at `(5, 1)` lies under it, and the cells at `(4, 1)`,
/// `(6, 1)` and `(5, 2)` do not.
fn is_cell_under_glyph(cell_update: (u16, u16, &Cell), glyph_update: (u16, u16, &Cell)) -> bool {
    let (column_index, row_index, _) = cell_update;
    let (glyph_column_index, glyph_row_index, glyph_cell) = glyph_update;
    let glyph_end_column_index = u32::from(glyph_column_index) + u32::from(glyph_cell.cell_width());
    row_index == glyph_row_index
        && column_index > glyph_column_index
        && u32::from(column_index) < glyph_end_column_index
}

/// The glyph `symbol` draws: what follows a linked cell's symbol prefix, and
/// the whole symbol for a cell in no link.
///
/// Example: `ESC ] 8 ; id=koshi-1-17 ESC \ x` gives `x`, and `x` gives `x`.
pub(crate) fn get_drawn_glyph(symbol: &str) -> &str {
    split_linked_cell_symbol(symbol).map_or(symbol, |(_, glyph)| glyph)
}

/// The most columns a terminal can draw the symbol of `cell` across, when a
/// terminal can draw it across another number of columns than the cell's width
/// ([`CellWidth::cell_width`]): the larger of that width and the sum of the
/// columns each character of the symbol takes alone
/// ([`compute_character_display_width`]). `None` for a symbol of one
/// character, and for a symbol whose characters together take the cell's
/// width.
///
/// Example: `👨‍👩‍👧` in a 2-column cell gives `Some(6)`, `👍🏽` in a 2-column
/// cell gives `Some(4)`, `⌚︎` (`U+231A` `U+FE0E`) in a 1-column cell gives
/// `Some(2)`, and `⚠️` (`U+26A0` `U+FE0F`) in a 2-column cell gives
/// `Some(2)`. `🇯🇵` in a 2-column cell and `é` (`e` `U+0301`) in a 1-column
/// cell give `None`.
fn find_uncertain_drawn_width(cell: &Cell) -> Option<u16> {
    let symbol = get_drawn_glyph(cell.symbol());
    if symbol.chars().count() < 2 {
        return None;
    }
    let character_width_sum: usize = symbol
        .chars()
        .map(|character| compute_character_display_width(character).unwrap_or(0))
        .sum();
    let character_width_sum = u16::try_from(character_width_sum).unwrap_or(u16::MAX);
    let cell_width = cell.cell_width();
    if character_width_sum == cell_width {
        return None;
    }
    Some(character_width_sum.max(cell_width))
}

/// `cell_updates`, the cells of `next_buffer` that differ from `shown_buffer`
/// in diff order, with the cells around each cell of uncertain drawn width
/// ([`find_uncertain_drawn_width`]) written again. Right after such a cell
/// come, in column order on its row:
///
/// 1. Each cell under it ([`CellWidth::cell_width`]) whose symbol differs
///    from the shown one.
/// 2. Every cell from the end of its width up to its uncertain drawn width,
///    cut at the end of the row. A cell of uncertain drawn width among them
///    is followed by every cell under it, and the run reaches at least its own
///    uncertain drawn width.
///
/// A cell that [`CellDiffOption::Skip`] marks is left out of both. A cell of
/// `cell_updates` that one of these runs already wrote is left out.
///
/// Example: in a row `👨‍👩‍👧abcd` where only `👨‍👩‍👧` changed, the updates
/// are `👨‍👩‍👧` at column 0, then `a`, `b`, `c` and `d` at columns 2 to 5.
fn add_uncertain_width_repairs<'cells>(
    mut cell_updates: impl Iterator<Item = (u16, u16, &'cells Cell)>,
    shown_buffer: &'cells Buffer,
    next_buffer: &'cells Buffer,
) -> impl Iterator<Item = (u16, u16, &'cells Cell)> {
    let mut queued_repairs = VecDeque::new();
    let mut repaired_run_end: Option<Position> = None;
    std::iter::from_fn(move || {
        if let Some(queued_repair) = queued_repairs.pop_front() {
            return Some(queued_repair);
        }
        let (column_index, row_index, cell) =
            cell_updates.find(|(column_index, row_index, _)| {
                repaired_run_end.is_none_or(|repaired_run_end| {
                    *row_index != repaired_run_end.y || *column_index >= repaired_run_end.x
                })
            })?;
        if let Some(run_end_column_index) = queue_uncertain_width_repairs(
            Position::new(column_index, row_index),
            cell,
            shown_buffer,
            next_buffer,
            &mut queued_repairs,
        ) {
            repaired_run_end = Some(Position::new(run_end_column_index, row_index));
        }
        Some((column_index, row_index, cell))
    })
}

/// Queue on `queued_repairs` the cells of `next_buffer` that
/// [`add_uncertain_width_repairs`] writes right after `cell`, which sits at
/// `cell_position`, and return the column after the last column its run
/// reaches. `None`, with nothing queued, when `cell` has no uncertain drawn
/// width ([`find_uncertain_drawn_width`]).
fn queue_uncertain_width_repairs<'cells>(
    cell_position: Position,
    cell: &Cell,
    shown_buffer: &Buffer,
    next_buffer: &'cells Buffer,
    queued_repairs: &mut VecDeque<(u16, u16, &'cells Cell)>,
) -> Option<u16> {
    let uncertain_drawn_width = find_uncertain_drawn_width(cell)?;
    let Position {
        x: column_index,
        y: row_index,
    } = cell_position;
    let row_end_column_index = next_buffer.area.right();
    let covered_end_column_index = column_index
        .saturating_add(cell.cell_width())
        .min(row_end_column_index);
    for covered_column_index in column_index + 1..covered_end_column_index {
        let covered_cell = &next_buffer[(covered_column_index, row_index)];
        if covered_cell.diff_option != CellDiffOption::Skip
            && covered_cell.symbol() != shown_buffer[(covered_column_index, row_index)].symbol()
        {
            queued_repairs.push_back((covered_column_index, row_index, covered_cell));
        }
    }
    let mut run_end_column_index = column_index
        .saturating_add(uncertain_drawn_width)
        .min(row_end_column_index)
        .max(covered_end_column_index);
    let mut repaired_column_index = covered_end_column_index;
    while repaired_column_index < run_end_column_index {
        let repaired_cell = &next_buffer[(repaired_column_index, row_index)];
        let next_column_offset = match find_uncertain_drawn_width(repaired_cell) {
            Some(nested_uncertain_drawn_width) => {
                run_end_column_index = run_end_column_index.max(
                    repaired_column_index
                        .saturating_add(nested_uncertain_drawn_width)
                        .min(row_end_column_index),
                );
                1
            }
            None => repaired_cell.cell_width().max(1),
        };
        if repaired_cell.diff_option != CellDiffOption::Skip {
            queued_repairs.push_back((repaired_column_index, row_index, repaired_cell));
        }
        repaired_column_index = repaired_column_index.saturating_add(next_column_offset);
    }
    Some(run_end_column_index.max(repaired_column_index))
}

/// Write the SGR sequences that change the text attributes from
/// `previous_modifier` to `next_modifier`, in the order `CrosstermBackend`
/// writes them. First, for each removed attribute: `ESC [ 27 m` (reverse);
/// `ESC [ 22 m` (bold or dim), then `ESC [ 2 m` when `next_modifier` holds
/// dim and `ESC [ 1 m` when it holds bold; `ESC [ 23 m` (italic);
/// `ESC [ 24 m` (underline); `ESC [ 29 m` (crossed out); `ESC [ 28 m`
/// (hidden); and `ESC [ 25 m` (slow or rapid blink). Then, for each added
/// attribute: `ESC [ 7 m` (reverse); `ESC [ 1 m` (bold); `ESC [ 3 m`
/// (italic); `ESC [ 4 m` (underline); `ESC [ 2 m` (dim); `ESC [ 9 m`
/// (crossed out); `ESC [ 8 m` (hidden); `ESC [ 5 m` (slow blink); and
/// `ESC [ 6 m` (rapid blink). An added bold or dim writes nothing in this
/// second list when a removed bold or dim wrote `ESC [ 22 m`.
fn write_modifier_change(
    writer: &mut impl Write,
    previous_modifier: Modifier,
    next_modifier: Modifier,
) -> io::Result<()> {
    let removed_modifier = previous_modifier - next_modifier;
    if removed_modifier.contains(Modifier::REVERSED) {
        writer.write_all(b"\x1b[27m")?;
    }
    let is_intensity_reset =
        removed_modifier.contains(Modifier::BOLD) || removed_modifier.contains(Modifier::DIM);
    if is_intensity_reset {
        writer.write_all(b"\x1b[22m")?;
        if next_modifier.contains(Modifier::DIM) {
            writer.write_all(b"\x1b[2m")?;
        }
        if next_modifier.contains(Modifier::BOLD) {
            writer.write_all(b"\x1b[1m")?;
        }
    }
    if removed_modifier.contains(Modifier::ITALIC) {
        writer.write_all(b"\x1b[23m")?;
    }
    if removed_modifier.contains(Modifier::UNDERLINED) {
        writer.write_all(b"\x1b[24m")?;
    }
    if removed_modifier.contains(Modifier::CROSSED_OUT) {
        writer.write_all(b"\x1b[29m")?;
    }
    if removed_modifier.contains(Modifier::HIDDEN) {
        writer.write_all(b"\x1b[28m")?;
    }
    if removed_modifier.contains(Modifier::SLOW_BLINK)
        || removed_modifier.contains(Modifier::RAPID_BLINK)
    {
        writer.write_all(b"\x1b[25m")?;
    }
    let added_modifier = next_modifier - previous_modifier;
    if added_modifier.contains(Modifier::REVERSED) {
        writer.write_all(b"\x1b[7m")?;
    }
    if added_modifier.contains(Modifier::BOLD) && !is_intensity_reset {
        writer.write_all(b"\x1b[1m")?;
    }
    if added_modifier.contains(Modifier::ITALIC) {
        writer.write_all(b"\x1b[3m")?;
    }
    if added_modifier.contains(Modifier::UNDERLINED) {
        writer.write_all(b"\x1b[4m")?;
    }
    if added_modifier.contains(Modifier::DIM) && !is_intensity_reset {
        writer.write_all(b"\x1b[2m")?;
    }
    if added_modifier.contains(Modifier::CROSSED_OUT) {
        writer.write_all(b"\x1b[9m")?;
    }
    if added_modifier.contains(Modifier::HIDDEN) {
        writer.write_all(b"\x1b[8m")?;
    }
    if added_modifier.contains(Modifier::SLOW_BLINK) {
        writer.write_all(b"\x1b[5m")?;
    }
    if added_modifier.contains(Modifier::RAPID_BLINK) {
        writer.write_all(b"\x1b[6m")?;
    }
    Ok(())
}

/// Return the indices of the cells of row `row_index` in a buffer whose rows
/// are `row_width` cells wide. Example: row `2` of 80-cell rows is `160..240`.
fn compute_row_cell_range(row_index: usize, row_width: usize) -> Range<usize> {
    row_index * row_width..(row_index + 1) * row_width
}

/// What the terminal shows, as far as a [`PaintDriver`] knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShownScreen {
    /// The cells of the last frame the driver drew, and its cursor.
    DrawnFrame {
        /// Where the last frame showed the cursor, or `None` when it hid it.
        cursor_position: Option<Position>,
    },
    /// Blank cells, after the caller erased the screen or before the first
    /// frame.
    Cleared,
    /// Cells the driver cannot name: the output of a frame failed after part
    /// of it could have reached the terminal.
    Unknown,
}

/// The client's paint driver: the cells its terminal shows, and the backend
/// that writes the cells of each new frame that differ from them.
///
/// [`PaintDriver::draw_frame`] makes the same backend calls, in the same
/// order, as `ratatui::Terminal::draw` with a full-screen viewport, except
/// the cells it writes again around a cell of uncertain drawn width
/// ([`add_uncertain_width_repairs`]). It reads no terminal size: the caller
/// passes the size from the last resize event.
pub(crate) struct PaintDriver<B: Backend> {
    /// The backend each frame's cells and cursor go through.
    pub(crate) backend: B,
    /// The cells the terminal shows after the last drawn frame.
    shown_buffer: Buffer,
    /// The buffer each frame renders into. Between frames its cells hold
    /// nothing a frame reads.
    next_buffer: Buffer,
    /// The listed rows of `shown_buffer`, one under another, for a frame that
    /// draws listed rows.
    shown_rows_buffer: Buffer,
    /// The listed rows of `next_buffer`, one under another, for a frame that
    /// draws listed rows.
    drawn_rows_buffer: Buffer,
    /// What the terminal shows.
    shown_screen: ShownScreen,
}

impl<B: Backend> PaintDriver<B> {
    /// A driver for a blank terminal of `terminal_size`.
    pub(crate) fn from_backend(backend: B, terminal_size: Size) -> Self {
        let terminal_area = Rect::new(0, 0, terminal_size.column_count, terminal_size.row_count);
        Self {
            backend,
            shown_buffer: Buffer::empty(terminal_area),
            next_buffer: Buffer::empty(terminal_area),
            shown_rows_buffer: Buffer::empty(Rect::ZERO),
            drawn_rows_buffer: Buffer::empty(Rect::ZERO),
            shown_screen: ShownScreen::Cleared,
        }
    }

    /// Draw one frame on a terminal of `terminal_size`.
    ///
    /// `render_frame` renders the frame and returns the cursor position, or
    /// `None` to hide the cursor. `changed_rows` lists, in ascending order
    /// with none repeated, the only rows in which the frame can differ from
    /// the last frame this driver drew, or is `None` when any row can differ.
    ///
    /// The frame draws only the listed rows when the last frame this driver
    /// drew is what the terminal shows, `terminal_size` is that frame's size,
    /// and every listed row lies inside it. `render_frame` then gets the
    /// frame buffer with its cells as they are and [`DrawnRows::Listed`], and
    /// draws each listed row whole. The backend gets:
    ///
    /// 1. One [`Backend::draw`] with every cell of a listed row that differs
    ///    from the shown cell, as a whole-buffer diff gives them, and the cells
    ///    [`add_uncertain_width_repairs`] adds.
    /// 2. `hide_cursor`, or `show_cursor` then `set_cursor_position`.
    /// 3. `flush`.
    ///
    /// Any other frame draws every row. `render_frame` gets a blank buffer of
    /// `terminal_size` and [`DrawnRows::Every`], and the backend gets:
    ///
    /// 1. When [`Self::needs_screen_erase`] is `true` for `terminal_size`, a
    ///    clear of the whole screen, two when the terminal is narrower than
    ///    the last frame. After a clear, every cell that is not blank is
    ///    drawn.
    /// 2. Every cell that differs from the shown cells, and the cells
    ///    [`add_uncertain_width_repairs`] adds ([`Backend::draw`]).
    /// 3. `hide_cursor`, or `show_cursor` then `set_cursor_position`.
    /// 4. `flush`.
    ///
    /// A frame with no changed cell and the cursor of the last drawn frame
    /// makes no backend call, and writes no byte.
    ///
    /// Both write the same bytes when every row outside `changed_rows` equals
    /// the shown row, and no cell of the shown or the new frame is wider than
    /// the columns from it to the end of its row. Example: a frame that changes
    /// only cell `(3, 0)`, to `x`, and puts the cursor at `(4, 0)` draws the
    /// one cell `x` at column 3 of row 0, then `show_cursor` and
    /// `set_cursor_position` at `(4, 0)`. A `CrosstermBackend` writes those two
    /// as `ESC [ ? 25 h` and `ESC [ 1 ; 5 H`.
    ///
    /// # Errors
    /// The backend's error. The shown screen is then unknown, and the next
    /// frame clears it.
    pub(crate) fn draw_frame(
        &mut self,
        terminal_size: Size,
        changed_rows: Option<&[u16]>,
        render_frame: impl FnOnce(&mut Buffer, DrawnRows<'_>) -> Option<Position>,
    ) -> Result<(), B::Error> {
        let frame_area = Rect::new(0, 0, terminal_size.column_count, terminal_size.row_count);
        let listed_rows = changed_rows.filter(|changed_rows| {
            matches!(self.shown_screen, ShownScreen::DrawnFrame { .. })
                && frame_area == self.shown_buffer.area
                && changed_rows
                    .windows(2)
                    .all(|row_pair| row_pair[0] < row_pair[1])
                && changed_rows
                    .last()
                    .is_none_or(|last_row| *last_row < frame_area.height)
        });
        if let Some(listed_rows) = listed_rows {
            let cursor_position =
                render_frame(&mut self.next_buffer, DrawnRows::Listed(listed_rows));
            if let Err(backend_error) = self.write_listed_rows(listed_rows, cursor_position) {
                self.shown_screen = ShownScreen::Unknown;
                return Err(backend_error);
            }
            self.shown_screen = ShownScreen::DrawnFrame { cursor_position };
            let row_width = usize::from(frame_area.width);
            for listed_row in listed_rows {
                let row_cells = compute_row_cell_range(usize::from(*listed_row), row_width);
                self.shown_buffer.content[row_cells.clone()]
                    .clone_from_slice(&self.next_buffer.content[row_cells]);
            }
            return Ok(());
        }
        self.next_buffer.resize(frame_area);
        self.next_buffer.reset();
        let cursor_position = render_frame(&mut self.next_buffer, DrawnRows::Every);
        if let Err(backend_error) = self.write_frame(terminal_size, cursor_position) {
            self.shown_screen = ShownScreen::Unknown;
            return Err(backend_error);
        }
        std::mem::swap(&mut self.shown_buffer, &mut self.next_buffer);
        self.shown_screen = ShownScreen::DrawnFrame { cursor_position };
        Ok(())
    }

    /// The cells the terminal shows, or `None` unless they are those of the last
    /// frame this driver drew.
    pub(crate) fn get_shown_buffer(&self) -> Option<&Buffer> {
        matches!(self.shown_screen, ShownScreen::DrawnFrame { .. }).then_some(&self.shown_buffer)
    }

    /// Return whether the next frame of `terminal_size` that draws every row
    /// clears the whole screen first: `terminal_size` differs from the size
    /// of the last frame this driver drew, or of the blank terminal it was
    /// built for, or the shown screen is unknown
    /// ([`Self::mark_shown_screen_unknown`]). A frame that would draw listed
    /// rows draws every row when this is `true`.
    ///
    /// Example: after a frame of 80×24, a frame of 100×30 clears the screen,
    /// and the next frame of 100×30 does not.
    pub(crate) fn needs_screen_erase(&self, terminal_size: Size) -> bool {
        let frame_area = Rect::new(0, 0, terminal_size.column_count, terminal_size.row_count);
        frame_area != self.shown_buffer.area || self.shown_screen == ShownScreen::Unknown
    }

    /// Write the clears, the changed cells of `self.next_buffer`, the cursor
    /// at `cursor_position` and the flush that [`Self::draw_frame`] lists for
    /// a frame of `terminal_size` that draws every row.
    fn write_frame(
        &mut self,
        terminal_size: Size,
        cursor_position: Option<Position>,
    ) -> Result<(), B::Error> {
        if self.needs_screen_erase(terminal_size) {
            let frame_area = Rect::new(0, 0, terminal_size.column_count, terminal_size.row_count);
            if frame_area.width < self.shown_buffer.area.width {
                self.backend.clear_region(ClearType::All)?;
            }
            self.backend.clear_region(ClearType::All)?;
            self.shown_buffer.resize(frame_area);
            self.shown_buffer.reset();
        }
        let mut changed_cells = add_uncertain_width_repairs(
            self.shown_buffer.diff_iter(&self.next_buffer),
            &self.shown_buffer,
            &self.next_buffer,
        )
        .peekable();
        if changed_cells.peek().is_none()
            && self.shown_screen == (ShownScreen::DrawnFrame { cursor_position })
        {
            return Ok(());
        }
        self.backend.draw(changed_cells)?;
        self.write_cursor_and_flush(cursor_position)
    }

    /// Write the changed cells of the rows `listed_rows`, the cursor at
    /// `cursor_position` and the flush that [`Self::draw_frame`] lists for a
    /// frame that draws listed rows.
    ///
    /// The listed rows of the shown and the next buffer are stacked into two
    /// buffers one row each, in the order of `listed_rows`, and their diff
    /// goes to one [`Backend::draw`] with each row moved back to its own row.
    fn write_listed_rows(
        &mut self,
        listed_rows: &[u16],
        cursor_position: Option<Position>,
    ) -> Result<(), B::Error> {
        let row_width = usize::from(self.shown_buffer.area.width);
        let stacked_area = Rect::new(
            0,
            0,
            self.shown_buffer.area.width,
            u16::try_from(listed_rows.len()).unwrap_or(u16::MAX),
        );
        self.shown_rows_buffer.resize(stacked_area);
        self.drawn_rows_buffer.resize(stacked_area);
        for (stacked_row_index, listed_row) in listed_rows.iter().enumerate() {
            let row_cells = compute_row_cell_range(usize::from(*listed_row), row_width);
            let stacked_row_cells = compute_row_cell_range(stacked_row_index, row_width);
            self.shown_rows_buffer.content[stacked_row_cells.clone()]
                .clone_from_slice(&self.shown_buffer.content[row_cells.clone()]);
            self.drawn_rows_buffer.content[stacked_row_cells]
                .clone_from_slice(&self.next_buffer.content[row_cells]);
        }
        let changed_cells = add_uncertain_width_repairs(
            self.shown_rows_buffer.diff_iter(&self.drawn_rows_buffer),
            &self.shown_rows_buffer,
            &self.drawn_rows_buffer,
        )
        .map(|(column_index, stacked_row_index, changed_cell)| {
            (
                column_index,
                listed_rows[usize::from(stacked_row_index)],
                changed_cell,
            )
        });
        let mut changed_cells = changed_cells.peekable();
        if changed_cells.peek().is_none()
            && self.shown_screen == (ShownScreen::DrawnFrame { cursor_position })
        {
            return Ok(());
        }
        self.backend.draw(changed_cells)?;
        self.write_cursor_and_flush(cursor_position)
    }

    /// Hide the cursor, or show it and move it to `cursor_position`, then
    /// flush the backend.
    fn write_cursor_and_flush(
        &mut self,
        cursor_position: Option<Position>,
    ) -> Result<(), B::Error> {
        match cursor_position {
            None => self.backend.hide_cursor()?,
            Some(cursor_position) => {
                self.backend.show_cursor()?;
                self.backend.set_cursor_position(cursor_position)?;
            }
        }
        self.backend.flush()
    }

    /// Record that the terminal shows blank cells, after the caller erased
    /// the screen. The next frame draws every cell that is not blank, with no
    /// clear of its own.
    pub(crate) fn clear_shown_cells(&mut self) {
        self.shown_buffer.reset();
        self.shown_screen = ShownScreen::Cleared;
    }

    /// Record that the terminal can show cells other than the shown cells,
    /// after the output of a frame failed. The next frame clears the screen
    /// and draws every cell that is not blank.
    pub(crate) fn mark_shown_screen_unknown(&mut self) {
        self.shown_screen = ShownScreen::Unknown;
    }
}

#[cfg(test)]
mod tests;
