//! Tests for the paint driver and the terminal output: the driver writes the
//! same bytes as a ratatui `Terminal` with a full-screen viewport, a frame
//! that lists its changed rows writes the same bytes as one that draws every
//! row, a frame draws every row after cleared cells, an unknown screen, a
//! resize or a row list out of order or past the screen, held bytes leave at a
//! flush or in writes of 64 KiB, a resize and a failed frame clear the
//! screen, and a failed write drops the held bytes. The terminal output
//! backend writes the bytes of a `CrosstermBackend` for seeded cells, and
//! writes the cells under a glyph before the glyph. A terminal that reads the
//! bytes of a frame with a VS16 emoji shows each cell in its own column. A
//! cluster of uncertain drawn width writes again the cells that a terminal can
//! draw it over, and the cell after it gets its own move.

use super::*;

use std::num::{NonZeroU16, NonZeroU32};

use ratatui::backend::TestBackend;
use ratatui::buffer::CellDiffOption;
use ratatui::style::Style;
use ratatui::Terminal;

use koshi_core::process::PtySize;
use koshi_terminal::engine::TerminalEngine;
use koshi_test_support::output_workloads::SeededSequence;

/// A terminal sink that keeps every byte, the byte count of every write, and
/// how many flushes it took.
#[derive(Clone, Default)]
struct RecordingSink {
    recorded_bytes: Rc<RefCell<Vec<u8>>>,
    write_byte_counts: Rc<RefCell<Vec<usize>>>,
    is_next_write_failing: Rc<std::cell::Cell<bool>>,
    flush_count: Rc<std::cell::Cell<usize>>,
}

impl RecordingSink {
    fn take_recorded_bytes(&self) -> Vec<u8> {
        std::mem::take(&mut *self.recorded_bytes.borrow_mut())
    }

    fn take_write_byte_counts(&self) -> Vec<usize> {
        std::mem::take(&mut *self.write_byte_counts.borrow_mut())
    }
}

impl Write for RecordingSink {
    fn write(&mut self, output_bytes: &[u8]) -> io::Result<usize> {
        if self.is_next_write_failing.replace(false) {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "the test terminal is gone",
            ));
        }
        self.recorded_bytes
            .borrow_mut()
            .extend_from_slice(output_bytes);
        self.write_byte_counts.borrow_mut().push(output_bytes.len());
        Ok(output_bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flush_count.set(self.flush_count.get() + 1);
        Ok(())
    }
}

/// A `CrosstermBackend` over a [`RecordingSink`] that answers `size` with
/// `terminal_size` and reads no terminal. A ratatui `Terminal` over it writes
/// the bytes ratatui's own `draw` gives into the sink, with no terminal
/// attached. `is_draw_failing` makes the next `draw` fail with nothing written.
struct SizedCrosstermBackend {
    crossterm_backend: CrosstermBackend<RecordingSink>,
    terminal_size: RatatuiSize,
    is_draw_failing: bool,
}

impl SizedCrosstermBackend {
    fn from_sink(recording_sink: RecordingSink, terminal_size: Size) -> Self {
        Self {
            crossterm_backend: CrosstermBackend::new(recording_sink),
            terminal_size: RatatuiSize {
                width: terminal_size.column_count,
                height: terminal_size.row_count,
            },
            is_draw_failing: false,
        }
    }
}

impl Backend for SizedCrosstermBackend {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, cell_updates: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        if std::mem::take(&mut self.is_draw_failing) {
            return Err(io::Error::other("the test backend rejected the draw"));
        }
        self.crossterm_backend.draw(cell_updates)
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        self.crossterm_backend.hide_cursor()
    }

    fn show_cursor(&mut self) -> io::Result<()> {
        self.crossterm_backend.show_cursor()
    }

    fn get_cursor_position(&mut self) -> io::Result<Position> {
        panic!("painting must not ask the terminal for its cursor position");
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
        Ok(self.terminal_size)
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        panic!("painting must not ask the terminal for its window size");
    }

    fn flush(&mut self) -> io::Result<()> {
        Backend::flush(&mut self.crossterm_backend)
    }
}

/// The symbols a seeded frame draws: ASCII, a blank, `漢`, `é` written both
/// ways, `─`, `😀`, `❤️` (`U+2764` `U+FE0F`), `ก` with `U+0E34`, and
/// `U+17D8`.
const SEEDED_FRAME_SYMBOLS: &[&str] = &[
    "a",
    "Z",
    " ",
    "漢",
    "é",
    "─",
    "😀",
    "\u{2764}\u{FE0F}",
    "e\u{0301}",
    "\u{0E01}\u{0E34}",
    "\u{17D8}",
];

/// [`SEEDED_FRAME_SYMBOLS`] without `❤️`: no symbol has an uncertain drawn
/// width ([`find_uncertain_drawn_width`]).
const CERTAIN_WIDTH_SEEDED_FRAME_SYMBOLS: &[&str] = &[
    "a",
    "Z",
    " ",
    "漢",
    "é",
    "─",
    "😀",
    "e\u{0301}",
    "\u{0E01}\u{0E34}",
    "\u{17D8}",
];

/// A source of frames that differ from each other in a few cells, from one
/// seed: the same seed gives the same frames.
struct SeededFrameSource {
    seeded_sequence: SeededSequence,
    frame_cells: Buffer,
    symbols: &'static [&'static str],
}

impl SeededFrameSource {
    fn from_seed(seed: u64, terminal_size: Size, symbols: &'static [&'static str]) -> Self {
        Self {
            seeded_sequence: SeededSequence::from_seed(seed),
            frame_cells: Buffer::empty(Rect::new(
                0,
                0,
                terminal_size.column_count,
                terminal_size.row_count,
            )),
            symbols,
        }
    }

    /// The next frame's size: every 25th frame takes one of four sizes, the
    /// narrower and the wider ones included.
    fn pick_terminal_size(&mut self, frame_index: usize) -> Size {
        let current_area = self.frame_cells.area;
        if frame_index % 25 != 24 {
            return Size {
                column_count: current_area.width,
                row_count: current_area.height,
            };
        }
        [
            Size {
                column_count: 80,
                row_count: 24,
            },
            Size {
                column_count: 60,
                row_count: 20,
            },
            Size {
                column_count: 100,
                row_count: 30,
            },
            Size {
                column_count: 79,
                row_count: 31,
            },
        ][self.seeded_sequence.compute_next_index(4)]
    }

    /// Change up to 120 cells of the frame at `terminal_size` and return the
    /// cells and the cursor of the new frame. A 2-column symbol never starts
    /// in a row's last column. `U+17D8` takes a forced width of 1 column.
    fn build_next_frame(&mut self, terminal_size: Size) -> (Buffer, Option<Position>) {
        let frame_area = Rect::new(0, 0, terminal_size.column_count, terminal_size.row_count);
        if frame_area != self.frame_cells.area {
            let mut resized_frame_cells = Buffer::empty(frame_area);
            let kept_area = frame_area.intersection(self.frame_cells.area);
            for row_index in kept_area.top()..kept_area.bottom() {
                for column_index in kept_area.left()..kept_area.right() {
                    resized_frame_cells[(column_index, row_index)] =
                        self.frame_cells[(column_index, row_index)].clone();
                }
                let last_cell = &mut resized_frame_cells[(frame_area.width - 1, row_index)];
                if last_cell.cell_width() > 1 {
                    last_cell.set_symbol("a");
                }
            }
            self.frame_cells = resized_frame_cells;
        }
        let colors = [
            Color::Reset,
            Color::Red,
            Color::Indexed(42),
            Color::Rgb(1, 2, 3),
        ];
        let modifiers = [
            Modifier::empty(),
            Modifier::BOLD,
            Modifier::ITALIC | Modifier::UNDERLINED,
            Modifier::REVERSED,
        ];
        let changed_cell_count = self.seeded_sequence.compute_next_index(121);
        for _ in 0..changed_cell_count {
            let column_index = u16::try_from(
                self.seeded_sequence
                    .compute_next_index(usize::from(frame_area.width)),
            )
            .expect("a column");
            let row_index = u16::try_from(
                self.seeded_sequence
                    .compute_next_index(usize::from(frame_area.height)),
            )
            .expect("a row");
            let picked_symbol =
                self.symbols[self.seeded_sequence.compute_next_index(self.symbols.len())];
            let is_wide_symbol = matches!(picked_symbol, "漢" | "😀" | "\u{2764}\u{FE0F}");
            let symbol = if is_wide_symbol && column_index + 1 == frame_area.width {
                "a"
            } else {
                picked_symbol
            };
            let cell_style = Style::default()
                .fg(colors[self.seeded_sequence.compute_next_index(colors.len())])
                .bg(colors[self.seeded_sequence.compute_next_index(colors.len())])
                .add_modifier(modifiers[self.seeded_sequence.compute_next_index(modifiers.len())]);
            let diff_option = if symbol == "\u{17D8}" {
                CellDiffOption::ForcedWidth(NonZeroU16::MIN)
            } else {
                CellDiffOption::None
            };
            self.frame_cells[(column_index, row_index)]
                .set_symbol(symbol)
                .set_style(cell_style)
                .set_diff_option(diff_option);
        }
        let cursor_position = (self.seeded_sequence.compute_next_index(3) != 0).then(|| Position {
            x: u16::try_from(
                self.seeded_sequence
                    .compute_next_index(usize::from(frame_area.width)),
            )
            .expect("a column"),
            y: u16::try_from(
                self.seeded_sequence
                    .compute_next_index(usize::from(frame_area.height)),
            )
            .expect("a row"),
        });
        (self.frame_cells.clone(), cursor_position)
    }
}

/// Copy `frame_cells` into `frame_buffer`, which has the same area.
fn copy_frame_cells(frame_cells: &Buffer, frame_buffer: &mut Buffer) {
    frame_buffer.content.clone_from(&frame_cells.content);
}

fn build_terminal_size(column_count: u16, row_count: u16) -> Size {
    Size {
        column_count,
        row_count,
    }
}

/// A paint driver over a `CrosstermBackend` that writes into one terminal
/// output in front of `recording_sink`, and that output's own handle.
fn build_buffered_paint_driver(
    recording_sink: &RecordingSink,
    terminal_size: Size,
) -> (
    PaintDriver<CrosstermBackend<TerminalOutput>>,
    TerminalOutput,
) {
    let frame_output = TerminalOutput::from_terminal_sink(Box::new(recording_sink.clone()));
    let paint_driver = PaintDriver::from_backend(
        CrosstermBackend::new(frame_output.build_held_flush_output()),
        terminal_size,
    );
    (paint_driver, frame_output)
}

/// Frames of symbols with no uncertain drawn width
/// ([`CERTAIN_WIDTH_SEEDED_FRAME_SYMBOLS`]).
#[test]
fn a_thousand_seeded_frames_write_the_same_bytes_as_a_ratatui_terminal() {
    let first_terminal_size = build_terminal_size(80, 24);
    let reference_sink = RecordingSink::default();
    let mut reference_terminal = Terminal::new(SizedCrosstermBackend::from_sink(
        reference_sink.clone(),
        first_terminal_size,
    ))
    .expect("a sized backend gives the terminal its size");
    let driver_sink = RecordingSink::default();
    let mut paint_driver = PaintDriver::from_backend(
        CrosstermBackend::new(driver_sink.clone()),
        first_terminal_size,
    );
    let mut frame_source = SeededFrameSource::from_seed(
        0x5eed_f00d_cafe_d00d,
        first_terminal_size,
        CERTAIN_WIDTH_SEEDED_FRAME_SYMBOLS,
    );

    for frame_index in 0..1_000 {
        let terminal_size = frame_source.pick_terminal_size(frame_index);
        let (frame_cells, cursor_position) = frame_source.build_next_frame(terminal_size);
        reference_terminal.backend_mut().terminal_size = RatatuiSize {
            width: terminal_size.column_count,
            height: terminal_size.row_count,
        };
        reference_terminal
            .draw(|render_frame| {
                copy_frame_cells(&frame_cells, render_frame.buffer_mut());
                if let Some(cursor_position) = cursor_position {
                    render_frame.set_cursor_position(cursor_position);
                }
            })
            .expect("the reference frame draws");
        paint_driver
            .draw_frame(terminal_size, None, |frame_buffer, _drawn_rows| {
                copy_frame_cells(&frame_cells, frame_buffer);
                cursor_position
            })
            .expect("the driver frame draws");

        let reference_frame_bytes = reference_sink.take_recorded_bytes();
        let driver_frame_bytes = driver_sink.take_recorded_bytes();
        assert!(
            !driver_frame_bytes.is_empty(),
            "frame {frame_index} wrote no byte"
        );
        assert_eq!(
            String::from_utf8_lossy(&driver_frame_bytes),
            String::from_utf8_lossy(&reference_frame_bytes),
            "frame {frame_index}"
        );
    }
}

#[test]
fn a_resize_clears_the_screen_once_wider_and_twice_narrower_like_a_ratatui_terminal() {
    let reference_sink = RecordingSink::default();
    let mut reference_terminal = Terminal::new(SizedCrosstermBackend::from_sink(
        reference_sink.clone(),
        build_terminal_size(80, 24),
    ))
    .expect("a sized backend gives the terminal its size");
    let driver_sink = RecordingSink::default();
    let mut paint_driver = PaintDriver::from_backend(
        CrosstermBackend::new(driver_sink.clone()),
        build_terminal_size(80, 24),
    );

    for (terminal_size, expected_clear_bytes) in [
        (build_terminal_size(80, 24), &b""[..]),
        (build_terminal_size(60, 20), &b"\x1b[2J\x1b[2J"[..]),
        (build_terminal_size(100, 30), &b"\x1b[2J"[..]),
        (build_terminal_size(100, 12), &b"\x1b[2J"[..]),
    ] {
        reference_terminal.backend_mut().terminal_size = RatatuiSize {
            width: terminal_size.column_count,
            height: terminal_size.row_count,
        };
        reference_terminal
            .draw(|render_frame| {
                render_frame.buffer_mut()[(1, 1)].set_symbol("k");
            })
            .expect("the reference frame draws");
        paint_driver
            .draw_frame(terminal_size, None, |frame_buffer, _drawn_rows| {
                frame_buffer[(1, 1)].set_symbol("k");
                None
            })
            .expect("the driver frame draws");

        let driver_frame_bytes = driver_sink.take_recorded_bytes();
        assert_eq!(
            driver_frame_bytes,
            reference_sink.take_recorded_bytes(),
            "{terminal_size:?}"
        );
        assert!(
            driver_frame_bytes.starts_with(expected_clear_bytes)
                && !driver_frame_bytes[expected_clear_bytes.len()..].starts_with(b"\x1b[2J"),
            "{terminal_size:?}: {}",
            String::from_utf8_lossy(&driver_frame_bytes)
        );
    }
}

#[test]
fn a_frame_of_about_7_600_bytes_leaves_in_one_write() {
    let terminal_size = build_terminal_size(150, 48);
    let recording_sink = RecordingSink::default();
    let (mut paint_driver, mut frame_output) =
        build_buffered_paint_driver(&recording_sink, terminal_size);
    let reference_sink = RecordingSink::default();
    let mut reference_paint_driver =
        PaintDriver::from_backend(CrosstermBackend::new(reference_sink.clone()), terminal_size);
    let render_text_frame = |frame_buffer: &mut Buffer, _drawn_rows: DrawnRows<'_>| {
        for frame_cell in &mut frame_buffer.content {
            frame_cell.set_symbol("x");
        }
        Some(Position { x: 4, y: 2 })
    };

    paint_driver
        .draw_frame(terminal_size, None, render_text_frame)
        .expect("the frame draws");
    frame_output
        .write_all(b"\x1b]0;koshi\x07")
        .expect("the title holds");
    assert_eq!(recording_sink.take_write_byte_counts(), Vec::<usize>::new());
    frame_output.flush().expect("the frame writes out");
    reference_paint_driver
        .draw_frame(terminal_size, None, render_text_frame)
        .expect("the reference frame draws");

    let mut expected_frame_bytes = reference_sink.take_recorded_bytes();
    expected_frame_bytes.extend_from_slice(b"\x1b]0;koshi\x07");
    assert!(
        (7_500..7_700).contains(&expected_frame_bytes.len()),
        "{}",
        expected_frame_bytes.len()
    );
    assert_eq!(
        recording_sink.take_write_byte_counts(),
        vec![expected_frame_bytes.len()]
    );
    assert_eq!(recording_sink.take_recorded_bytes(), expected_frame_bytes);
}

#[test]
fn held_bytes_leave_in_writes_of_64_kib_and_the_rest_at_the_flush() {
    for (output_byte_count, expected_write_byte_counts) in [
        (65_535, vec![65_535]),
        (65_536, vec![65_536]),
        (65_537, vec![65_536, 1]),
        (204_800, vec![65_536, 65_536, 65_536, 8_192]),
    ] {
        let recording_sink = RecordingSink::default();
        let mut frame_output = TerminalOutput::from_terminal_sink(Box::new(recording_sink.clone()));
        let mut held_flush_output = frame_output.build_held_flush_output();
        let output_bytes = (0..output_byte_count)
            .map(|byte_index| u8::try_from(byte_index % 251).expect("a byte"))
            .collect::<Vec<u8>>();

        for (piece_index, output_piece) in output_bytes.chunks(3_000).enumerate() {
            if piece_index % 2 == 0 {
                frame_output
                    .write_all(output_piece)
                    .expect("the bytes hold");
            } else {
                held_flush_output
                    .write_all(output_piece)
                    .expect("the bytes hold");
                held_flush_output
                    .flush()
                    .expect("a held flush writes nothing");
            }
        }
        frame_output.flush().expect("the bytes write out");

        assert_eq!(
            recording_sink.take_write_byte_counts(),
            expected_write_byte_counts,
            "{output_byte_count} bytes"
        );
        assert_eq!(
            recording_sink.take_recorded_bytes(),
            output_bytes,
            "{output_byte_count} bytes"
        );
    }
}

#[test]
fn exactly_64_kib_of_held_bytes_leave_before_any_flush() {
    let recording_sink = RecordingSink::default();
    let mut frame_output = TerminalOutput::from_terminal_sink(Box::new(recording_sink.clone()));

    frame_output
        .write_all(&[b'a'; 65_535])
        .expect("the bytes hold");
    let write_byte_counts_below_the_slice = recording_sink.take_write_byte_counts();
    frame_output.write_all(b"b").expect("the bytes hold");

    assert_eq!(write_byte_counts_below_the_slice, Vec::<usize>::new());
    assert_eq!(recording_sink.take_write_byte_counts(), vec![65_536]);
    assert_eq!(recording_sink.flush_count.get(), 0);
}

#[test]
fn a_flush_writes_the_held_bytes_and_flushes_the_terminal_and_a_held_flush_does_neither() {
    let recording_sink = RecordingSink::default();
    let mut frame_output = TerminalOutput::from_terminal_sink(Box::new(recording_sink.clone()));
    let mut held_flush_output = frame_output.build_held_flush_output();

    held_flush_output
        .write_all(b"cell")
        .expect("the bytes hold");
    held_flush_output
        .flush()
        .expect("a held flush writes nothing");
    let flush_count_after_the_held_flush = recording_sink.flush_count.get();
    let write_byte_counts_after_the_held_flush = recording_sink.take_write_byte_counts();
    frame_output.flush().expect("the bytes write out");

    assert_eq!(flush_count_after_the_held_flush, 0);
    assert_eq!(write_byte_counts_after_the_held_flush, Vec::<usize>::new());
    assert_eq!(recording_sink.take_write_byte_counts(), vec![4]);
    assert_eq!(recording_sink.take_recorded_bytes(), b"cell");
    assert_eq!(recording_sink.flush_count.get(), 1);
}

#[test]
fn a_failed_write_drops_the_held_bytes_and_the_next_flush_writes_only_new_bytes() {
    let recording_sink = RecordingSink::default();
    let mut frame_output = TerminalOutput::from_terminal_sink(Box::new(recording_sink.clone()));
    frame_output
        .write_all(b"lost frame")
        .expect("the bytes hold");
    recording_sink.is_next_write_failing.set(true);

    let flush_error = frame_output
        .flush()
        .expect_err("the failed write is returned");
    frame_output.write_all(b"next").expect("the bytes hold");
    frame_output.flush().expect("the bytes write out");

    assert_eq!(flush_error.kind(), io::ErrorKind::BrokenPipe);
    assert_eq!(recording_sink.take_recorded_bytes(), b"next");
    assert_eq!(recording_sink.take_write_byte_counts(), vec![4]);
}

#[test]
fn a_failed_slice_write_drops_the_held_bytes_and_the_rest_of_the_write() {
    let recording_sink = RecordingSink::default();
    let mut frame_output = TerminalOutput::from_terminal_sink(Box::new(recording_sink.clone()));
    frame_output
        .write_all(&[b'a'; 60_000])
        .expect("the bytes hold");
    recording_sink.is_next_write_failing.set(true);

    let write_error = frame_output
        .write_all(&[b'b'; 80_000])
        .expect_err("the failed slice write is returned");
    frame_output.flush().expect("nothing is left to write");

    assert_eq!(write_error.kind(), io::ErrorKind::BrokenPipe);
    assert_eq!(recording_sink.take_recorded_bytes(), b"");
    assert_eq!(recording_sink.take_write_byte_counts(), Vec::<usize>::new());
}

#[test]
fn after_a_failed_frame_the_next_frame_clears_the_screen_and_draws_every_cell() {
    let terminal_size = build_terminal_size(20, 4);
    let render_first_frame = |frame_buffer: &mut Buffer, _drawn_rows: DrawnRows<'_>| {
        frame_buffer[(0, 0)].set_symbol("o");
        frame_buffer[(5, 1)].set_symbol("l");
        None
    };
    let render_second_frame = |frame_buffer: &mut Buffer, _drawn_rows: DrawnRows<'_>| {
        frame_buffer[(0, 0)].set_symbol("o");
        frame_buffer[(7, 2)].set_symbol("n");
        Some(Position { x: 3, y: 3 })
    };
    let driver_sink = RecordingSink::default();
    let mut paint_driver = PaintDriver::from_backend(
        SizedCrosstermBackend::from_sink(driver_sink.clone(), terminal_size),
        terminal_size,
    );
    paint_driver
        .draw_frame(terminal_size, None, render_first_frame)
        .expect("the first frame draws");
    driver_sink.take_recorded_bytes();
    paint_driver.backend.is_draw_failing = true;
    paint_driver
        .draw_frame(terminal_size, None, render_second_frame)
        .expect_err("the failed draw is returned");
    let failed_frame_bytes = driver_sink.take_recorded_bytes();

    paint_driver
        .draw_frame(terminal_size, None, render_second_frame)
        .expect("the retried frame draws");

    let fresh_sink = RecordingSink::default();
    let mut fresh_paint_driver =
        PaintDriver::from_backend(CrosstermBackend::new(fresh_sink.clone()), terminal_size);
    fresh_paint_driver
        .draw_frame(terminal_size, None, render_second_frame)
        .expect("the fresh frame draws");
    let mut expected_frame_bytes = b"\x1b[2J".to_vec();
    expected_frame_bytes.extend_from_slice(&fresh_sink.take_recorded_bytes());
    assert_eq!(failed_frame_bytes, b"");
    assert_eq!(
        String::from_utf8_lossy(&driver_sink.take_recorded_bytes()),
        String::from_utf8_lossy(&expected_frame_bytes)
    );

    paint_driver
        .draw_frame(terminal_size, None, render_second_frame)
        .expect("the unchanged frame draws");
    assert_eq!(driver_sink.take_recorded_bytes(), b"");
}

#[test]
fn a_frame_with_the_shown_cells_and_cursor_writes_no_byte() {
    let terminal_size = build_terminal_size(20, 4);
    let driver_sink = RecordingSink::default();
    let mut paint_driver = PaintDriver::from_backend(
        SizedCrosstermBackend::from_sink(driver_sink.clone(), terminal_size),
        terminal_size,
    );
    let mut draw_frame = |changed_rows: Option<&[u16]>, cursor_position: Option<Position>| {
        paint_driver
            .draw_frame(terminal_size, changed_rows, |frame_buffer, _drawn_rows| {
                frame_buffer[(0, 0)].set_symbol("o");
                cursor_position
            })
            .expect("the frame draws");
        driver_sink.take_recorded_bytes()
    };
    let cursor_at = |column| Some(Position { x: column, y: 0 });

    assert_ne!(draw_frame(None, cursor_at(1)), b"", "the first frame");
    assert_eq!(draw_frame(None, cursor_at(1)), b"", "the same whole frame");
    assert_eq!(draw_frame(Some(&[0]), cursor_at(1)), b"", "the same row");
    assert_ne!(draw_frame(None, cursor_at(2)), b"", "a moved cursor");
    assert_ne!(draw_frame(Some(&[0]), None), b"", "a hidden cursor");
    assert_eq!(draw_frame(Some(&[]), None), b"", "no changed row");
}

#[test]
fn a_frame_erases_the_screen_exactly_when_the_driver_says_it_needs_an_erase() {
    let driver_sink = RecordingSink::default();
    let mut paint_driver = PaintDriver::from_backend(
        CrosstermBackend::new(driver_sink.clone()),
        build_terminal_size(80, 24),
    );
    let render_frame = |frame_buffer: &mut Buffer, _drawn_rows: DrawnRows<'_>| {
        frame_buffer[(1, 1)].set_symbol("k");
        None
    };

    for (step_name, terminal_size, expected_erase_bytes) in [
        ("the built size", build_terminal_size(80, 24), &b""[..]),
        ("the same size again", build_terminal_size(80, 24), &b""[..]),
        (
            "a wider size",
            build_terminal_size(100, 30),
            &b"\x1b[2J"[..],
        ),
        (
            "a narrower size",
            build_terminal_size(60, 20),
            &b"\x1b[2J\x1b[2J"[..],
        ),
        (
            "an unknown screen",
            build_terminal_size(60, 20),
            &b"\x1b[2J"[..],
        ),
        ("cleared cells", build_terminal_size(60, 20), &b""[..]),
    ] {
        match step_name {
            "an unknown screen" => paint_driver.mark_shown_screen_unknown(),
            "cleared cells" => paint_driver.clear_shown_cells(),
            _ => {}
        }
        let needs_screen_erase = paint_driver.needs_screen_erase(terminal_size);

        paint_driver
            .draw_frame(terminal_size, None, render_frame)
            .expect("the frame draws");

        let frame_bytes = driver_sink.take_recorded_bytes();
        assert_eq!(
            needs_screen_erase,
            !expected_erase_bytes.is_empty(),
            "{step_name}"
        );
        assert!(
            frame_bytes.starts_with(expected_erase_bytes)
                && !frame_bytes[expected_erase_bytes.len()..].starts_with(b"\x1b[2J"),
            "{step_name}: {}",
            String::from_utf8_lossy(&frame_bytes)
        );
        assert!(
            !paint_driver.needs_screen_erase(terminal_size),
            "{step_name}: the drawn frame still needs an erase"
        );
    }
}

#[test]
fn a_frame_after_a_marked_unknown_screen_clears_it_and_after_cleared_cells_does_not() {
    let terminal_size = build_terminal_size(10, 2);
    let mut paint_driver = PaintDriver::from_backend(TestBackend::new(10, 2), terminal_size);
    let mut stray_cell = Cell::default();
    stray_cell.set_symbol("?");
    let render_frame = |frame_buffer: &mut Buffer, _drawn_rows: DrawnRows<'_>| {
        frame_buffer[(2, 1)].set_symbol("q");
        None
    };
    paint_driver
        .draw_frame(terminal_size, None, render_frame)
        .expect("the first frame draws");
    Backend::draw(
        &mut paint_driver.backend,
        std::iter::once((4, 0, &stray_cell)),
    )
    .expect("the stray cell draws");

    paint_driver.mark_shown_screen_unknown();
    paint_driver
        .draw_frame(terminal_size, None, render_frame)
        .expect("the frame after the unknown screen draws");
    let mut expected_buffer = Buffer::empty(Rect::new(0, 0, 10, 2));
    expected_buffer[(2, 1)].set_symbol("q");
    assert_eq!(paint_driver.backend.buffer(), &expected_buffer);

    Backend::clear(&mut paint_driver.backend).expect("the screen erases");
    Backend::draw(
        &mut paint_driver.backend,
        std::iter::once((4, 0, &stray_cell)),
    )
    .expect("the stray cell draws");
    paint_driver.clear_shown_cells();
    paint_driver
        .draw_frame(terminal_size, None, render_frame)
        .expect("the frame after the cleared cells draws");
    expected_buffer[(4, 0)].set_symbol("?");
    assert_eq!(paint_driver.backend.buffer(), &expected_buffer);
}

/// Whether row `row_index` of `previous_frame_cells` and `next_frame_cells`,
/// two buffers of one area, holds different cells.
fn is_frame_row_changed(
    previous_frame_cells: &Buffer,
    next_frame_cells: &Buffer,
    row_index: u16,
) -> bool {
    let row_cells = compute_row_cell_range(
        usize::from(row_index),
        usize::from(next_frame_cells.area.width),
    );
    previous_frame_cells.content[row_cells.clone()] != next_frame_cells.content[row_cells]
}

#[test]
fn seeded_frames_that_list_their_changed_rows_write_the_same_bytes_as_frames_that_draw_every_row() {
    let first_terminal_size = build_terminal_size(80, 24);
    let every_row_sink = RecordingSink::default();
    let mut every_row_paint_driver = PaintDriver::from_backend(
        CrosstermBackend::new(every_row_sink.clone()),
        first_terminal_size,
    );
    let listed_row_sink = RecordingSink::default();
    let mut listed_row_paint_driver = PaintDriver::from_backend(
        CrosstermBackend::new(listed_row_sink.clone()),
        first_terminal_size,
    );
    let mut frame_source = SeededFrameSource::from_seed(
        0x5eed_0012_cafe_d00d,
        first_terminal_size,
        SEEDED_FRAME_SYMBOLS,
    );
    let mut previous_frame_cells = Buffer::empty(Rect::ZERO);
    let mut listed_frame_count = 0;
    let mut expected_listed_frame_count = 0;

    for frame_index in 0..1_000 {
        let terminal_size = frame_source.pick_terminal_size(frame_index);
        let (frame_cells, cursor_position) = frame_source.build_next_frame(terminal_size);
        let changed_rows: Vec<u16> = if frame_cells.area == previous_frame_cells.area {
            expected_listed_frame_count += 1;
            (0..frame_cells.area.height)
                .filter(|row_index| {
                    is_frame_row_changed(&previous_frame_cells, &frame_cells, *row_index)
                        || frame_source.seeded_sequence.compute_next_index(8) == 0
                })
                .collect()
        } else {
            vec![0]
        };
        every_row_paint_driver
            .draw_frame(terminal_size, None, |frame_buffer, _drawn_rows| {
                copy_frame_cells(&frame_cells, frame_buffer);
                cursor_position
            })
            .expect("the frame that draws every row draws");
        listed_row_paint_driver
            .draw_frame(
                terminal_size,
                Some(&changed_rows),
                |frame_buffer, drawn_rows| {
                    match drawn_rows {
                        DrawnRows::Every => copy_frame_cells(&frame_cells, frame_buffer),
                        DrawnRows::Listed(listed_rows) => {
                            listed_frame_count += 1;
                            let row_width = usize::from(frame_cells.area.width);
                            for listed_row in listed_rows {
                                let row_cells =
                                    compute_row_cell_range(usize::from(*listed_row), row_width);
                                frame_buffer.content[row_cells.clone()]
                                    .clone_from_slice(&frame_cells.content[row_cells]);
                            }
                        }
                    }
                    cursor_position
                },
            )
            .expect("the frame that lists its rows draws");

        assert_eq!(
            String::from_utf8_lossy(&listed_row_sink.take_recorded_bytes()),
            String::from_utf8_lossy(&every_row_sink.take_recorded_bytes()),
            "frame {frame_index}, listed rows {changed_rows:?}"
        );
        previous_frame_cells = frame_cells;
    }
    assert_eq!(listed_frame_count, expected_listed_frame_count);
}

#[test]
fn a_frame_draws_every_row_unless_the_shown_frame_and_a_sorted_row_list_inside_it_allow_listed_rows(
) {
    let terminal_size = build_terminal_size(10, 3);
    let driver_sink = RecordingSink::default();
    let mut paint_driver = PaintDriver::from_backend(
        SizedCrosstermBackend::from_sink(driver_sink.clone(), terminal_size),
        terminal_size,
    );
    let draw_listed_frame = |paint_driver: &mut PaintDriver<SizedCrosstermBackend>,
                             terminal_size: Size,
                             changed_rows: &[u16]| {
        let mut drawn_listed_rows = None;
        let draw_result = paint_driver.draw_frame(
            terminal_size,
            Some(changed_rows),
            |frame_buffer, drawn_rows| {
                frame_buffer[(1, 1)].set_symbol("k");
                if let DrawnRows::Listed(listed_rows) = drawn_rows {
                    drawn_listed_rows = Some(listed_rows.to_vec());
                }
                None
            },
        );
        (draw_result.is_ok(), drawn_listed_rows)
    };

    assert_eq!(
        draw_listed_frame(&mut paint_driver, terminal_size, &[1]),
        (true, None),
        "the first frame, over cleared cells"
    );
    assert_eq!(
        draw_listed_frame(&mut paint_driver, terminal_size, &[1]),
        (true, Some(vec![1])),
        "a frame after a drawn frame"
    );
    assert_eq!(
        draw_listed_frame(&mut paint_driver, terminal_size, &[]),
        (true, Some(Vec::new())),
        "an empty row list"
    );
    assert_eq!(
        draw_listed_frame(&mut paint_driver, terminal_size, &[0, 2]),
        (true, Some(vec![0, 2])),
        "rows up to the last row"
    );
    assert_eq!(
        draw_listed_frame(&mut paint_driver, terminal_size, &[2, 1]),
        (true, None),
        "rows out of order"
    );
    assert_eq!(
        draw_listed_frame(&mut paint_driver, terminal_size, &[1, 1]),
        (true, None),
        "a repeated row"
    );
    assert_eq!(
        draw_listed_frame(&mut paint_driver, terminal_size, &[3]),
        (true, None),
        "a row past the screen"
    );
    paint_driver.clear_shown_cells();
    assert_eq!(
        draw_listed_frame(&mut paint_driver, terminal_size, &[1]),
        (true, None),
        "a frame after cleared cells"
    );
    paint_driver.mark_shown_screen_unknown();
    assert_eq!(
        draw_listed_frame(&mut paint_driver, terminal_size, &[1]),
        (true, None),
        "a frame after an unknown screen"
    );
    let resized_terminal_size = build_terminal_size(10, 4);
    assert_eq!(
        draw_listed_frame(&mut paint_driver, resized_terminal_size, &[1]),
        (true, None),
        "a resized frame"
    );
    paint_driver.backend.is_draw_failing = true;
    // A frame with a cell that differs from the shown one reaches the backend.
    paint_driver.shown_buffer[(1, 1)].set_symbol("j");
    assert_eq!(
        draw_listed_frame(&mut paint_driver, resized_terminal_size, &[1]),
        (false, Some(vec![1])),
        "a failed listed frame"
    );
    driver_sink.take_recorded_bytes();
    assert_eq!(
        draw_listed_frame(&mut paint_driver, resized_terminal_size, &[1]),
        (true, None),
        "a frame after a failed listed frame"
    );
    let fresh_sink = RecordingSink::default();
    let mut fresh_paint_driver = PaintDriver::from_backend(
        SizedCrosstermBackend::from_sink(fresh_sink.clone(), resized_terminal_size),
        resized_terminal_size,
    );
    draw_listed_frame(&mut fresh_paint_driver, resized_terminal_size, &[1]);
    let mut expected_frame_bytes = b"\x1b[2J".to_vec();
    expected_frame_bytes.extend_from_slice(&fresh_sink.take_recorded_bytes());
    assert_eq!(
        String::from_utf8_lossy(&driver_sink.take_recorded_bytes()),
        String::from_utf8_lossy(&expected_frame_bytes)
    );
}

/// Seeded cell updates over an `80x24` screen: runs of cells in which each
/// cell starts at the column after the end of the cell before it, jumps after
/// a 1-column cell, every modifier set from 12 bits, the reset, named, indexed
/// and truecolor foregrounds, backgrounds and underline colors, and symbols
/// from ASCII to `中`, `U+2764` with VS16 and `e` with `U+0301`. No cell lies
/// under the glyph of the cell before it.
fn build_seeded_cell_updates(frame_source: &mut SeededFrameSource) -> Vec<(u16, u16, Cell)> {
    let symbols = ["a", " ", "中", "\u{2764}\u{FE0F}", "e\u{0301}", "─"];
    let colors = [
        Color::Reset,
        Color::Red,
        Color::LightCyan,
        Color::Indexed(42),
        Color::Rgb(1, 2, 3),
    ];
    let mut cell_updates = Vec::new();
    let mut column_index = 0;
    let mut row_index = 0;
    let mut last_cell_width = 1;
    for _ in 0..frame_source.seeded_sequence.compute_next_index(200) {
        let is_jump = frame_source.seeded_sequence.compute_next_index(4) == 0;
        if is_jump && last_cell_width == 1 {
            column_index = u16::try_from(frame_source.seeded_sequence.compute_next_index(80))
                .expect("a column");
            row_index =
                u16::try_from(frame_source.seeded_sequence.compute_next_index(24)).expect("a row");
        } else {
            column_index = (column_index + last_cell_width) % 80;
        }
        let mut cell_update = Cell::default();
        cell_update.set_symbol(
            symbols[frame_source
                .seeded_sequence
                .compute_next_index(symbols.len())],
        );
        cell_update.fg = colors[frame_source
            .seeded_sequence
            .compute_next_index(colors.len())];
        cell_update.bg = colors[frame_source
            .seeded_sequence
            .compute_next_index(colors.len())];
        cell_update.underline_color = colors[frame_source
            .seeded_sequence
            .compute_next_index(colors.len())];
        cell_update.modifier = Modifier::from_bits_truncate(
            u16::try_from(frame_source.seeded_sequence.compute_next_index(1 << 12))
                .expect("12 bits"),
        );
        last_cell_width = cell_update.cell_width();
        cell_updates.push((column_index, row_index, cell_update));
    }
    cell_updates
}

#[test]
fn the_terminal_output_backend_writes_the_bytes_of_a_crossterm_backend() {
    let mut frame_source = SeededFrameSource::from_seed(
        0x5eed_0015_cafe_d00d,
        build_terminal_size(80, 24),
        SEEDED_FRAME_SYMBOLS,
    );
    let recording_sink = RecordingSink::default();
    let mut frame_output = TerminalOutput::from_terminal_sink(Box::new(recording_sink.clone()));
    let mut terminal_output_backend = TerminalOutputBackend::from_terminal_output(&frame_output);
    let reference_sink = RecordingSink::default();
    let mut crossterm_backend = CrosstermBackend::new(reference_sink.clone());

    for draw_index in 0..500 {
        let cell_updates = build_seeded_cell_updates(&mut frame_source);
        let draw_cell_updates = || {
            cell_updates
                .iter()
                .map(|(column_index, row_index, cell_update)| {
                    (*column_index, *row_index, cell_update)
                })
        };
        Backend::draw(&mut terminal_output_backend, draw_cell_updates()).expect("the cells draw");
        terminal_output_backend
            .hide_cursor()
            .expect("the cursor hides");
        terminal_output_backend
            .set_cursor_position(Position { x: 2, y: 1 })
            .expect("the cursor moves");
        Backend::flush(&mut terminal_output_backend).expect("the backend flushes");
        frame_output.flush().expect("the frame writes out");
        Backend::draw(&mut crossterm_backend, draw_cell_updates()).expect("the cells draw");
        crossterm_backend.hide_cursor().expect("the cursor hides");
        crossterm_backend
            .set_cursor_position(Position { x: 2, y: 1 })
            .expect("the cursor moves");
        Backend::flush(&mut crossterm_backend).expect("the backend flushes");

        assert_eq!(
            String::from_utf8_lossy(&recording_sink.take_recorded_bytes()),
            String::from_utf8_lossy(&reference_sink.take_recorded_bytes()),
            "draw {draw_index}"
        );
    }
}

#[test]
fn a_bold_cell_writes_its_move_attribute_symbol_and_the_resets() {
    let recording_sink = RecordingSink::default();
    let mut frame_output = TerminalOutput::from_terminal_sink(Box::new(recording_sink.clone()));
    let mut terminal_output_backend = TerminalOutputBackend::from_terminal_output(&frame_output);
    let mut bold_cell = Cell::default();
    bold_cell.set_symbol("x").modifier = Modifier::BOLD;

    Backend::draw(
        &mut terminal_output_backend,
        std::iter::once((3, 0, &bold_cell)),
    )
    .expect("the cell draws");
    frame_output.flush().expect("the frame writes out");

    assert_eq!(
        recording_sink.take_recorded_bytes(),
        b"\x1b[1;4H\x1b[1mx\x1b[39m\x1b[49m\x1b[59m\x1b[0m"
    );
}

#[test]
fn cells_under_a_glyph_are_written_before_the_glyph_and_the_next_cell_moves_to_its_column() {
    let recording_sink = RecordingSink::default();
    let mut frame_output = TerminalOutput::from_terminal_sink(Box::new(recording_sink.clone()));
    let mut terminal_output_backend = TerminalOutputBackend::from_terminal_output(&frame_output);
    let mut warning_emoji_cell = Cell::default();
    warning_emoji_cell.set_symbol("\u{26A0}\u{FE0F}");
    let mut blank_cell = Cell::default();
    blank_cell.set_symbol(" ");
    let mut three_column_cell = Cell::default();
    three_column_cell
        .set_symbol("\u{4E16}\u{FF9E}")
        .set_diff_option(CellDiffOption::ForcedWidth(
            NonZeroU16::new(3).expect("3 is not 0"),
        ));
    let mut letter_cell = Cell::default();
    letter_cell.set_symbol("a");
    let mut wide_cell = Cell::default();
    wide_cell.set_symbol("\u{6F22}");
    let mut next_row_letter_cell = Cell::default();
    next_row_letter_cell.set_symbol("b");
    let cell_updates = [
        (0, 0, &warning_emoji_cell),
        (1, 0, &blank_cell),
        (2, 0, &three_column_cell),
        (3, 0, &blank_cell),
        (4, 0, &blank_cell),
        (5, 0, &letter_cell),
        (8, 1, &wide_cell),
        (9, 2, &next_row_letter_cell),
    ];

    Backend::draw(&mut terminal_output_backend, cell_updates.into_iter()).expect("the cells draw");
    frame_output.flush().expect("the frame writes out");

    assert_eq!(
        String::from_utf8_lossy(&recording_sink.take_recorded_bytes()),
        "\x1b[1;2H \x1b[1;1H\u{26A0}\u{FE0F}\x1b[1;4H  \x1b[1;3H\u{4E16}\u{FF9E}\x1b[1;6Ha\
         \x1b[2;9H\u{6F22}\x1b[3;10Hb\x1b[39m\x1b[49m\x1b[59m\x1b[0m"
    );
}

/// Each cell of row `row_index` of the active screen of `terminal_engine` that
/// holds a glyph other than a blank, with its column: the text of its
/// character and its combining characters. The right half of a wide glyph is
/// left out.
fn list_row_glyphs(terminal_engine: &TerminalEngine, row_index: u16) -> Vec<(u16, String)> {
    let active_grid = terminal_engine.get_terminal_state().get_active_grid();
    let mut row_glyphs = Vec::new();
    let mut column_index = 0;
    while let Some(grid_cell) = active_grid.get_cell(row_index, column_index) {
        if grid_cell.get_display_width() != 0 && grid_cell.get_character() != ' ' {
            let mut glyph_text = String::from(grid_cell.get_character());
            glyph_text.extend(grid_cell.list_combining_characters());
            row_glyphs.push((column_index, glyph_text));
        }
        column_index += 1;
    }
    row_glyphs
}

#[test]
fn vs16_emojis_over_changed_cells_write_their_right_halves_first_and_every_cell_keeps_its_column() {
    let frame_area = Rect::new(0, 0, 8, 2);
    let mut first_frame_cells = Buffer::empty(frame_area);
    first_frame_cells.set_string(0, 0, "abcdefgh", Style::default());
    let mut second_frame_cells = Buffer::empty(frame_area);
    second_frame_cells[(0, 0)].set_symbol("\u{26A0}\u{FE0F}");
    second_frame_cells.set_string(2, 0, "XYZX", Style::default());
    second_frame_cells[(6, 0)].set_symbol("\u{2764}\u{FE0F}");
    let listed_rows: &[u16] = &[0];

    for changed_rows in [None, Some(listed_rows)] {
        let (second_frame_bytes, host_terminal) = paint_two_frames_into_host_terminal(
            &first_frame_cells,
            &second_frame_cells,
            changed_rows,
        );

        assert_eq!(
            second_frame_bytes,
            "\x1b[1;2H \x1b[1;1H\u{26A0}\u{FE0F}\x1b[1;3HXYZX\x1b[1;8H \x1b[1;7H\u{2764}\u{FE0F}\
             \x1b[39m\x1b[49m\x1b[59m\x1b[0m\x1b[?25l",
            "changed rows {changed_rows:?}"
        );
        assert_eq!(
            list_row_glyphs(&host_terminal, 0),
            [
                (0, "\u{26A0}\u{FE0F}"),
                (2, "X"),
                (3, "Y"),
                (4, "Z"),
                (5, "X"),
                (6, "\u{2764}\u{FE0F}"),
            ]
            .map(|(column_index, glyph_text)| (column_index, glyph_text.to_owned())),
            "changed rows {changed_rows:?}"
        );
        assert_eq!(
            list_row_glyphs(&host_terminal, 1),
            Vec::<(u16, String)>::new(),
            "changed rows {changed_rows:?}"
        );
    }
}

/// Paint `first_frame_cells`, then `second_frame_cells` with `changed_rows`,
/// through a [`PaintDriver`] over a [`TerminalOutputBackend`] into a koshi
/// terminal engine of the frames' size, and hand back the bytes of the second
/// frame and that terminal engine.
fn paint_two_frames_into_host_terminal(
    first_frame_cells: &Buffer,
    second_frame_cells: &Buffer,
    changed_rows: Option<&[u16]>,
) -> (String, TerminalEngine) {
    let frame_area = first_frame_cells.area;
    let terminal_size = build_terminal_size(frame_area.width, frame_area.height);
    let recording_sink = RecordingSink::default();
    let mut frame_output = TerminalOutput::from_terminal_sink(Box::new(recording_sink.clone()));
    let mut paint_driver = PaintDriver::from_backend(
        TerminalOutputBackend::from_terminal_output(&frame_output),
        terminal_size,
    );
    let mut host_terminal = TerminalEngine::from_pty_size(PtySize {
        column_count: frame_area.width,
        row_count: frame_area.height,
    });

    paint_driver
        .draw_frame(terminal_size, None, |frame_buffer, _| {
            copy_frame_cells(first_frame_cells, frame_buffer);
            None
        })
        .expect("the first frame draws");
    frame_output.flush().expect("the first frame writes out");
    let _ = host_terminal.process_pty_output(&recording_sink.take_recorded_bytes());
    paint_driver
        .draw_frame(terminal_size, changed_rows, |frame_buffer, _| {
            copy_frame_cells(second_frame_cells, frame_buffer);
            None
        })
        .expect("the second frame draws");
    frame_output.flush().expect("the second frame writes out");
    let second_frame_bytes = recording_sink.take_recorded_bytes();
    let _ = host_terminal.process_pty_output(&second_frame_bytes);
    (
        String::from_utf8_lossy(&second_frame_bytes).into_owned(),
        host_terminal,
    )
}

/// The glyphs `(column, text)` in the order given, as [`list_row_glyphs`]
/// lists them.
fn build_row_glyphs(row_glyphs: &[(u16, &str)]) -> Vec<(u16, String)> {
    row_glyphs
        .iter()
        .map(|(column_index, glyph_text)| (*column_index, (*glyph_text).to_owned()))
        .collect()
}

#[test]
fn a_symbol_has_an_uncertain_drawn_width_exactly_when_its_characters_take_another_width_than_its_cell(
) {
    let mut forced_three_column_cell = Cell::default();
    forced_three_column_cell
        .set_symbol("\u{4E16}\u{FF9E}")
        .set_diff_option(CellDiffOption::ForcedWidth(
            NonZeroU16::new(3).expect("3 is not 0"),
        ));
    let mut uncertain_drawn_widths: Vec<(String, Option<u16>)> = [
        "a",
        "漢",
        "e\u{301}",
        "\u{1F1EF}\u{1F1F5}",
        "\u{231A}\u{FE0E}",
        "\u{26A0}\u{FE0F}",
        "1\u{FE0F}\u{20E3}",
        "\u{1F44D}\u{1F3FD}",
        "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}",
    ]
    .into_iter()
    .map(|symbol| {
        let mut cell = Cell::default();
        cell.set_symbol(symbol);
        (symbol.to_owned(), find_uncertain_drawn_width(&cell))
    })
    .collect();
    uncertain_drawn_widths.push((
        forced_three_column_cell.symbol().to_owned(),
        find_uncertain_drawn_width(&forced_three_column_cell),
    ));

    assert_eq!(
        uncertain_drawn_widths,
        [
            ("a", None),
            ("漢", None),
            ("e\u{301}", None),
            ("\u{1F1EF}\u{1F1F5}", None),
            ("\u{231A}\u{FE0E}", Some(2)),
            ("\u{26A0}\u{FE0F}", Some(2)),
            ("1\u{FE0F}\u{20E3}", Some(2)),
            ("\u{1F44D}\u{1F3FD}", Some(4)),
            ("\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}", Some(6)),
            ("\u{4E16}\u{FF9E}", None),
        ]
        .map(|(symbol, uncertain_drawn_width)| (symbol.to_owned(), uncertain_drawn_width))
    );
}

/// `⌚︎` (`U+231A` `U+FE0E`) replaces `a` in `abcdefgh`: the frame writes
/// `⌚︎`, then `b` again with its own move. A terminal that draws `⌚︎` 1
/// column wide shows every glyph in its column.
#[test]
fn a_text_presentation_emoji_writes_the_cell_after_it_again_with_its_own_move() {
    let frame_area = Rect::new(0, 0, 8, 1);
    let mut first_frame_cells = Buffer::empty(frame_area);
    first_frame_cells.set_string(0, 0, "abcdefgh", Style::default());
    let mut second_frame_cells = first_frame_cells.clone();
    second_frame_cells[(0, 0)].set_symbol("\u{231A}\u{FE0E}");
    let listed_rows: &[u16] = &[0];

    for changed_rows in [None, Some(listed_rows)] {
        let (second_frame_bytes, host_terminal) = paint_two_frames_into_host_terminal(
            &first_frame_cells,
            &second_frame_cells,
            changed_rows,
        );

        assert_eq!(
            second_frame_bytes,
            "\x1b[1;1H\u{231A}\u{FE0E}\x1b[1;2Hb\x1b[39m\x1b[49m\x1b[59m\x1b[0m\x1b[?25l",
            "changed rows {changed_rows:?}"
        );
        assert_eq!(
            list_row_glyphs(&host_terminal, 0),
            build_row_glyphs(&[
                (0, "\u{231A}\u{FE0E}"),
                (1, "b"),
                (2, "c"),
                (3, "d"),
                (4, "e"),
                (5, "f"),
                (6, "g"),
                (7, "h"),
            ]),
            "changed rows {changed_rows:?}"
        );
    }
}

/// Over `abcdefghijklmnop`, a ZWJ family at column 0, a skin-toned thumb at
/// column 6, a flag at column 10 and a keycap at column 12 take their places,
/// each with a blank under its second column. The family writes `c` to `f`
/// again, the thumb writes `i` and `j` again, the flag writes nothing more,
/// and the keycap's blank goes out once. A terminal that draws each cluster
/// 2 columns wide shows every glyph in its column.
#[test]
fn emoji_clusters_write_again_the_cells_a_terminal_can_draw_them_over() {
    let frame_area = Rect::new(0, 0, 16, 1);
    let mut first_frame_cells = Buffer::empty(frame_area);
    first_frame_cells.set_string(0, 0, "abcdefghijklmnop", Style::default());
    let mut second_frame_cells = first_frame_cells.clone();
    for (column_index, symbol) in [
        (0, "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}"),
        (1, " "),
        (6, "\u{1F44D}\u{1F3FD}"),
        (7, " "),
        (10, "\u{1F1EF}\u{1F1F5}"),
        (11, " "),
        (12, "1\u{FE0F}\u{20E3}"),
        (13, " "),
    ] {
        second_frame_cells[(column_index, 0)].set_symbol(symbol);
    }
    let listed_rows: &[u16] = &[0];

    for changed_rows in [None, Some(listed_rows)] {
        let (second_frame_bytes, host_terminal) = paint_two_frames_into_host_terminal(
            &first_frame_cells,
            &second_frame_cells,
            changed_rows,
        );

        assert_eq!(
            second_frame_bytes,
            "\x1b[1;2H \x1b[1;1H\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\x1b[1;3Hcdef\x1b[1;8H \x1b[1;7H\u{1F44D}\u{1F3FD}\
             \x1b[1;9Hij\u{1F1EF}\u{1F1F5}\x1b[1;14H \x1b[1;13H1\u{FE0F}\u{20E3}\x1b[39m\x1b[49m\x1b[59m\x1b[0m\x1b[?25l",
            "changed rows {changed_rows:?}"
        );
        assert_eq!(
            list_row_glyphs(&host_terminal, 0),
            build_row_glyphs(&[
                (0, "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}"),
                (2, "c"),
                (3, "d"),
                (4, "e"),
                (5, "f"),
                (6, "\u{1F44D}\u{1F3FD}"),
                (8, "i"),
                (9, "j"),
                (10, "\u{1F1EF}\u{1F1F5}"),
                (12, "1\u{FE0F}\u{20E3}"),
                (14, "o"),
                (15, "p"),
            ]),
            "changed rows {changed_rows:?}"
        );
    }
}

/// A ZWJ family replaces `a` and `b` in `abcd👍🏽 ghij`. The run of cells
/// written again reaches the thumb at column 4, which writes its blank first
/// and stretches the run to column 7: `c`, `d`, the thumb, `g` and `h`.
#[test]
fn an_emoji_cluster_inside_the_written_again_cells_stretches_them_to_its_own_drawn_width() {
    let frame_area = Rect::new(0, 0, 10, 1);
    let mut first_frame_cells = Buffer::empty(frame_area);
    first_frame_cells.set_string(0, 0, "abcd", Style::default());
    first_frame_cells[(4, 0)].set_symbol("\u{1F44D}\u{1F3FD}");
    first_frame_cells.set_string(6, 0, "ghij", Style::default());
    let mut second_frame_cells = first_frame_cells.clone();
    second_frame_cells[(0, 0)].set_symbol("\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}");
    second_frame_cells[(1, 0)].set_symbol(" ");
    let listed_rows: &[u16] = &[0];

    for changed_rows in [None, Some(listed_rows)] {
        let (second_frame_bytes, host_terminal) = paint_two_frames_into_host_terminal(
            &first_frame_cells,
            &second_frame_cells,
            changed_rows,
        );

        assert_eq!(
            second_frame_bytes,
            "\x1b[1;2H \x1b[1;1H\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\x1b[1;3Hcd\x1b[1;6H \x1b[1;5H\u{1F44D}\u{1F3FD}\x1b[1;7Hgh\
             \x1b[39m\x1b[49m\x1b[59m\x1b[0m\x1b[?25l",
            "changed rows {changed_rows:?}"
        );
        assert_eq!(
            list_row_glyphs(&host_terminal, 0),
            build_row_glyphs(&[
                (0, "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}"),
                (2, "c"),
                (3, "d"),
                (4, "\u{1F44D}\u{1F3FD}"),
                (6, "g"),
                (7, "h"),
                (8, "i"),
                (9, "j"),
            ]),
            "changed rows {changed_rows:?}"
        );
    }
}

/// A ZWJ family at column 6 of an 8-column row writes the blank under it and
/// nothing past the row's end.
#[test]
fn an_emoji_cluster_at_the_right_edge_writes_no_cell_past_the_row() {
    let frame_area = Rect::new(0, 0, 8, 1);
    let mut first_frame_cells = Buffer::empty(frame_area);
    first_frame_cells.set_string(0, 0, "abcdefgh", Style::default());
    let mut second_frame_cells = first_frame_cells.clone();
    second_frame_cells[(6, 0)].set_symbol("\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}");
    second_frame_cells[(7, 0)].set_symbol(" ");
    let listed_rows: &[u16] = &[0];

    for changed_rows in [None, Some(listed_rows)] {
        let (second_frame_bytes, host_terminal) = paint_two_frames_into_host_terminal(
            &first_frame_cells,
            &second_frame_cells,
            changed_rows,
        );

        assert_eq!(
            second_frame_bytes,
            "\x1b[1;8H \x1b[1;7H\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\x1b[39m\x1b[49m\x1b[59m\x1b[0m\x1b[?25l",
            "changed rows {changed_rows:?}"
        );
        assert_eq!(
            list_row_glyphs(&host_terminal, 0),
            build_row_glyphs(&[
                (0, "a"),
                (1, "b"),
                (2, "c"),
                (3, "d"),
                (4, "e"),
                (5, "f"),
                (6, "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}"),
            ]),
            "changed rows {changed_rows:?}"
        );
    }
}

/// A cell that draws `glyph` in the link `link_number` of the pane the client
/// numbers `hyperlink_pane_number`.
fn build_linked_cell(glyph: &str, hyperlink_pane_number: u32, link_number: u64) -> Cell {
    let mut linked_cell = Cell::default();
    linked_cell.set_symbol(&format!(
        "{}{glyph}",
        koshi_renderer::render::hyperlink::format_hyperlink_symbol_prefix(
            NonZeroU32::new(hyperlink_pane_number).expect("a hyperlink pane number is not zero"),
            link_number
        )
    ));
    linked_cell.set_diff_option(CellDiffOption::ForcedWidth(
        NonZeroU16::new(
            u16::try_from(koshi_core::display_width::compute_text_display_width(glyph))
                .expect("a glyph fits a u16"),
        )
        .expect("a drawn glyph is at least one column"),
    ));
    linked_cell
}

/// The output holding `written_id` toward `uri`, and no other written id.
fn build_one_hyperlink_uri_by_written_id(
    written_id: &str,
    uri: &str,
) -> std::collections::HashMap<String, std::sync::Arc<str>> {
    std::collections::HashMap::from([(String::from(written_id), std::sync::Arc::from(uri))])
}

#[test]
fn a_linked_run_writes_one_open_sequence_one_close_sequence_and_each_glyph() {
    let recording_sink = RecordingSink::default();
    let mut frame_output = TerminalOutput::from_terminal_sink(Box::new(recording_sink.clone()));
    let mut terminal_output_backend = TerminalOutputBackend::from_terminal_output(&frame_output);
    frame_output.set_hyperlink_uri_by_written_id(build_one_hyperlink_uri_by_written_id(
        "koshi-4-17",
        "file://host/home/user/project/notes.md",
    ));
    let linked_cells: Vec<Cell> = ["n", "o", "t", "e"]
        .map(|glyph| build_linked_cell(glyph, 4, 17))
        .to_vec();
    let mut plain_cell = Cell::default();
    plain_cell.set_symbol("x");

    let cell_updates = linked_cells
        .iter()
        .enumerate()
        .map(|(column_index, linked_cell)| {
            (
                u16::try_from(column_index).expect("a small column"),
                0u16,
                linked_cell,
            )
        })
        .chain(std::iter::once((4, 0, &plain_cell)));
    Backend::draw(&mut terminal_output_backend, cell_updates).expect("the cells draw");
    frame_output.flush().expect("the frame writes out");

    assert_eq!(
        String::from_utf8_lossy(&recording_sink.take_recorded_bytes()),
        format!(
            "\u{1b}[1;1H\u{1b}]8;id=koshi-4-17;file://host/home/user/project/notes.md\u{1b}\\note\u{1b}]8;;\u{1b}\\x\u{1b}[39m\u{1b}[49m\u{1b}[59m\u{1b}[0m"
        )
    );
}

#[test]
fn a_half_repaint_of_a_link_writes_the_same_id() {
    let recording_sink = RecordingSink::default();
    let mut frame_output = TerminalOutput::from_terminal_sink(Box::new(recording_sink.clone()));
    let mut terminal_output_backend = TerminalOutputBackend::from_terminal_output(&frame_output);
    frame_output.set_hyperlink_uri_by_written_id(build_one_hyperlink_uri_by_written_id(
        "koshi-1-3",
        "https://example.com",
    ));
    let open_sequence = koshi_renderer::render::hyperlink::format_hyperlink_open_sequence(
        "koshi-1-3",
        "https://example.com",
    );
    let open_cell = build_linked_cell("o", 1, 3);
    let close_cell = build_linked_cell("o", 1, 3);

    // The whole run first.
    Backend::draw(
        &mut terminal_output_backend,
        [(0u16, 0u16, &open_cell), (1, 0, &close_cell)].into_iter(),
    )
    .expect("the run draws");
    frame_output.flush().expect("the frame writes out");
    let run_bytes = String::from_utf8_lossy(&recording_sink.take_recorded_bytes()).into_owned();
    assert_eq!(
        run_bytes,
        format!(
            "\u{1b}[1;1H{open_sequence}oo{HYPERLINK_CLOSE_SEQUENCE}\u{1b}[39m\u{1b}[49m\u{1b}[59m\u{1b}[0m"
        )
    );

    // Then the second cell alone: the same id, written again.
    Backend::draw(
        &mut terminal_output_backend,
        std::iter::once((1u16, 0u16, &close_cell)),
    )
    .expect("the cell draws");
    frame_output.flush().expect("the frame writes out");
    assert_eq!(
        String::from_utf8_lossy(&recording_sink.take_recorded_bytes()),
        format!(
            "\u{1b}[1;2H{open_sequence}o{HYPERLINK_CLOSE_SEQUENCE}\u{1b}[39m\u{1b}[49m\u{1b}[59m\u{1b}[0m"
        )
    );
}

#[test]
fn two_links_beside_each_other_write_their_own_sequences() {
    let recording_sink = RecordingSink::default();
    let mut frame_output = TerminalOutput::from_terminal_sink(Box::new(recording_sink.clone()));
    let mut terminal_output_backend = TerminalOutputBackend::from_terminal_output(&frame_output);
    frame_output.set_hyperlink_uri_by_written_id(std::collections::HashMap::from([
        (
            String::from("koshi-1-3"),
            std::sync::Arc::from("https://first.example"),
        ),
        (
            String::from("koshi-2-3"),
            std::sync::Arc::from("https://second.example"),
        ),
    ]));
    let first_open_sequence = koshi_renderer::render::hyperlink::format_hyperlink_open_sequence(
        "koshi-1-3",
        "https://first.example",
    );
    let second_open_sequence = koshi_renderer::render::hyperlink::format_hyperlink_open_sequence(
        "koshi-2-3",
        "https://second.example",
    );
    let first_cell = build_linked_cell("a", 1, 3);
    let second_cell = build_linked_cell("b", 2, 3);

    Backend::draw(
        &mut terminal_output_backend,
        [(0u16, 0u16, &first_cell), (1, 0, &second_cell)].into_iter(),
    )
    .expect("the cells draw");
    frame_output.flush().expect("the frame writes out");

    assert_eq!(
        String::from_utf8_lossy(&recording_sink.take_recorded_bytes()),
        format!(
            "\u{1b}[1;1H{first_open_sequence}a{HYPERLINK_CLOSE_SEQUENCE}{second_open_sequence}b{HYPERLINK_CLOSE_SEQUENCE}\u{1b}[39m\u{1b}[49m\u{1b}[59m\u{1b}[0m"
        )
    );
}

#[test]
fn a_covered_cell_whose_link_changed_is_written_again() {
    let terminal_size = build_terminal_size(6, 1);
    let recording_sink = RecordingSink::default();
    let mut frame_output = TerminalOutput::from_terminal_sink(Box::new(recording_sink.clone()));
    let mut paint_driver = PaintDriver::from_backend(
        TerminalOutputBackend::from_terminal_output(&frame_output),
        terminal_size,
    );
    let first_symbol_prefix = koshi_renderer::render::hyperlink::format_hyperlink_symbol_prefix(
        NonZeroU32::new(1).expect("1 is not zero"),
        17,
    );
    let second_symbol_prefix = koshi_renderer::render::hyperlink::format_hyperlink_symbol_prefix(
        NonZeroU32::new(1).expect("1 is not zero"),
        18,
    );
    let covered_uri = "https://example.com/covered";
    frame_output.set_hyperlink_uri_by_written_id(build_one_hyperlink_uri_by_written_id(
        "koshi-1-18",
        covered_uri,
    ));
    // A glyph of uncertain drawn width at column 0 covers column 1, whose cell
    // is a space in no link.
    paint_driver
        .draw_frame(terminal_size, None, |frame_buffer, _drawn_rows| {
            let glyph_cell = &mut frame_buffer[(0, 0)];
            glyph_cell.set_symbol(&format!(
                "{first_symbol_prefix}\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}"
            ));
            glyph_cell.set_diff_option(CellDiffOption::ForcedWidth(
                NonZeroU16::new(2).expect("2 is not zero"),
            ));
            frame_buffer[(1, 0)].set_symbol(" ");
            None
        })
        .expect("the linked frame draws");
    frame_output.flush().expect("the linked frame writes out");
    let _linked_frame_bytes = recording_sink.take_recorded_bytes();

    // The glyph loses its link, and the covered cell becomes a linked space.
    paint_driver
        .draw_frame(terminal_size, None, |frame_buffer, _drawn_rows| {
            let glyph_cell = &mut frame_buffer[(0, 0)];
            glyph_cell.set_symbol("\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}");
            glyph_cell.set_diff_option(CellDiffOption::ForcedWidth(
                NonZeroU16::new(2).expect("2 is not zero"),
            ));
            frame_buffer[(1, 0)].set_symbol(&format!("{second_symbol_prefix} "));
            None
        })
        .expect("the frame after the link draws");
    frame_output.flush().expect("the frame writes out");

    // The covered cell under the glyph is written first, then the glyph, then
    // the four blank cells the uncertain drawn width repairs.
    let expected_frame_bytes = format!(
        "\u{1b}[1;2H\u{1b}]8;id=koshi-1-18;{covered_uri}\u{1b}\\ \u{1b}]8;;\u{1b}\\\u{1b}[1;1H\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{1b}[1;3H    \u{1b}[39m\u{1b}[49m\u{1b}[59m\u{1b}[0m\u{1b}[?25l"
    );
    assert_eq!(
        String::from_utf8_lossy(&recording_sink.take_recorded_bytes()),
        expected_frame_bytes
    );
}

#[test]
fn the_written_run_holds_the_uri_from_the_map_exactly_once() {
    let recording_sink = RecordingSink::default();
    let mut frame_output = TerminalOutput::from_terminal_sink(Box::new(recording_sink.clone()));
    let mut terminal_output_backend = TerminalOutputBackend::from_terminal_output(&frame_output);
    let uri = "https://example.com/one";
    frame_output
        .set_hyperlink_uri_by_written_id(build_one_hyperlink_uri_by_written_id("koshi-1-17", uri));
    // Three cells in one link, then a cell of a written id the output does not
    // hold.
    let linked_cells: Vec<Cell> = ["n", "o", "t"]
        .map(|glyph| build_linked_cell(glyph, 1, 17))
        .to_vec();
    let unknown_link_cell = build_linked_cell("e", 1, 18);

    let cell_updates = linked_cells
        .iter()
        .enumerate()
        .map(|(column_index, linked_cell)| {
            (
                u16::try_from(column_index).expect("a small column"),
                0u16,
                linked_cell,
            )
        })
        .chain(std::iter::once((3, 0, &unknown_link_cell)));
    Backend::draw(&mut terminal_output_backend, cell_updates).expect("the cells draw");
    frame_output.flush().expect("the frame writes out");

    let frame_bytes = String::from_utf8_lossy(&recording_sink.take_recorded_bytes()).into_owned();
    assert_eq!(frame_bytes.matches(uri).count(), 1);
    assert_eq!(
        frame_bytes,
        format!(
            "\u{1b}[1;1H\u{1b}]8;id=koshi-1-17;{uri}\u{1b}\\not\u{1b}]8;;\u{1b}\\e\u{1b}[39m\u{1b}[49m\u{1b}[59m\u{1b}[0m"
        )
    );
}
