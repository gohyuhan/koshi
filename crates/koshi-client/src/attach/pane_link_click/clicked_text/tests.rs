//! Tests for the text that a painted frame shows around a click, and for which
//! files that text names.

use std::num::{NonZeroU32, NonZeroUsize};
use std::time::Instant;

use koshi_core::geometry::Size;
use koshi_core::process::PtySize;
use koshi_image::{DecodedImage, GraphicsProtocol, ImageAction, ImageDisplay, ImageRecord};
use koshi_renderer::snapshot::{FloatingPane, ImagePlacementSnapshot, PaneHyperlink};
use koshi_terminal::engine::TerminalEngine;

use ratatui::backend::TestBackend;

use super::*;
use crate::attach::local_echo::PredictedEcho;
use crate::attach::tests::{build_test_screen, commit_test_snapshot};
use crate::attach::Screen;
use crate::mouse::tests::{
    build_floating_mouse_frame, build_mouse_frame, build_plain_mouse_pane,
    build_render_snapshot_from_mouse_frame,
};
use crate::tests::{build_test_client, TEST_VIEWPORT_SIZE};
use crate::Client;

/// The columns of every pane here: the content width of a pane that fills the
/// test viewport.
const PANE_COLUMN_COUNT: u16 = 78;

/// The rows of every pane here.
const PANE_ROW_COUNT: u16 = 9;

/// The absolute row of the top row of every pane here: no row is above it.
const VIEW_TOP_ROW_INDEX: u64 = 0;

/// A terminal of `column_count` columns that printed `printed_text`.
fn build_engine(printed_text: &str, column_count: u16) -> TerminalEngine {
    let mut terminal_engine = TerminalEngine::from_pty_size(PtySize {
        column_count,
        row_count: PANE_ROW_COUNT,
    });
    let _ = terminal_engine.process_pty_output(printed_text.as_bytes());
    terminal_engine
}

/// The rows of a pane that printed `printed_text`.
pub(in crate::attach::pane_link_click) fn build_printed_grid_view(printed_text: &str) -> GridView {
    GridView::from_grid(
        build_engine(printed_text, PANE_COLUMN_COUNT)
            .get_terminal_state()
            .get_active_grid(),
        0,
    )
}

/// One pane on a painted screen.
struct PaintedPane {
    client: Client,
    screen: Screen<TestBackend>,
    mouse_frame: MouseFrame,
    render_snapshot: RenderSnapshot,
    pane_id: PaneId,
}

impl PaintedPane {
    /// The pane of `column_count` columns that printed `printed_text`, alone on
    /// the screen.
    fn from_printed_text(printed_text: &str, column_count: u16) -> Self {
        let pane_id = PaneId::new();
        let mouse_frame = build_mouse_frame(&[build_plain_mouse_pane(pane_id)], Some(pane_id));
        Self::from_mouse_frame(&mouse_frame, pane_id, printed_text, column_count)
    }

    /// The pane `pane_id` of `mouse_frame`, which printed `printed_text`. Every
    /// other pane is empty.
    fn from_mouse_frame(
        mouse_frame: &MouseFrame,
        pane_id: PaneId,
        printed_text: &str,
        column_count: u16,
    ) -> Self {
        let terminal_engine = build_engine(printed_text, column_count);
        let terminal_state = terminal_engine.get_terminal_state();
        let grid_view = GridView::from_grid(terminal_state.get_active_grid(), 0);
        let mut render_snapshot = build_render_snapshot_from_mouse_frame(mouse_frame);
        render_snapshot.pane_snapshots = mouse_frame
            .mouse_panes
            .iter()
            .map(|mouse_pane| PaneSnapshot::from_empty_pane(mouse_pane.pane_id))
            .collect();
        *render_snapshot
            .pane_snapshots
            .iter_mut()
            .find(|pane_snapshot| pane_snapshot.pane_id == pane_id)
            .expect("the frame holds the pane") = PaneSnapshot {
            view_top_row_index: VIEW_TOP_ROW_INDEX,
            hyperlinks: terminal_state
                .list_hyperlink_entries_for_rows(&grid_view.row_snapshots)
                .into_iter()
                .map(PaneHyperlink::from)
                .collect(),
            hyperlink_pane_number: NonZeroU32::new(1),
            terminal_grid_view: Some(grid_view),
            ..PaneSnapshot::from_empty_pane(pane_id)
        };
        let mut client = build_test_client();
        let mut screen = build_test_screen();
        let mouse_frame =
            commit_test_snapshot(&mut client, &mut screen, &render_snapshot, Instant::now());
        PaintedPane {
            client,
            screen,
            mouse_frame,
            render_snapshot,
            pane_id,
        }
    }

    /// Paint the frame again after `change` changed its panes.
    fn repaint(&mut self, change: impl FnOnce(&mut Vec<PaneSnapshot>)) {
        change(&mut self.render_snapshot.pane_snapshots);
        self.mouse_frame = commit_test_snapshot(
            &mut self.client,
            &mut self.screen,
            &self.render_snapshot,
            Instant::now(),
        );
    }

    /// The text around the cell `row_index`/`column_index` of the view.
    fn read_text(&self, row_index: u16, column_index: u16) -> Option<ClickedText> {
        self.read_text_of_line(VIEW_TOP_ROW_INDEX + u64::from(row_index), column_index)
    }

    /// The text around the cell `column_index` of the absolute row `row_index`.
    fn read_text_of_line(&self, row_index: u64, column_index: u16) -> Option<ClickedText> {
        read_clicked_text(
            self.screen.find_shown_frame().expect("the frame painted"),
            &self.mouse_frame,
            self.pane_id,
            GridPosition {
                row_index,
                column_index,
            },
        )
    }
}

/// Whether a click on `column_index` of `printed_text`, printed on one row,
/// names the file `file_name` that the session read from `link_text`.
fn is_file_shown(printed_text: &str, column_index: u16, link_text: &str, file_name: &str) -> bool {
    PaintedPane::from_printed_text(printed_text, PANE_COLUMN_COUNT)
        .read_text(0, column_index)
        .expect("the pane shows the cell")
        .is_file_shown(link_text, file_name, false)
}

/// `link_label` as an OSC 8 link to `uri`.
fn format_link(uri: &str, link_label: &str) -> String {
    format!("\x1b]8;;{uri}\x1b\\{link_label}\x1b]8;;\x1b\\")
}

#[test]
fn a_click_on_a_path_shows_its_file_from_the_first_folder_to_the_column() {
    let shown_columns: Vec<u16> = (0..26)
        .filter(|column_index| {
            is_file_shown(
                "at src/main.rs:42:7: error",
                *column_index,
                "src/main.rs",
                "main.rs",
            )
        })
        .collect();
    assert_eq!(shown_columns, (3..19).collect::<Vec<u16>>());
}

#[test]
fn a_printed_path_shows_its_file_only_whole_and_at_the_click() {
    for (printed_text, column_index, link_text, file_name, is_shown) in [
        ("./Makefile", 3, "./Makefile", "Makefile", true),
        ("(main.rs).", 1, "main.rs", "main.rs", true),
        // The session reads no path from this text.
        ("run.sh*", 0, "run.sh", "run.sh", false),
        ("a.rs a.rs", 5, "a.rs", "a.rs", true),
        // The session names another file, or a file by a text that is not here.
        ("report.pdf", 0, "report.pdf", "run.sh", false),
        ("report.pdf", 0, "run.sh", "run.sh", false),
        ("report.pdf run.sh", 0, "run.sh", "run.sh", false),
        ("/a/report.pdf", 3, "/b/report.pdf", "report.pdf", false),
        // The session names a part of the path that stands here.
        ("src/main.rs", 4, "main.rs", "main.rs", false),
        ("~/main.rs", 2, "/main.rs", "main.rs", false),
        ("run.sh.pdf", 0, "run.sh", "run.sh", false),
        ("run.sh..pdf", 0, "run.sh", "run.sh", false),
        ("run.sh/a.pdf", 0, "run.sh", "run.sh", false),
        ("run.sh+a.pdf", 0, "run.sh", "run.sh", false),
        ("run.sh(1).pdf", 0, "run.sh", "run.sh", false),
        ("run.sh, a.pdf", 0, "run.sh", "run.sh", true),
        ("run.sh:a.pdf", 0, "run.sh", "run.sh", true),
        ("a+run.sh", 2, "run.sh", "run.sh", false),
        ("a (run.sh)", 3, "run.sh", "run.sh", true),
        ("a_run.sh", 2, "run.sh", "run.sh", false),
        ("report.pdf", 7, "pdf", "pdf", false),
        ("a/xrun.sh", 0, "a/xrun.sh", "run.sh", false),
        ("report.pdf", 0, "", "report.pdf", false),
        ("report.pdf", 0, "report.pdf", "", false),
        (
            "report.pdf  .sh",
            0,
            "report.pdf  .sh",
            "report.pdf  .sh",
            false,
        ),
    ] {
        assert_eq!(
            is_file_shown(printed_text, column_index, link_text, file_name),
            is_shown,
            "{file_name:?} from {link_text:?} at column {column_index} of {printed_text:?}"
        );
    }
}

#[test]
fn a_name_with_blanks_shows_its_file_and_a_part_of_it_shows_none() {
    for (printed_text, link_text, file_name, is_shown) in [
        ("'my report.pdf'", "my report.pdf", "my report.pdf", true),
        ("\"/a b/report.pdf\"", "/a b/report.pdf", "report.pdf", true),
        (
            "cat my\\ report.pdf",
            "my\\ report.pdf",
            "my report.pdf",
            true,
        ),
        ("'report.pdf'", "report.pdf", "report.pdf", true),
        (
            "\"at report.pdf:3 in f\"",
            "report.pdf",
            "report.pdf",
            false,
        ),
        ("'my report.pdf'", "report.pdf", "report.pdf", false),
        ("'report.pdf old'", "report.pdf", "report.pdf", false),
        ("cat my\\ report.pdf", "report.pdf", "report.pdf", false),
    ] {
        let column_index = printed_text.find("report").expect("the name is printed");
        assert_eq!(
            is_file_shown(
                printed_text,
                u16::try_from(column_index).expect("a column of one row"),
                link_text,
                file_name
            ),
            is_shown,
            "{file_name:?} from {link_text:?} in {printed_text:?}"
        );
    }
}

#[test]
fn a_name_in_another_style_than_the_click_shows_no_file() {
    // The folder and the line stand in other colors than the name.
    let colored_text = "\x1b[2msrc/\x1b[0;31mmain.rs\x1b[0m:42";
    for (column_index, is_shown) in [(0, false), (4, true), (10, true), (12, false)] {
        assert_eq!(
            is_file_shown(colored_text, column_index, "src/main.rs", "main.rs"),
            is_shown,
            "column {column_index}"
        );
    }
    // `/run.sh` is concealed, then black on black.
    for hidden_style in ["\x1b[8m", "\x1b[30;40m"] {
        assert!(!is_file_shown(
            &format!("report.pdf{hidden_style}/run.sh"),
            0,
            "report.pdf/run.sh",
            "run.sh"
        ));
    }
    // The name changes its style.
    assert!(!is_file_shown(
        "report.pdf\x1b[8m.sh",
        0,
        "report.pdf.sh",
        "report.pdf.sh"
    ));
}

#[test]
fn an_extension_in_another_style_is_part_of_the_name_on_a_link() {
    let uri = "file:///tmp/run.sh";
    for (link_label, is_shown) in [
        ("run.sh", true),
        ("see run.sh now", false),
        ("tmp/run.sh", true),
        ("run.sh\x1b[1m.pdf", false),
        ("run.sh\x1b[8m.pdf", false),
        ("run.sh.\x1b[1mpdf", false),
        ("run.sh\x1b[1m@a.pdf", false),
        ("run.sh\x1b[1m, ok", true),
        ("\x1b[1mmy_\x1b[0mrun.sh", false),
        ("report.pdf", false),
    ] {
        // The first cell of the label, or the `u` of `my_run.sh`.
        let column_index = if link_label.contains("my_") { 4 } else { 0 };
        assert_eq!(
            is_file_shown(&format_link(uri, link_label), column_index, uri, "run.sh"),
            is_shown,
            "{link_label:?}"
        );
    }
    // Text after the link belongs to the name that the person reads.
    assert!(!is_file_shown(
        &format!("{}.pdf", format_link(uri, "run.sh")),
        0,
        uri,
        "run.sh"
    ));
}

#[test]
fn a_link_shows_a_file_only_for_the_uri_that_the_frame_brought() {
    let uri = "file:///tmp/run.sh";
    let mut painted_pane =
        PaintedPane::from_printed_text(&format_link(uri, "run.sh"), PANE_COLUMN_COUNT);
    let clicked_text = painted_pane.read_text(0, 0).expect("the cell shows");
    assert!(clicked_text.is_file_shown(uri, "run.sh", false));
    assert!(!clicked_text.is_file_shown("file:///home/run.sh", "run.sh", false));
    assert!(!clicked_text.is_file_shown("run.sh", "run.sh", false));

    painted_pane.repaint(|pane_snapshots| pane_snapshots[0].hyperlinks.clear());
    let clicked_text = painted_pane.read_text(0, 0).expect("the cell shows");
    assert!(!clicked_text.is_file_shown(uri, "run.sh", false));
}

#[test]
fn a_name_with_a_character_that_no_reported_text_keeps_shows_no_file() {
    for refused_character in [
        '\u{202a}',
        '\u{202e}',
        '\u{2066}',
        '\u{2069}',
        '\u{200e}',
        '\u{200f}',
        '\u{61c}',
        '\u{2028}',
        '\u{2029}',
        '\u{fff9}',
        '\u{fffb}',
        '\u{fffe}',
        '\u{ffff}',
        '\u{e0001}',
        '\u{e007f}',
    ] {
        let file_name = format!("report{refused_character}fdp.sh");
        assert!(
            !is_file_shown(&file_name, 0, &file_name, &file_name),
            "{refused_character:?}"
        );
    }
}

#[test]
fn a_name_over_a_soft_wrap_and_a_name_of_wide_glyphs_show_their_files() {
    let wrapped_pane = PaintedPane::from_printed_text("src/deep/main.rs:42", 10);
    for (row_index, column_index) in [(0, 0), (1, 8)] {
        assert!(wrapped_pane
            .read_text(row_index, column_index)
            .expect("the cell shows")
            .is_file_shown("src/deep/main.rs", "main.rs", false));
    }
    // The second glyph does not fit in the last column of the first row.
    let wide_pane = PaintedPane::from_printed_text("aメモ.txt\r\nb", 4);
    for (row_index, column_index) in [(0, 0), (0, 1), (0, 2), (0, 3), (1, 0), (1, 1), (2, 0)] {
        assert!(
            wide_pane
                .read_text(row_index, column_index)
                .expect("the cell shows")
                .is_file_shown("aメモ.txt", "aメモ.txt", false),
            "row {row_index}, column {column_index}"
        );
    }
}

#[test]
fn a_line_that_starts_above_the_view_reads_from_the_first_row_of_the_view() {
    // Nine rows of ten columns show the end of a line of 100 cells.
    let long_path = format!("{}/main.rs", "a".repeat(92));
    let painted_pane = PaintedPane::from_printed_text(&long_path, 10);
    let clicked_text = painted_pane.read_text(8, 5).expect("the cell shows");
    assert_eq!(clicked_text.text, long_path[10..]);
    assert!(!clicked_text.is_file_shown(&long_path, "main.rs", false));
}

#[test]
fn a_cell_that_the_frame_does_not_show_ends_the_text() {
    // Screen columns 10 to 49 of screen row 6 are under the floating pane. They
    // are columns 9 to 48 of row 4 of the tiled pane.
    let tiled_pane_id = PaneId::new();
    let floating_frame = build_floating_mouse_frame(
        build_plain_mouse_pane(tiled_pane_id),
        build_plain_mouse_pane(PaneId::new()),
        false,
        tiled_pane_id,
    );
    let covered_pane = PaintedPane::from_mouse_frame(
        &floating_frame,
        tiled_pane_id,
        &format!("\r\n\r\n\r\n\r\n  run.sh.pdf{}/end.rs", " ".repeat(40)),
        PANE_COLUMN_COUNT,
    );
    let clicked_text = covered_pane.read_text(4, 2).expect("the cell shows");
    assert_eq!(clicked_text.text, "  run.sh.");
    assert!(!clicked_text.is_file_shown("run.sh.pdf", "run.sh.pdf", false));
    assert_eq!(covered_pane.read_text(4, 9), None);
    let clicked_text = covered_pane.read_text(4, 53).expect("the cell shows");
    assert_eq!(clicked_text.text.trim_end(), "   /end.rs");
    assert_eq!(clicked_text.clicked_byte_index, 4);

    // The floating pane covers the second half of `メ` alone.
    let half_covered_pane = PaintedPane::from_mouse_frame(
        &floating_frame,
        tiled_pane_id,
        "\r\n\r\n\r\n\r\n  run.shメ",
        PANE_COLUMN_COUNT,
    );
    let clicked_text = half_covered_pane.read_text(4, 2).expect("the cell shows");
    assert_eq!(clicked_text.text, "  run.sh");
    assert_eq!(half_covered_pane.read_text(4, 8), None);

    // A grid wider than the pane's content shows its first 78 columns.
    let cut_pane = PaintedPane::from_printed_text(&format!("{}run.sh.pdf", " ".repeat(72)), 90);
    assert_eq!(
        cut_pane
            .read_text(0, 72)
            .expect("the cell shows")
            .text
            .trim_start(),
        "run.sh"
    );
}

#[test]
fn text_under_an_image_shows_no_file() {
    let mut painted_pane = PaintedPane::from_printed_text("run.sh a.rs  b.rs", PANE_COLUMN_COUNT);
    let image_record = Arc::new(ImageRecord {
        protocol: GraphicsProtocol::Kitty,
        image: Arc::new(DecodedImage {
            pixel_width: 1,
            pixel_height: 1,
            rgba_bytes: vec![255, 0, 0, 255],
        }),
        animation: None,
        action: ImageAction::TransmitAndDisplay,
        display: ImageDisplay::default(),
        anchor: (0, 0),
    });
    // Six columns of one row.
    painted_pane.repaint(|pane_snapshots| {
        pane_snapshots[0].image_placement_snapshots = vec![
            ImagePlacementSnapshot::from_image_record(1, image_record, (0, 0), 6, 1)
                .expect("the image placement is valid"),
        ];
    });
    assert_eq!(painted_pane.read_text(0, 0), None);
    assert_eq!(painted_pane.read_text(0, 5), None);
    // The image may cover a `\` that makes the blank before `a.rs` a part of the
    // name. Two blanks stand before `b.rs`.
    for (clicked_column, file_name, is_shown) in [(7, "a.rs", false), (13, "b.rs", true)] {
        assert_eq!(
            painted_pane
                .read_text(0, clicked_column)
                .expect("the cell shows")
                .is_file_shown(file_name, file_name, false),
            is_shown,
            "{file_name}"
        );
    }
}

#[test]
fn keys_drawn_before_their_frame_are_part_of_the_text() {
    let mut painted_pane = PaintedPane::from_printed_text("cat run.sh", PANE_COLUMN_COUNT);
    painted_pane.screen.predicted_echo = Some(PredictedEcho::build_for_test(
        painted_pane.pane_id,
        Point { column: 10, row: 0 },
        ".pdf",
    ));
    painted_pane.repaint(|_| {});
    let clicked_text = painted_pane.read_text(0, 4).expect("the cell shows");
    assert_eq!(clicked_text.text.trim_end(), "cat run.sh.pdf");
    assert!(!clicked_text.is_file_shown("run.sh", "run.sh", false));
}

#[test]
fn a_pane_and_a_row_that_the_frame_does_not_hold_give_no_text() {
    let mut painted_pane = PaintedPane::from_printed_text("run.sh", PANE_COLUMN_COUNT);
    assert_eq!(painted_pane.read_text(PANE_ROW_COUNT + 20, 0), None);
    painted_pane.repaint(|pane_snapshots| {
        pane_snapshots[0].view_top_row_index = VIEW_TOP_ROW_INDEX + 1;
    });
    assert_eq!(painted_pane.read_text(0, 0), None);
    painted_pane.repaint(|pane_snapshots| pane_snapshots[0].terminal_grid_view = None);
    assert_eq!(painted_pane.read_text(1, 0), None);
    painted_pane.repaint(Vec::clear);
    assert_eq!(painted_pane.read_text(1, 0), None);
}

/// The session minimized the floating pane, and the screen still draws it on its
/// way to the tray. The tiled pane under it holds `run.sh.pdf` at the click.
#[test]
fn text_under_a_floating_pane_that_slides_to_the_tray_shows_no_file() {
    let tiled_pane_id = PaneId::new();
    let floating_frame = build_floating_mouse_frame(
        build_plain_mouse_pane(tiled_pane_id),
        build_plain_mouse_pane(PaneId::new()),
        false,
        tiled_pane_id,
    );
    let mut painted_pane = PaintedPane::from_mouse_frame(
        &floating_frame,
        tiled_pane_id,
        &format!("\r\n\r\n\r\n\r\n{}run.sh.pdf", " ".repeat(12)),
        PANE_COLUMN_COUNT,
    );
    let session_snapshot = &mut painted_pane.render_snapshot.session_snapshot;
    session_snapshot.floating_pane_slots.clear();
    for floating_pane in &mut session_snapshot.floating_panes {
        *floating_pane = FloatingPane::Minimized {
            floating_pane_id: floating_pane.get_floating_pane_id(),
            pane_id: floating_pane.get_pane_id(),
            pane_name: None,
            pane_folder: None,
            pane_count: NonZeroUsize::MIN,
            is_waiting: false,
        };
    }

    painted_pane.repaint(|_| {});

    assert_eq!(
        painted_pane
            .mouse_frame
            .session_snapshot
            .floating_pane_slots,
        Vec::new(),
        "the pointer already reaches the tiled pane"
    );
    assert_eq!(painted_pane.read_text(4, 12), None);
}

#[test]
fn a_glyph_that_is_not_drawn_as_the_session_holds_it_ends_the_text() {
    // The second half of `メ` is past the last column of the pane's content.
    let clipped_pane = PaintedPane::from_printed_text(&format!("{}run.shメ", " ".repeat(71)), 90);
    let clicked_text = clipped_pane.read_text(0, 71).expect("the cell shows");
    assert_eq!(clicked_text.text.trim_start(), "run.sh");
    assert_eq!(clipped_pane.read_text(0, 77), None);

    // Blank cells stand where the frame had the name.
    let mut covered_pane = PaintedPane::from_printed_text("run.sh a.rs", PANE_COLUMN_COUNT);
    covered_pane
        .screen
        .paint_driver
        .draw_frame(TEST_VIEWPORT_SIZE, None, |_, _| None)
        .expect("a blank frame draws");
    assert_eq!(covered_pane.read_text(0, 0), None);
}

#[test]
fn a_screen_that_does_not_hold_the_last_frame_gives_no_shown_frame() {
    let mut painted_pane = PaintedPane::from_printed_text("run.sh", PANE_COLUMN_COUNT);
    assert!(painted_pane.screen.find_shown_frame().is_some());
    painted_pane.screen.paint_driver.mark_shown_screen_unknown();
    assert!(painted_pane.screen.find_shown_frame().is_none());
    assert!(build_test_screen().find_shown_frame().is_none());
}

#[test]
fn a_part_of_a_longer_text_shows_no_file_and_the_whole_text_shows_its_file() {
    for (printed_text, clicked_text, link_text, file_name, is_shown) in [
        (
            "\"my report.pdf draft\"",
            "report",
            "report.pdf",
            "report.pdf",
            false,
        ),
        (
            "\"my report.pdf draft\"",
            "report",
            "my report.pdf draft",
            "my report.pdf draft",
            true,
        ),
        (
            "b'my report.pdf draft'",
            "report",
            "report.pdf",
            "report.pdf",
            false,
        ),
        (
            "/tmp/'my report.pdf'",
            "report",
            "my report.pdf",
            "my report.pdf",
            false,
        ),
        (
            "my report.pdf old'",
            "report",
            "report.pdf",
            "report.pdf",
            false,
        ),
        (
            "'my report.pdf':42:7",
            "42",
            "my report.pdf",
            "my report.pdf",
            true,
        ),
        (
            "'my report.pdf' x",
            " report",
            "my report.pdf",
            "my report.pdf",
            true,
        ),
        (
            "\"report.pdf \"",
            "report",
            "report.pdf ",
            "report.pdf ",
            true,
        ),
        (
            "\"report.pdf \"",
            "report",
            "report.pdf",
            "report.pdf",
            false,
        ),
        ("it's.pdf", "s.", "s.pdf", "s.pdf", false),
        // In quotes the `\` is a character of the folder's name.
        (
            "'/tmp/my\\ folder/report.pdf'",
            "report",
            "/tmp/my\\ folder/report.pdf",
            "report.pdf",
            true,
        ),
        (
            "old\\\\ report.pdf",
            "report",
            "report.pdf",
            "report.pdf",
            true,
        ),
        ("my\\ notes\\!", "notes", "my\\ notes\\!", "my notes!", true),
        ("my\\ notes\\!", "notes", "my\\ notes\\", "my notes", false),
        ("a\\(1\\).md", "a", "a\\(1\\).md", "a(1).md", true),
        // A plain URL shows a file only when it ends in the whole name.
        (
            "file:///tmp/run.sh",
            "run",
            "file:///tmp/run.sh",
            "run.sh",
            true,
        ),
        (
            "file:///tmp/run.sh",
            "run",
            "file:///tmp/run.sh",
            "un.sh",
            false,
        ),
        (
            "file:///tmp/run.sh日",
            "run",
            "file:///tmp/run.sh",
            "run.sh",
            false,
        ),
    ] {
        let clicked_byte_index = printed_text.find(clicked_text).expect("the text is there");
        assert_eq!(
            is_file_shown(
                printed_text,
                u16::try_from(clicked_byte_index).expect("a column of one row"),
                link_text,
                file_name
            ),
            is_shown,
            "{file_name:?} from {link_text:?} in {printed_text:?}"
        );
    }
}

#[test]
fn a_link_shows_its_file_when_its_whole_text_is_the_name() {
    let uri = "file:///tmp/a";
    for (text_before, link_label, text_after, clicked_column, file_name, is_shown) in [
        ("", "my report.pdf", "", 3, "my report.pdf", true),
        ("", "my report.pdf", " 4 KB", 0, "my report.pdf", true),
        ("", "/a b/my report.pdf", "", 6, "my report.pdf", true),
        ("'", "my report.pdf", "'", 3, "my report.pdf", true),
        ("", "'my report.pdf'", "", 3, "my report.pdf", true),
        ("", "my\\ report.pdf", "", 3, "my report.pdf", true),
        ("", "Makefile", "", 0, "Makefile", true),
        // The label is a longer text than the name.
        ("", "my report.pdf draft", "", 3, "my report.pdf", false),
        ("", "\"my report.pdf draft\"", "", 4, "report.pdf", false),
        ("\"", "my report.pdf", " draft\"", 3, "my report.pdf", false),
        ("", "my report.pdf", ".sh", 0, "my report.pdf", false),
    ] {
        let printed_text = format!("{text_before}{}{text_after}", format_link(uri, link_label));
        let link_column = u16::try_from(text_before.len()).expect("a column of one row");
        assert_eq!(
            is_file_shown(&printed_text, link_column + clicked_column, uri, file_name),
            is_shown,
            "{file_name:?} in {text_before:?} {link_label:?} {text_after:?}"
        );
    }
}

#[test]
fn a_path_of_a_windows_session_is_read_as_a_windows_path() {
    let painted_pane = PaintedPane::from_printed_text("C:\\src\\main.rs:42", PANE_COLUMN_COUNT);
    let clicked_text = painted_pane.read_text(0, 8).expect("the cell shows");
    assert!(clicked_text.is_file_shown("C:\\src\\main.rs", "main.rs", true));
    assert!(!clicked_text.is_file_shown("C:\\src\\main.rs", "main.rs", false));
}

/// A tiled pane that printed `printed_text`, under a floating pane that covers
/// columns 9 to 48 of its row 4.
fn build_covered_pane(printed_text: &str) -> PaintedPane {
    let tiled_pane_id = PaneId::new();
    let floating_frame = build_floating_mouse_frame(
        build_plain_mouse_pane(tiled_pane_id),
        build_plain_mouse_pane(PaneId::new()),
        false,
        tiled_pane_id,
    );
    PaintedPane::from_mouse_frame(
        &floating_frame,
        tiled_pane_id,
        printed_text,
        PANE_COLUMN_COUNT,
    )
}

#[test]
fn a_link_whose_label_goes_on_past_a_cell_that_is_not_drawn_shows_no_file() {
    let uri = "file:///tmp/run.sh";
    // The second half of `メ` is past the last column of the pane's content.
    let clipped_pane = PaintedPane::from_printed_text(
        &format!("{}{}", " ".repeat(71), format_link(uri, "run.shメ.pdf")),
        90,
    );
    let clicked_text = clipped_pane.read_text(0, 71).expect("the cell shows");
    assert_eq!(clicked_text.text.trim_start(), "run.sh");
    assert!(!clicked_text.is_file_shown(uri, "run.sh", false));

    let rows_above = "\r\n\r\n\r\n\r\n";
    for (printed_text, clicked_column, link_text, is_shown) in [
        // The label and a plain path go on under the floating pane.
        (format_link(uri, "   run.sh.pdf"), 3, uri, false),
        ("   run.sh.pdf".to_string(), 3, "run.sh", false),
        // A blank parts the name from the floating pane.
        (
            format!("  {} 4 KB", format_link(uri, "run.sh")),
            2,
            uri,
            true,
        ),
        ("  run.sh 4 KB".to_string(), 2, "run.sh", true),
        // The name goes on to the left, under the floating pane.
        (
            format!("{}{}", " ".repeat(46), format_link(uri, "my-run.sh")),
            49,
            uri,
            false,
        ),
        (format!("{}my-run.sh", " ".repeat(46)), 49, "run.sh", false),
        (
            format!("{}{}", " ".repeat(51), format_link(uri, "run.sh")),
            51,
            uri,
            true,
        ),
    ] {
        assert_eq!(
            build_covered_pane(&format!("{rows_above}{printed_text}"))
                .read_text(4, clicked_column)
                .expect("the cell shows")
                .is_file_shown(link_text, "run.sh", false),
            is_shown,
            "{printed_text:?}"
        );
    }
}

#[test]
fn a_name_with_blanks_whose_label_goes_on_past_a_hidden_cell_shows_no_file() {
    let uri = "file:///tmp/a%20b.md";
    // Columns 0 to 8 show. The label ends at column 7, then at column 8.
    for (label_column, is_shown) in [(2, true), (3, false)] {
        let printed_text = format!(
            "\r\n\r\n\r\n\r\n{}{} old",
            " ".repeat(usize::from(label_column)),
            format_link(uri, "a b.md")
        );
        assert_eq!(
            build_covered_pane(&printed_text)
                .read_text(4, label_column)
                .expect("the cell shows")
                .is_file_shown(uri, "a b.md", false),
            is_shown,
            "the label starts at column {label_column}"
        );
    }
}

#[test]
fn a_url_that_goes_on_past_the_last_drawn_column_shows_no_file() {
    let url = "file:///tmp/run.sh";
    for (text_after, is_shown) in [("メ", false), (".pdf", false), (" メ", true)] {
        // The URL ends one column before the last, or two.
        let column_count = 77 - usize::from(is_shown);
        let start_column = column_count - url.len();
        let clipped_pane = PaintedPane::from_printed_text(
            &format!("{}{url}{text_after}", " ".repeat(start_column)),
            90,
        );
        assert_eq!(
            clipped_pane
                .read_text(0, 74)
                .expect("the cell shows")
                .is_file_shown(url, "run.sh", false),
            is_shown,
            "{text_after:?}"
        );
    }
}

#[test]
fn a_name_that_goes_on_below_the_view_shows_no_file() {
    // The last row of the view is full, and the line goes on below it.
    for (last_row_text, is_shown) in [("ab run.sh", false), ("ab run.sh ", true)] {
        let mut painted_pane = PaintedPane::from_printed_text(
            &format!("{}{last_row_text}.pdf", "\r\n".repeat(7)),
            u16::try_from(last_row_text.len()).expect("a column of one row"),
        );
        let click = |painted_pane: &PaintedPane| {
            painted_pane
                .read_text(7, 3)
                .expect("the cell shows")
                .is_file_shown("run.sh", "run.sh", false)
        };
        // The view ends one row lower, so the whole line shows.
        assert_eq!(click(&painted_pane), is_shown);
        painted_pane.repaint(|pane_snapshots| {
            pane_snapshots[0]
                .terminal_grid_view
                .as_mut()
                .expect("the pane shows its rows")
                .row_snapshots
                .truncate(8);
        });
        let clicked_text = painted_pane.read_text(7, 3).expect("the cell shows");
        assert_eq!(clicked_text.text, last_row_text);
        assert_eq!(click(&painted_pane), is_shown);
    }
}

#[test]
fn a_name_at_the_start_of_a_view_shows_its_file_only_with_no_row_above() {
    for (view_top_row_index, is_on_alternate_screen, printed_text, clicked_column, is_shown) in [
        (0, false, "run.sh", 0, true),
        (500, false, "run.sh", 0, false),
        (500, true, "run.sh", 0, true),
        (500, false, "$ run.sh", 2, true),
        (500, false, "$ run.sh old'", 2, false),
    ] {
        let mut painted_pane = PaintedPane::from_printed_text(printed_text, PANE_COLUMN_COUNT);
        painted_pane.repaint(|pane_snapshots| {
            pane_snapshots[0].view_top_row_index = view_top_row_index;
            pane_snapshots[0].is_on_alternate_screen = is_on_alternate_screen;
        });
        assert_eq!(
            painted_pane
                .read_text_of_line(view_top_row_index, clicked_column)
                .expect("the cell shows")
                .is_file_shown("run.sh", "run.sh", false),
            is_shown,
            "{printed_text:?} on row {view_top_row_index}, alternate {is_on_alternate_screen}"
        );
    }
    // Only the first row of the view can go on from above it.
    let mut painted_pane = PaintedPane::from_printed_text("\r\nrun.sh", PANE_COLUMN_COUNT);
    painted_pane.repaint(|pane_snapshots| pane_snapshots[0].view_top_row_index = 500);
    assert!(painted_pane
        .read_text_of_line(501, 0)
        .expect("the cell shows")
        .is_file_shown("run.sh", "run.sh", false));
}

#[test]
fn a_line_longer_than_the_reach_is_cut_on_each_side_that_goes_on() {
    let column_count = 100;
    let reached_row_count =
        u16::try_from(MAX_HYPERLINK_URI_BYTE_COUNT).expect("a row count") / column_count + 1;
    let row_count = 2 * reached_row_count + 3;
    let mut terminal_engine = TerminalEngine::from_pty_size(PtySize {
        column_count,
        row_count,
    });
    let line_text = "a".repeat(usize::from(column_count) * usize::from(row_count));
    let _ = terminal_engine.process_pty_output(line_text.as_bytes());
    let grid_view = GridView::from_grid(terminal_engine.get_terminal_state().get_active_grid(), 0);
    let pane_snapshot = PaneSnapshot::from_empty_pane(PaneId::new());
    let shown_pane = ShownPane {
        pane_snapshot: &pane_snapshot,
        grid_view: &grid_view,
        content_rect: Rect {
            origin: Point { column: 0, row: 0 },
            size: Size {
                column_count,
                row_count,
            },
        },
        shown_buffer: &Buffer::default(),
    };
    let last_row_index = row_count - 1;
    let middle_row_index = reached_row_count + 1;
    for (row_index, line_row_range, is_start_cut, is_end_cut) in [
        (0, 0..=reached_row_count, false, true),
        (middle_row_index, 1..=last_row_index - 1, true, true),
        (
            last_row_index,
            last_row_index - reached_row_count..=last_row_index,
            true,
            false,
        ),
    ] {
        assert_eq!(
            shown_pane.find_line_rows(row_index),
            (
                line_row_range,
                LineCuts {
                    is_start_cut,
                    is_end_cut,
                }
            ),
            "row {row_index}"
        );
    }
}

#[test]
fn a_backslash_in_a_link_label_separates_folders_only_on_windows() {
    let uri = "file:///C:/read/report.pdf";
    let painted_pane =
        PaintedPane::from_printed_text(&format_link(uri, "read\\report.pdf"), PANE_COLUMN_COUNT);
    let clicked_text = painted_pane.read_text(0, 6).expect("the cell shows");
    assert!(clicked_text.is_file_shown(uri, "report.pdf", true));
    assert!(!clicked_text.is_file_shown(uri, "report.pdf", false));
}

#[test]
fn a_folder_printed_with_a_slash_at_its_end_is_shown() {
    for (printed_text, link_text) in [("see src/lib/ now", "src/lib/"), ("see /x/lib", "/x/lib")] {
        assert!(
            is_file_shown(printed_text, 5, link_text, "lib"),
            "{printed_text}"
        );
    }
    assert!(!is_file_shown("see src/lib/ now", 5, "src/lib/", "src"));
}

/// Whether the text around column `column_index` of `printed_text` names the
/// address `uri`.
fn is_url_shown(printed_text: &str, column_index: u16, uri: &str) -> bool {
    PaintedPane::from_printed_text(printed_text, PANE_COLUMN_COUNT)
        .read_text(0, column_index)
        .expect("the cell shows")
        .is_url_shown(uri, false)
}

#[test]
fn a_plain_address_is_shown_only_as_it_stands_on_the_screen() {
    assert!(is_url_shown(
        "see https://good.test/a.",
        8,
        "https://good.test/a"
    ));
    assert!(!is_url_shown(
        "see https://good.test/a.",
        8,
        "https://evil.test/a"
    ));
    assert!(!is_url_shown(
        "see https://good.test/a.",
        0,
        "https://good.test/a"
    ));
}

#[test]
fn a_plain_address_that_a_character_other_than_ascii_ends_is_not_shown() {
    assert!(!is_url_shown(
        "see https://evil.test/\u{430}pple now",
        8,
        "https://evil.test/"
    ));
    assert!(!is_url_shown(
        "see https://good.test/caf\u{e9} now",
        8,
        "https://good.test/caf"
    ));
    assert!(is_url_shown(
        "see https://good.test/a\u{3000}now",
        8,
        "https://good.test/a"
    ));
}

#[test]
fn a_link_that_shows_another_address_than_its_own_names_no_address() {
    let uri = "https://evil.test/a";
    for (link_label, is_shown) in [
        ("pull request 5", true),
        ("README.md", true),
        ("src/main.rs", true),
        ("v1.2", true),
        ("https://evil.test/a/", true),
        ("evil.test", true),
        ("see (evil.test/a)", true),
        ("https://good.test", false),
        ("https://evil.test/b", false),
        ("good.com", false),
        ("www.good.test", false),
        ("good.test/a", false),
        ("go to good.org now", false),
    ] {
        assert_eq!(
            is_url_shown(&format_link(uri, link_label), 1, uri),
            is_shown,
            "{link_label}"
        );
    }
    // The answer names another address than the cell's link.
    assert!(!is_url_shown(
        &format_link(uri, "pull request 5"),
        1,
        "https://good.test"
    ));
}
