//! Tests for stock frame composition.
//!
//! The three zones render into a ratatui buffer. Tabs show their marker, and
//! the mode tag tracks the client lock mode, its mouse-select state and a
//! reconnecting viewer. Pane borders draw with focus and hover highlighting.
//! A tiled pane's title starts after the three placement handle cells, so a
//! shown handle covers no title cell at any width, with a wide-character
//! title, and on an open stack member under a collapsed header. A top border
//! hover draws the handle in the hover style, and a handle hover adds the
//! placement hover outline and tint.
//! Terminal cells paint into pane content rects with their styles, wide-glyph
//! handling and highlight spans. Each drawn cell takes the columns that
//! `compute_text_display_width` gives its symbol: a cell that holds `U+17D8`
//! takes 1 column. Chrome text is measured and placed at the same widths, and
//! a span stops at its first grapheme that does not fit. Collapsed stack
//! members render as theme-filled title strips. The committed region solve
//! decides which chrome rows draw and where the pane rectangle sits.
//!
//! The focused pane's cursor cell is reported, clamped inside its content
//! area, and hidden for an unfocused pane, a pane with no grid, and a hidden or
//! app-hidden cursor. A focused floating pane's cursor takes no letterbox
//! offset. A cursor cell that a floating pane drawn above covers, or that lies
//! past the pane area, shows no cursor. The cursor style follows the focused
//! pane. A centered too-small overlay replaces the frame when the tab has no
//! room for any pane. A viewport larger than the tab size centers the layout
//! and letterboxes the margin, with the cursor shifted to match. Degenerate
//! sizes are safe, including a buffer shorter than the laid-out frame. Pane
//! placement keeps pane titles visible while the source and destination
//! previews soften their pane areas.
//!
//! For seeded frames, a frame that draws listed rows into a buffer of stale
//! cells leaves each listed row as a frame that draws every row leaves it,
//! and no drawn cell reaches past its row. The changed rows of two frames are
//! the buffer rows their replaced pane rows land on, tiled, letterboxed or
//! floating, and a change drawn outside the pane rows lists none. A tiled
//! pane that prints under a floating pane keeps the floating cells on top. A
//! pane border draws the cells a bordered ratatui block draws.
//!
//! The walk over the visible panes of a layout area keeps slot order, finds
//! each snapshot by pane id, and leaves out a hidden slot, a slot with no
//! content rect and a slot with no snapshot.
//!
//! A pane that waits for a person draws its border and its collapsed stack
//! header in the attention style over focus and hover, and a change of a
//! waiting mark repaints the whole frame.

use koshi_test_support::fixtures::build_floating_pane_id;

use std::num::NonZeroU32;

use super::*;
use koshi_core::client::ClientOrigin;

use crate::floating_chrome::compute_floating_content_rect;
use crate::notification::tests::build_test_notification_view;
use crate::notification::NotificationCenterEntries;
use std::sync::Arc;

use crate::border_glyphs::BorderGlyphSet;
use koshi_core::action::HintTier;
use koshi_core::geometry::{Point, Size};
use koshi_core::ids::{ClientId, PaneId, SessionId, TabId};
use koshi_core::key::{BindingModifierFlags, Key, KeyChord, KeySequence};
use koshi_core::mouse::MouseTracking;
use koshi_terminal::grid::state::{Cell, Grid};
use koshi_terminal::style::{Color as TermColor, Style as TermStyle};
use koshi_test_support::fixtures::build_cell_rect;
use koshi_test_support::fixtures::build_test_uuid_with_suffix;
use koshi_test_support::output_workloads::SeededSequence;
use ratatui::widgets::{Block, BorderType, Borders, Widget};

use koshi_layout::tree::LayoutNode;
use koshi_terminal::state::CursorShape;

use crate::snapshot::{
    ClientSnapshot, CommittedRegions, CursorSnapshot, CursorStyle, FloatingPaneSlot, GridView,
    ImagePlacementSnapshot, KeymapHints, LinkStatus, PaneSlot, PaneSnapshot, PeerSnapshot,
    ScrollbackMetadata, SelectionSpans, SessionSnapshot, TabMetadata, TabSnapshot, ViewerChrome,
};
use koshi_layout::mode::LayoutMode;
use koshi_layout::regions::{solve_region_rects, Edge, RegionGeometry, SolvedRegions};
use koshi_layout::solver::{solve_layout_with_mode, PaneSizing, StackHeader};

/// The slot of a floating pane at `outer_rect` whose input pane is `pane_id`,
/// with `is_pinned`: `layout_tree` solved in `layout_mode` over the rows below
/// the strip, with the default pane sizing and no gap.
pub(crate) fn build_floating_pane_slot(
    pane_id: PaneId,
    layout_tree: &LayoutNode,
    layout_mode: LayoutMode,
    outer_rect: Rect,
    is_pinned: bool,
) -> FloatingPaneSlot {
    let layout_size = Size {
        column_count: outer_rect.size.column_count,
        row_count: outer_rect.size.row_count.saturating_sub(1),
    };
    let layout_solve = solve_layout_with_mode(
        layout_tree,
        layout_mode,
        Rect::from_size_at_origin(layout_size),
        PaneSizing::default(),
    );
    FloatingPaneSlot {
        floating_pane_id: build_floating_pane_id(pane_id),
        pane_id,
        outer_rect,
        is_pinned,
        layout_area: LayoutAreaSnapshot::from_layout_solve(
            &layout_solve,
            layout_size,
            layout_mode,
            0,
        ),
    }
}

/// The slot of a floating pane at `outer_rect` that holds `pane_id` alone,
/// with `is_pinned`, tiled ([`build_floating_pane_slot`]). A `40x12` outer
/// rect gives one pane box `(0, 0)` `40x11` with content `(1, 1)` `38x9`.
pub(crate) fn build_one_pane_floating_pane_slot(
    pane_id: PaneId,
    outer_rect: Rect,
    is_pinned: bool,
) -> FloatingPaneSlot {
    build_floating_pane_slot(
        pane_id,
        &LayoutNode::Pane(pane_id),
        LayoutMode::Tiled,
        outer_rect,
        is_pinned,
    )
}

/// A stable client id for the peer of `color_index`, so a test can name the
/// same peer in an expected chip group.
pub(crate) fn build_peer_client_id(color_index: u32) -> ClientId {
    ClientId::from_uuid(build_test_uuid_with_suffix((color_index % 100) as u8))
}

/// A peer of index `color_index` whose keys reach `typed_pane_id`.
pub(crate) fn build_peer_snapshot(color_index: u32, typed_pane_id: Option<PaneId>) -> PeerSnapshot {
    PeerSnapshot {
        client_id: build_peer_client_id(color_index),
        color_index,
        label: String::new(),
        origin: ClientOrigin::Local { is_same_user: true },
        typed_pane_id,
        recent_input_pane_ids: Vec::new(),
    }
}

/// Build a snapshot from explicit pieces. `pane_layouts` are `(pane_id, outer rect, visible)`;
/// a visible pane's content rect is the outer rect inset by its one-cell border.
pub(crate) fn build_render_snapshot(
    session_name: &str,
    tab_names_and_activity: &[(&str, bool)],
    pane_layouts: &[(PaneId, Rect, bool)],
    focused_pane_id: Option<PaneId>,
    lock_mode: LockMode,
    viewport_size: Size,
) -> RenderSnapshot {
    let tab_id = TabId::new();

    let pane_slots = pane_layouts
        .iter()
        .map(|(pane_id, outer_rect, is_visible)| PaneSlot {
            pane_id: *pane_id,
            outer_rect: *outer_rect,
            content_rect: is_visible.then(|| outer_rect.compute_inner_with_border()),
            is_visible: *is_visible,
            is_suppressed: false,
        })
        .collect();

    let pane_snapshots = pane_layouts
        .iter()
        .map(|(pane_id, _, _)| PaneSnapshot {
            view_top_row_index: 0,
            pane_id: *pane_id,
            hyperlink_pane_number: None,
            hyperlinks: Vec::new(),
            pane_name: None,
            pane_folder: None,
            cursor_snapshot: CursorSnapshot {
                row_index: 0,
                column_index: 0,
                is_visible: true,
                is_blinking: false,
                shape: None,
            },
            terminal_grid_view: None,
            image_placement_snapshots: Vec::new(),
            is_reverse_video: false,
            mouse_tracking: MouseTracking::Off,
            is_alternate_scroll_enabled: false,
            is_on_alternate_screen: false,
            selection_spans: None,
            has_selection: false,
            scrollback_metadata: ScrollbackMetadata {
                retained_line_count: 0,
            },
            is_waiting: false,
            input_sequences: None,
        })
        .collect();

    let tabs_metadata = tab_names_and_activity
        .iter()
        .enumerate()
        .map(|(tab_index, (tab_name, is_active))| TabMetadata {
            tab_id: TabId::new(),
            tab_name: (*tab_name).to_string(),
            tab_index,
            is_active: *is_active,
            has_waiting_pane: false,
            pane_name: Some((*tab_name).to_string()),
            pane_folder: None,
        })
        .collect();

    RenderSnapshot {
        session_snapshot: SessionSnapshot {
            session_id: SessionId::new(),
            session_name: session_name.to_string(),
            active_tab_snapshot: TabSnapshot {
                tab_id,
                tab_name: "active".to_string(),
                layout_area: LayoutAreaSnapshot {
                    solved_size: viewport_size,
                    pane_slots,
                    stack_headers: Vec::new(),
                    layout_mode: LayoutMode::Tiled,
                    is_every_pane_suppressed: false,
                    gap_cell_count: 0,
                },
                last_pane_placement: None,
            },
            tabs_metadata,
            floating_pane_slots: Vec::new(),
            floating_panes: Vec::new(),
            peers: Vec::new(),
            waiting_pane_count: 0,
        },
        pane_snapshots,
        client_snapshot: ClientSnapshot {
            client_id: ClientId::new(),
            color_index: 0,
            label: String::new(),
            viewport_size,
            active_tab_id: tab_id,
            focused_pane_id,
            active_tab_focused_pane_id: focused_pane_id,
            lock_mode,
            last_settled_lock_command_id: None,
            last_applied_floating_pane_move_command_id: None,
            is_mouse_selection_enabled: false,
            typed_pane_id: None,
            last_applied_placement_command_id: None,
            input_pane_moved_by_others_count: 0,
            dropped_input_request_count: 0,
            last_taken_request_id: 0,
            input_refusal_count: 0,
        },
        placement_preview: None,
    }
}

/// The compiled-in region solve for a viewport-sized test area.
pub(crate) fn build_core_regions(column_count: u16, row_count: u16) -> CommittedRegions {
    CommittedRegions::build_core(
        Size {
            column_count,
            row_count,
        },
        0,
    )
}

/// The whole-viewport geometry: the top row as the first region, the bottom
/// row as the second, and the whole `column_count x row_count` viewport as the
/// pane rectangle. A one-row viewport gets an empty second region.
fn build_whole_viewport_regions(column_count: u16, row_count: u16) -> CommittedRegions {
    let viewport_size = Size {
        column_count,
        row_count,
    };
    let top_region = Rect::from_origin_and_size(
        Point { column: 0, row: 0 },
        Size {
            column_count,
            row_count: row_count.min(1),
        },
    );
    let bottom_region = if row_count >= 2 {
        Rect::from_origin_and_size(
            Point {
                column: 0,
                row: row_count - 1,
            },
            Size {
                column_count,
                row_count: 1,
            },
        )
    } else {
        Rect::build_empty_at_origin()
    };
    CommittedRegions::from_solved_regions(
        viewport_size,
        SolvedRegions {
            region_rects: vec![top_region, bottom_region],
            pane_rect: Rect::from_size_at_origin(viewport_size),
        },
        0,
    )
}

/// Paint `render_snapshot` into a fresh buffer the size of
/// `committed_regions`' viewport, in `theme`'s colors, with `keymap_hints` in
/// the hint row and `viewer_chrome` as the viewer's own state. No key
/// sequence is open, images draw as placeholders, and no placement preview
/// shows.
pub(crate) fn render_frame_to_buffer(
    render_snapshot: &RenderSnapshot,
    committed_regions: &CommittedRegions,
    theme: &Theme,
    keymap_hints: &KeymapHints,
    viewer_chrome: ViewerChrome,
) -> Buffer {
    let viewport_area = RatatuiRect {
        x: 0,
        y: 0,
        width: committed_regions.viewport_size.column_count,
        height: committed_regions.viewport_size.row_count,
    };
    let mut render_buffer = Buffer::empty(viewport_area);
    render_frame(
        &build_frame_geometry(
            render_snapshot,
            committed_regions,
            &viewer_chrome,
            viewport_area,
            theme,
            keymap_hints,
        ),
        None,
        ImageRenderMode::Placeholder,
        &[],
        None,
        None,
        build_test_notification_view(&NotificationCenterEntries::default()),
        None,
        None,
        DrawnRows::Every,
        &mut render_buffer,
    );
    render_buffer
}

/// Paint `render_snapshot` into a fresh `column_count x row_count` buffer over
/// the whole-viewport regions, in the default theme, with no hints and the
/// default viewer chrome.
fn render_test_snapshot(
    render_snapshot: &RenderSnapshot,
    column_count: u16,
    row_count: u16,
) -> Buffer {
    render_snapshot_with_viewer_chrome(
        render_snapshot,
        ViewerChrome::default(),
        column_count,
        row_count,
    )
}

/// Paint `render_snapshot` into a fresh `column_count x row_count` buffer over
/// the whole-viewport regions, in the default theme, with no hints and
/// `viewer_chrome` as the viewer's own state.
fn render_snapshot_with_viewer_chrome(
    render_snapshot: &RenderSnapshot,
    viewer_chrome: ViewerChrome,
    column_count: u16,
    row_count: u16,
) -> Buffer {
    render_frame_to_buffer(
        render_snapshot,
        &build_whole_viewport_regions(column_count, row_count),
        &Theme::default(),
        &KeymapHints::default(),
        viewer_chrome,
    )
}

/// Paint `render_snapshot` over the whole-viewport regions of its client's
/// viewport into a fresh buffer of `buffer_area`, with `viewer_chrome` and the
/// placement preview `placement_presentation` aimed at `placement_target`.
fn render_placement_preview(
    render_snapshot: &RenderSnapshot,
    placement_presentation: &PanePlacementPresentation,
    placement_target: Option<&TiledPlacementTarget>,
    viewer_chrome: ViewerChrome,
    buffer_area: RatatuiRect,
) -> Buffer {
    let viewport_area = build_viewport_area(render_snapshot);
    let mut render_buffer = Buffer::empty(buffer_area);
    render_frame(
        &build_frame_geometry(
            render_snapshot,
            &build_whole_viewport_regions(viewport_area.width, viewport_area.height),
            &viewer_chrome,
            viewport_area,
            &Theme::default(),
            &KeymapHints::default(),
        ),
        None,
        ImageRenderMode::Placeholder,
        &[],
        Some(placement_presentation),
        placement_target,
        build_test_notification_view(&NotificationCenterEntries::default()),
        None,
        None,
        DrawnRows::Every,
        &mut render_buffer,
    );
    render_buffer
}

/// A placement message showing `full_text` when there is room and
/// `compact_text` in a narrow area, with no second line.
fn build_placement_message(
    full_text: &str,
    compact_text: &'static str,
) -> crate::snapshot::PanePlacementMessage {
    crate::snapshot::PanePlacementMessage {
        full_text: full_text.to_string(),
        compact_text,
        detail_text: None,
    }
}

/// The symbols of `row_index` from `column_range`, joined.
pub(crate) fn format_rendered_cells(
    render_buffer: &Buffer,
    row_index: u16,
    column_range: std::ops::Range<u16>,
) -> String {
    column_range
        .map(|column_index| render_buffer[(column_index, row_index)].symbol())
        .collect()
}

/// One `Ctrl + l` → `Lock` hint, the row the statusline draws when it has one.
fn build_lock_hint_keymap() -> KeymapHints {
    KeymapHints {
        hint_bindings: Arc::new(vec![crate::snapshot::HintBinding {
            key_sequence: KeySequence::from(KeyChord::from_parts(
                BindingModifierFlags::CTRL,
                Key::Char('l'),
            )),
            action_reference: koshi_core::action::ActionReference::from_core_action_name("lock")
                .expect("valid core action name"),
            action_label: "Lock".to_string(),
            hint_tier: HintTier::Essential,
            is_user_authored: false,
            is_pinned: false,
            is_shown_in_hint_bar: true,
        }]),
        ..KeymapHints::default()
    }
}

#[test]
fn committed_core_regions_keep_the_default_frame_byte_identical() {
    let pane_id = PaneId::new();
    let viewport_size = Size {
        column_count: 80,
        row_count: 24,
    };
    let mut render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[(pane_id, build_cell_rect(0, 0, 80, 22), true)],
        Some(pane_id),
        LockMode::Normal,
        viewport_size,
    );
    render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .solved_size = Size {
        column_count: 80,
        row_count: 22,
    };

    let committed_regions = build_core_regions(viewport_size.column_count, viewport_size.row_count);
    assert_eq!(
        render_test_snapshot(&render_snapshot, 80, 24),
        render_frame_to_buffer(
            &render_snapshot,
            &committed_regions,
            &Theme::default(),
            &KeymapHints::default(),
            ViewerChrome::default(),
        )
    );
}

#[test]
fn committed_regions_keep_panes_and_cursor_inside_a_side_region() {
    let pane_id = PaneId::new();
    let viewport_size = Size {
        column_count: 120,
        row_count: 40,
    };
    let tab_size = Size {
        column_count: 100,
        row_count: 38,
    };
    let mut render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[(
            pane_id,
            build_cell_rect(0, 0, tab_size.column_count, tab_size.row_count),
            true,
        )],
        Some(pane_id),
        LockMode::Normal,
        viewport_size,
    );
    render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .solved_size = tab_size;
    render_snapshot.pane_snapshots[0].terminal_grid_view = Some(GridView::from_grid(
        &Grid::build_blank(36, 98, TermStyle::default()),
        0,
    ));
    let committed_regions = CommittedRegions::from_solved_regions(
        viewport_size,
        solve_region_rects(
            viewport_size,
            &[
                RegionGeometry {
                    edge: Edge::Top,
                    extent_cell_count: 1,
                },
                RegionGeometry {
                    edge: Edge::Bottom,
                    extent_cell_count: 1,
                },
                RegionGeometry {
                    edge: Edge::Left,
                    extent_cell_count: 20,
                },
            ],
        ),
        3,
    );

    let render_buffer = render_frame_to_buffer(
        &render_snapshot,
        &committed_regions,
        &Theme::default(),
        &KeymapHints::default(),
        ViewerChrome::default(),
    );
    assert_eq!(render_buffer[(20, 1)].symbol(), "╭");
    assert_eq!(render_buffer[(10, 1)].symbol(), " ");
    assert_eq!(
        get_cursor_position(&build_frame_geometry(
            &render_snapshot,
            &committed_regions,
            &ViewerChrome::default(),
            build_viewport_area(&render_snapshot),
            &Theme::default(),
            &KeymapHints::default()
        )),
        Some(Position::new(21, 2))
    );
}

#[test]
fn one_region_solution_paints_no_statusline() {
    // The statusline draws in the solve's second region. A solve that names only
    // the tabline leaves the bottom row to the pane area, and the hints the
    // caller passes are drawn nowhere.
    let pane_id = PaneId::new();
    let column_count = 39;
    let render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[(pane_id, build_cell_rect(0, 0, column_count, 6), true)],
        Some(pane_id),
        LockMode::Normal,
        Size {
            column_count,
            row_count: 8,
        },
    );
    let committed_regions = CommittedRegions::from_solved_regions(
        Size {
            column_count,
            row_count: 8,
        },
        SolvedRegions {
            region_rects: vec![Rect::from_origin_and_size(
                Point { column: 0, row: 0 },
                Size {
                    column_count,
                    row_count: 1,
                },
            )],
            pane_rect: Rect::from_origin_and_size(
                Point { column: 0, row: 1 },
                Size {
                    column_count,
                    row_count: 7,
                },
            ),
        },
        0,
    );
    let render_buffer = render_frame_to_buffer(
        &render_snapshot,
        &committed_regions,
        &Theme::default(),
        &build_lock_hint_keymap(),
        ViewerChrome::default(),
    );

    assert_eq!(
        format_rendered_row_text(&render_buffer, 0),
        format_session_shell_tabline(column_count)
    );
    // Rows 1..=6 are the pane box, shifted into the pane rectangle, and row 7
    // is the bottom of the pane area: every row is blank of the `Lock` hint.
    assert_eq!(
        format_rendered_row_text(&render_buffer, 1),
        format!("╭{}╮", "─".repeat(usize::from(column_count - 2)))
    );
    for row_index in 2..=5 {
        assert_eq!(
            format_rendered_row_text(&render_buffer, row_index),
            format!("│{}│", " ".repeat(usize::from(column_count - 2))),
            "row {row_index}"
        );
    }
    assert_eq!(
        format_rendered_row_text(&render_buffer, 6),
        format!("╰{}╯", "─".repeat(usize::from(column_count - 2)))
    );
    assert_eq!(
        format_rendered_row_text(&render_buffer, 7),
        " ".repeat(usize::from(column_count))
    );
}

#[test]
fn an_empty_region_solution_paints_neither_chrome_row() {
    // No regions at all: the pane rectangle is the whole viewport, and both the
    // tabline and the statusline are skipped.
    let pane_id = PaneId::new();
    let render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[(pane_id, build_cell_rect(0, 1, 40, 6), true)],
        Some(pane_id),
        LockMode::Normal,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    let committed_regions = CommittedRegions::from_solved_regions(
        Size {
            column_count: 40,
            row_count: 8,
        },
        SolvedRegions {
            region_rects: Vec::new(),
            pane_rect: Rect::from_size_at_origin(Size {
                column_count: 40,
                row_count: 8,
            }),
        },
        0,
    );
    let render_buffer = render_frame_to_buffer(
        &render_snapshot,
        &committed_regions,
        &Theme::default(),
        &build_lock_hint_keymap(),
        ViewerChrome::default(),
    );

    assert_eq!(format_rendered_row_text(&render_buffer, 0), " ".repeat(40));
    assert_eq!(format_rendered_row_text(&render_buffer, 7), " ".repeat(40));
    // The pane box still draws, in the whole-viewport pane rectangle.
    assert_eq!(render_buffer[(0, 1)].symbol(), "╭");
    assert_eq!(render_buffer[(39, 6)].symbol(), "╯");
}

#[test]
fn a_solve_that_leaves_no_pane_rectangle_letterboxes_everything_but_the_chrome() {
    // A solve can hand the regions the whole viewport and leave a zero-size
    // pane rectangle. The panes still draw where the layout put them, then the
    // letterbox fills the whole frame around a zero-size content rect, and the
    // two chrome rows paint their own bar background over it.
    let pane_id = PaneId::new();
    let render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[(pane_id, build_cell_rect(0, 1, 40, 6), true)],
        Some(pane_id),
        LockMode::Normal,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    let committed_regions = CommittedRegions::from_solved_regions(
        Size {
            column_count: 40,
            row_count: 8,
        },
        SolvedRegions {
            region_rects: vec![
                Rect::from_origin_and_size(
                    Point { column: 0, row: 0 },
                    Size {
                        column_count: 40,
                        row_count: 1,
                    },
                ),
                Rect::from_origin_and_size(
                    Point { column: 0, row: 7 },
                    Size {
                        column_count: 40,
                        row_count: 1,
                    },
                ),
            ],
            pane_rect: Rect::build_empty_at_origin(),
        },
        0,
    );
    let render_buffer = render_frame_to_buffer(
        &render_snapshot,
        &committed_regions,
        &Theme::default(),
        &KeymapHints::default(),
        ViewerChrome::default(),
    );

    // The pane box is drawn, and its cells wear the letterbox background.
    assert_eq!(render_buffer[(0, 1)].symbol(), "╭");
    assert_eq!(render_buffer[(0, 1)].bg, Theme::default().letterbox_color);
    assert_eq!(
        format_rendered_row_text(&render_buffer, 2),
        format!("│{}│", " ".repeat(38)),
        "a pane box row"
    );
    // Both chrome rows paint over the fill with the bar background.
    assert_eq!(render_buffer[(0, 0)].bg, Color::Rgb(0x00, 0x00, 0x00));
    assert_eq!(render_buffer[(0, 7)].bg, Color::Rgb(0x00, 0x00, 0x00));
}

/// The client's viewport as an origin-`(0, 0)` render area: the
/// `viewport_area` [`build_frame_geometry`] takes.
pub(crate) fn build_viewport_area(render_snapshot: &RenderSnapshot) -> RatatuiRect {
    RatatuiRect {
        x: 0,
        y: 0,
        width: render_snapshot.client_snapshot.viewport_size.column_count,
        height: render_snapshot.client_snapshot.viewport_size.row_count,
    }
}

/// The cursor cell [`get_cursor_position`] reports for `render_snapshot` over
/// the whole-viewport regions, in the client's own viewport.
fn get_whole_viewport_cursor_position(render_snapshot: &RenderSnapshot) -> Option<Position> {
    let viewport_area = build_viewport_area(render_snapshot);
    let committed_regions = build_whole_viewport_regions(viewport_area.width, viewport_area.height);
    get_cursor_position(&build_frame_geometry(
        render_snapshot,
        &committed_regions,
        &ViewerChrome::default(),
        viewport_area,
        &Theme::default(),
        &KeymapHints::default(),
    ))
}

/// The visible text of a render buffer row.
fn format_rendered_row_text(render_buffer: &Buffer, row_index: u16) -> String {
    (0..render_buffer.area().width)
        .map(|column_index| {
            render_buffer[(column_index, row_index)]
                .symbol()
                .to_string()
        })
        .collect()
}

#[test]
fn renders_tabline_pane_border_and_reserved_hint_bar() {
    let pane_id = PaneId::new();
    let column_count = 40;
    let render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[(pane_id, build_cell_rect(0, 1, column_count, 6), true)],
        Some(pane_id),
        LockMode::Normal,
        Size {
            column_count,
            row_count: 8,
        },
    );
    let render_buffer = render_test_snapshot(&render_snapshot, column_count, 8);

    // Tabline (row 0): the session block ` sess `, one gap cell, the tab
    // ` 1 shell `, blanks, then the two buttons.
    assert_eq!(
        format_rendered_row_text(&render_buffer, 0),
        format_session_shell_tabline(column_count)
    );

    // Pane border box on rows 1..=6, spanning the full width.
    assert_eq!(render_buffer[(0, 1)].symbol(), "╭");
    assert_eq!(render_buffer[(column_count - 1, 1)].symbol(), "╮");
    assert_eq!(render_buffer[(0, 6)].symbol(), "╰");
    assert_eq!(render_buffer[(column_count - 1, 6)].symbol(), "╯");
    assert_eq!(render_buffer[(1, 1)].symbol(), "─");
    assert_eq!(render_buffer[(0, 2)].symbol(), "│");

    // Bottom row (row 7): the statusline row is koshi-owned chrome. This
    // snapshot carries no hint data: the row holds the button `[?]` in its
    // last three cells and spaces before it.
    assert_eq!(
        format_rendered_row_text(&render_buffer, 7),
        format!("{}[?]", " ".repeat(column_count as usize - 3))
    );
}

#[test]
fn hint_bar_paints_the_bottom_row_from_the_hints_it_is_given() {
    let pane_id = PaneId::new();
    let render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[(pane_id, build_cell_rect(0, 1, 40, 6), true)],
        Some(pane_id),
        LockMode::Normal,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    let render_buffer = render_frame_to_buffer(
        &render_snapshot,
        &build_whole_viewport_regions(40, 8),
        &Theme::default(),
        &build_lock_hint_keymap(),
        ViewerChrome::default(),
    );

    // Hint row is outside pane area: border bottom remains intact above it.
    assert_eq!(
        format_rendered_row_text(&render_buffer, 7),
        format!(" Ctrl +  l Lock{}[?]", " ".repeat(22))
    );
    assert_eq!(render_buffer[(0, 6)].symbol(), "╰");
    assert_eq!(render_buffer[(39, 6)].symbol(), "╯");
}

#[test]
fn two_rows_is_enough_for_both_chrome_rows() {
    let column_count = 39;
    let render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[],
        None,
        LockMode::Normal,
        Size {
            column_count,
            row_count: 2,
        },
    );
    let render_buffer = render_frame_to_buffer(
        &render_snapshot,
        &build_whole_viewport_regions(column_count, 2),
        &Theme::default(),
        &build_lock_hint_keymap(),
        ViewerChrome::default(),
    );

    // Row 0 is the tabline, row 1 the hint row: the last height that fits both.
    assert_eq!(
        format_rendered_row_text(&render_buffer, 0),
        format_session_shell_tabline(column_count)
    );
    assert_eq!(
        format_rendered_row_text(&render_buffer, 1),
        format!(
            " Ctrl +  l Lock{}[?]",
            " ".repeat(usize::from(column_count - 18))
        )
    );
}

#[test]
fn tabline_lists_tabs_with_active_marker() {
    let pane_id = PaneId::new();
    let column_count = 60;
    let render_snapshot = build_render_snapshot(
        "sess",
        &[("code", true), ("logs", false)],
        &[(pane_id, build_cell_rect(0, 1, column_count, 6), true)],
        Some(pane_id),
        LockMode::Normal,
        Size {
            column_count,
            row_count: 8,
        },
    );
    let render_buffer = render_test_snapshot(&render_snapshot, column_count, 8);

    // The session block ` sess `, a gap, each tab with one blank cell between
    // them, blanks, and the notification and tray buttons.
    assert_eq!(
        format_rendered_row_text(&render_buffer, 0),
        format!(
            " sess   1 code   2 logs {} ●  ⧉ ",
            " ".repeat(usize::from(column_count) - 30)
        )
    );

    // Where each tab landed, read from the same solve the paint used.
    let visible_tab_spans = solve_tabline_layout(
        render_snapshot
            .build_frame_layout(ViewerChrome::default())
            .get_tabline_inputs(),
        RatatuiRect {
            x: 0,
            y: 0,
            width: column_count,
            height: 1,
        },
    )
    .visible_tab_spans;
    let (active_tab_column, inactive_tab_column) = (
        visible_tab_spans[0].start_column + 1,
        visible_tab_spans[1].start_column + 1,
    );

    // The active tab is a filled block: the accent fill and its text color
    // under reverse video. A tab that is not active is quiet text on the bar.
    let active_tab_cell = &render_buffer[(active_tab_column, 0)];
    assert_eq!(active_tab_cell.fg, Color::Rgb(0xd0, 0xa5, 0xff));
    assert_eq!(active_tab_cell.bg, Color::Rgb(0x12, 0x09, 0x1f));
    assert_eq!(
        active_tab_cell.modifier,
        Modifier::BOLD | Modifier::REVERSED
    );
    let inactive_tab_cell = &render_buffer[(inactive_tab_column, 0)];
    assert_eq!(inactive_tab_cell.fg, Color::Rgb(0x76, 0x76, 0x76));
    assert_eq!(inactive_tab_cell.bg, Color::Rgb(0x00, 0x00, 0x00));
    assert_eq!(inactive_tab_cell.modifier, Modifier::empty());
}

#[test]
fn tabline_scrolls_overflowing_tabs_behind_a_right_arrow() {
    let pane_id = PaneId::new();
    let column_count = 30;
    let render_snapshot = build_render_snapshot(
        "sess",
        &[
            ("alpha", true),
            ("bravo", false),
            ("charlie", false),
            ("delta", false),
            ("echo", false),
        ],
        &[(pane_id, build_cell_rect(0, 1, column_count, 6), true)],
        Some(pane_id),
        LockMode::Normal,
        Size {
            column_count,
            row_count: 8,
        },
    );
    let render_buffer = render_test_snapshot(&render_snapshot, column_count, 8);

    // The session block always renders whole. The active tab
    // (alpha, index 0) fits from the left, so the window starts there and the
    // four tabs hidden off the right sit behind a `▶` scroll arrow, before the
    // notification and tray buttons. The blank cell where a `◀` would sit
    // stays blank: nothing is hidden to the left.
    assert_eq!(
        format_rendered_row_text(&render_buffer, 0),
        " sess    1 alpha       ▶ ●  ⧉ "
    );
}

/// The whole tabline row a session named `sess` with the single active tab
/// `shell` paints into a `column_count`-wide row, with no mode on.
///
/// `column_count` is at least `22`.
fn format_session_shell_tabline(column_count: u16) -> String {
    format_session_shell_tabline_with_mode_tag(column_count, "")
}

/// The whole tabline row a session named `sess` with the single active tab
/// `shell` paints into a `column_count`-wide row: the ` sess ` block, one gap
/// cell, the tab ` 1 shell `, blank cells, the notification button ` ● ` and
/// the tray button ` ⧉ `, then `mode_tag_text` right-aligned on the last cells.
///
/// `mode_tag_text` is the mode block with its own padding spaces, such as
/// ` LOCK `, or empty with no mode on. `column_count` leaves room for all of
/// it.
fn format_session_shell_tabline_with_mode_tag(column_count: u16, mode_tag_text: &str) -> String {
    let leading_text = " sess   1 shell ";
    let trailing_text = format!(" ●  ⧉ {mode_tag_text}");
    let blank_cell_count =
        usize::from(column_count) - leading_text.chars().count() - trailing_text.chars().count();
    format!(
        "{leading_text}{}{trailing_text}",
        " ".repeat(blank_cell_count)
    )
}

/// A session `s` with eight tabs `t0` to `t7`, `t5` active, in a viewport
/// `21` cells wide and 8 rows tall.
fn build_eight_tab_render_snapshot() -> RenderSnapshot {
    let pane_id = PaneId::new();
    let column_count = 21;
    build_render_snapshot(
        "s",
        &[
            ("t0", false),
            ("t1", false),
            ("t2", false),
            ("t3", false),
            ("t4", false),
            ("t5", true),
            ("t6", false),
            ("t7", false),
        ],
        &[(pane_id, build_cell_rect(0, 1, column_count, 6), true)],
        Some(pane_id),
        LockMode::Normal,
        Size {
            column_count,
            row_count: 8,
        },
    )
}

/// Overflowing tabs, offset unset: the window scrolls to reveal the active tab
/// even when it lands deep in the tail, and both sides show a scroll arrow.
#[test]
fn tabline_follows_focus_into_the_overflow() {
    let render_snapshot = build_eight_tab_render_snapshot();
    let tabline_text = format_rendered_row_text(&render_test_snapshot(&render_snapshot, 21, 8), 0);

    // Only the active tab `t5` fits, as tab six: `t0`..`t4` sit behind the `◀`
    // arrow and `t6`, `t7` behind the `▶` one.
    assert_eq!(tabline_text, " s  ◀ 6 t5    ▶ ●  ⧉ ");
}

/// A peek offset windows the strip from that index, not the active tab: the
/// active tab may stay hidden while peeking, and a left offset of 0 shows no
/// left arrow.
#[test]
fn tabline_peek_offset_ignores_the_active_tab() {
    let render_snapshot = build_eight_tab_render_snapshot();
    let peeking_viewer_chrome = ViewerChrome {
        tabline_offset: Some(0),
        ..ViewerChrome::default()
    };
    let tabline_text = format_rendered_row_text(
        &render_snapshot_with_viewer_chrome(&render_snapshot, peeking_viewer_chrome, 21, 8),
        0,
    );

    // The strip windows from index 0: only `t0` shows and the active `t5`
    // stays hidden behind the `▶` arrow. The `◀` cell stays blank: nothing is
    // hidden to the left of index 0.
    assert_eq!(tabline_text, " s    1 t0    ▶ ●  ⧉ ");
}

#[test]
fn mode_tag_reflects_lock_mode() {
    let pane_id = PaneId::new();
    let column_count = 39;
    let build_snapshot_for_lock_mode = |lock_mode| {
        build_render_snapshot(
            "sess",
            &[("shell", true)],
            &[(pane_id, build_cell_rect(0, 1, column_count, 6), true)],
            Some(pane_id),
            lock_mode,
            Size {
                column_count,
                row_count: 8,
            },
        )
    };

    let normal_mode_render_buffer = render_test_snapshot(
        &build_snapshot_for_lock_mode(LockMode::Normal),
        column_count,
        8,
    );
    assert_eq!(
        format_rendered_row_text(&normal_mode_render_buffer, 0),
        format_session_shell_tabline_with_mode_tag(column_count, "")
    );

    // A locked client draws the lock mode tag on the last six cells.
    let locked_mode_render_buffer = render_test_snapshot(
        &build_snapshot_for_lock_mode(LockMode::Locked),
        column_count,
        8,
    );
    assert_eq!(
        format_rendered_row_text(&locked_mode_render_buffer, 0),
        format_session_shell_tabline_with_mode_tag(column_count, " LOCK ")
    );
}

#[test]
fn a_reconnecting_viewer_puts_the_dial_tag_in_the_tabline() {
    // The mode block is right-aligned and takes the room it needs. The
    // reconnecting mode tag is 37 cells wide: on a row of 52
    // cells, it leaves room for the notification and tray buttons and
    // none for the tab ribbon.
    let pane_id = PaneId::new();
    let column_count = 52;
    let render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[(pane_id, build_cell_rect(0, 1, column_count, 6), true)],
        Some(pane_id),
        LockMode::Normal,
        Size {
            column_count,
            row_count: 8,
        },
    );
    let reconnecting_viewer_chrome = ViewerChrome {
        link_status: LinkStatus::Redialing(Reconnecting {
            attempt: 3,
            retry_in_seconds: Some(8),
        }),
        ..ViewerChrome::default()
    };
    let render_buffer = render_snapshot_with_viewer_chrome(
        &render_snapshot,
        reconnecting_viewer_chrome,
        column_count,
        8,
    );

    assert_eq!(
        format_rendered_row_text(&render_buffer, 0),
        " sess   ●  ⧉  RECONNECTING (attempt 3, retry in 8s) "
    );
}

#[test]
fn a_viewer_whose_dial_runs_puts_the_dialing_tag_in_the_tabline() {
    // `RECONNECTING (attempt 3, dialing)` is 33 cells wide: on a row of 48
    // cells, it leaves room for the notification and
    // tray buttons and none for the tab ribbon.
    let pane_id = PaneId::new();
    let column_count = 48;
    let render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[(pane_id, build_cell_rect(0, 1, column_count, 6), true)],
        Some(pane_id),
        LockMode::Normal,
        Size {
            column_count,
            row_count: 8,
        },
    );
    let dialing_viewer_chrome = ViewerChrome {
        link_status: LinkStatus::Redialing(Reconnecting {
            attempt: 3,
            retry_in_seconds: None,
        }),
        ..ViewerChrome::default()
    };
    let render_buffer = render_snapshot_with_viewer_chrome(
        &render_snapshot,
        dialing_viewer_chrome,
        column_count,
        8,
    );

    assert_eq!(
        format_rendered_row_text(&render_buffer, 0),
        " sess   ●  ⧉  RECONNECTING (attempt 3, dialing) "
    );
}

#[test]
fn focused_pane_border_is_highlighted() {
    let focused_pane_id = PaneId::new();
    let unfocused_pane_id = PaneId::new();
    let render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[
            (focused_pane_id, build_cell_rect(0, 1, 20, 6), true),
            (unfocused_pane_id, build_cell_rect(20, 1, 20, 6), true),
        ],
        Some(focused_pane_id),
        LockMode::Normal,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);

    // Focused pane: the theme's focus color, bold border corner.
    assert_eq!(render_buffer[(0, 1)].fg, Color::Rgb(0x00, 0xaf, 0xd7));
    assert_eq!(render_buffer[(0, 1)].modifier, Modifier::BOLD);
    // Unfocused pane: dim border corner, no modifier at all.
    assert_eq!(render_buffer[(20, 1)].fg, Color::Rgb(0x58, 0x58, 0x58));
    assert_eq!(render_buffer[(20, 1)].modifier, Modifier::empty());
}

#[test]
fn placement_preview_distinguishes_pane_roles_and_keeps_content_visible() {
    let source_pane_id = PaneId::new();
    let target_pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "session",
        &[("work", true)],
        &[
            (source_pane_id, build_cell_rect(0, 1, 40, 6), true),
            (target_pane_id, build_cell_rect(40, 1, 40, 6), true),
        ],
        Some(target_pane_id),
        LockMode::Normal,
        Size {
            column_count: 80,
            row_count: 8,
        },
    );
    let mut source_grid = Grid::build_blank(4, 38, TermStyle::default());
    *source_grid.get_cell_mut(0, 0).unwrap() = Cell::from_character('S', 1, TermStyle::default());
    render_snapshot.pane_snapshots[0].terminal_grid_view =
        Some(GridView::from_grid(&source_grid, 0));
    let mut target_grid = Grid::build_blank(4, 38, TermStyle::default());
    *target_grid.get_cell_mut(0, 0).unwrap() = Cell::from_character('T', 1, TermStyle::default());
    render_snapshot.pane_snapshots[1].terminal_grid_view =
        Some(GridView::from_grid(&target_grid, 0));
    let placement_target = TiledPlacementTarget::Split {
        destination_tab_id: render_snapshot.client_snapshot.active_tab_id,
        anchor: PanePlacementAnchor::Pane(target_pane_id),
        direction: koshi_core::geometry::Direction::Down,
    };
    let viewer_chrome = ViewerChrome {
        hovered_pane_id: Some(target_pane_id),
        is_pane_placement_visible: true,
        placement_source_pane_id: Some(source_pane_id),
        ..ViewerChrome::default()
    };
    let theme = Theme::default();
    let placement_presentation = PanePlacementPresentation {
        source_pane_id,
        target_pane_ids: vec![target_pane_id],
        source_message: build_placement_message("Moving pane will insert below", "Moving pane"),
        target_message: Some(build_placement_message(
            "Other pane will make room below",
            "Other pane",
        )),
    };

    let render_buffer = render_placement_preview(
        &render_snapshot,
        &placement_presentation,
        Some(&placement_target),
        viewer_chrome,
        RatatuiRect::new(0, 0, 80, 8),
    );

    assert_eq!(render_buffer[(0, 1)].fg, theme.focused_border_color);
    assert_eq!(render_buffer[(40, 1)].fg, theme.hover_border_color);
    assert_eq!(render_buffer[(1, 2)].symbol(), "S");
    assert_eq!(render_buffer[(41, 2)].symbol(), "T");
    assert_eq!(render_buffer[(1, 2)].fg, theme.unfocused_border_color);
    assert_eq!(render_buffer[(41, 2)].fg, theme.unfocused_border_color);
    assert_eq!(render_buffer[(1, 2)].bg, Color::Rgb(0, 42, 51));
    assert_eq!(render_buffer[(41, 2)].bg, Color::Rgb(22, 12, 33));
    assert_eq!(render_buffer[(27, 4)].bg, Color::Rgb(0, 42, 51));
    assert_eq!(render_buffer[(54, 4)].bg, Color::Rgb(22, 12, 33));
    assert_eq!(render_buffer[(8, 4)].fg, theme.focused_border_color);
    assert_eq!(render_buffer[(54, 4)].fg, theme.hover_border_color);
    assert_eq!(
        format_rendered_cells(&render_buffer, 4, 5..34),
        "Moving pane will insert below"
    );
    assert_eq!(
        format_rendered_cells(&render_buffer, 4, 44..75),
        "Other pane will make room below"
    );
}

#[test]
fn whole_tab_insertion_keeps_destination_message_out_of_moving_pane() {
    let left_pane_id = PaneId::new();
    let source_pane_id = PaneId::new();
    let right_pane_id = PaneId::new();
    let render_snapshot = build_render_snapshot(
        "session",
        &[("work", true)],
        &[
            (left_pane_id, build_cell_rect(0, 1, 20, 6), true),
            (source_pane_id, build_cell_rect(20, 1, 20, 6), true),
            (right_pane_id, build_cell_rect(40, 1, 20, 6), true),
        ],
        Some(source_pane_id),
        LockMode::Normal,
        Size {
            column_count: 60,
            row_count: 8,
        },
    );
    let placement_target = TiledPlacementTarget::Split {
        destination_tab_id: render_snapshot.client_snapshot.active_tab_id,
        anchor: PanePlacementAnchor::Tab,
        direction: koshi_core::geometry::Direction::Right,
    };
    let placement_presentation = PanePlacementPresentation {
        source_pane_id,
        target_pane_ids: vec![left_pane_id, right_pane_id],
        source_message: build_placement_message("Moving pane", "Moving pane"),
        target_message: Some(build_placement_message(
            "Other panes will make room right",
            "Other panes",
        )),
    };
    let render_buffer = render_placement_preview(
        &render_snapshot,
        &placement_presentation,
        Some(&placement_target),
        ViewerChrome::default(),
        RatatuiRect::new(0, 0, 60, 8),
    );

    assert_eq!(
        format_rendered_cells(&render_buffer, 4, 21..39),
        "   Moving pane    "
    );
    assert_eq!(
        format_rendered_cells(&render_buffer, 4, 4..15),
        "Other panes"
    );
}

#[test]
fn clipped_placement_preview_uses_a_destination_pane_inside_the_buffer() {
    let left_pane_id = PaneId::new();
    let source_pane_id = PaneId::new();
    let right_pane_id = PaneId::new();
    let render_snapshot = build_render_snapshot(
        "session",
        &[("work", true)],
        &[
            (left_pane_id, build_cell_rect(0, 1, 15, 6), true),
            (source_pane_id, build_cell_rect(15, 1, 20, 6), true),
            (right_pane_id, build_cell_rect(35, 1, 25, 6), true),
        ],
        Some(source_pane_id),
        LockMode::Normal,
        Size {
            column_count: 60,
            row_count: 8,
        },
    );
    let placement_presentation = PanePlacementPresentation {
        source_pane_id,
        target_pane_ids: vec![left_pane_id, right_pane_id],
        source_message: build_placement_message("Moving pane", "Moving pane"),
        target_message: Some(build_placement_message(
            "Other panes will make room right",
            "Other panes",
        )),
    };
    let render_buffer = render_placement_preview(
        &render_snapshot,
        &placement_presentation,
        None,
        ViewerChrome::default(),
        RatatuiRect::new(0, 0, 35, 8),
    );

    assert_eq!(
        format_rendered_cells(&render_buffer, 4, 2..13),
        "Other panes"
    );
}

#[test]
fn overlapping_swap_preview_keeps_moving_pane_role_and_message_legible() {
    let source_pane_id = PaneId::new();
    let target_pane_id = PaneId::new();
    let viewport_area = RatatuiRect::new(0, 0, 80, 8);
    let render_snapshot = build_render_snapshot(
        "session",
        &[("work", true)],
        &[
            (source_pane_id, build_cell_rect(20, 1, 40, 6), true),
            (target_pane_id, build_cell_rect(20, 1, 40, 6), true),
        ],
        Some(source_pane_id),
        LockMode::Normal,
        Size {
            column_count: 80,
            row_count: 8,
        },
    );
    let placement_presentation = PanePlacementPresentation {
        source_pane_id,
        target_pane_ids: vec![target_pane_id],
        source_message: build_placement_message("Move", "Move"),
        target_message: Some(build_placement_message(
            "Other pane will move here",
            "Other pane",
        )),
    };
    let render_buffer = render_placement_preview(
        &render_snapshot,
        &placement_presentation,
        None,
        ViewerChrome::default(),
        viewport_area,
    );

    assert_eq!(
        format_rendered_cells(&render_buffer, 4, 21..59),
        format!("{}Move{}", " ".repeat(17), " ".repeat(17))
    );
    assert_eq!(render_buffer[(25, 2)].bg, Color::Rgb(0, 42, 51));
    assert_eq!(
        render_buffer[(20, 1)].fg,
        Theme::default().focused_border_color
    );
}

#[test]
fn partially_overlapping_swap_keeps_both_role_messages_visible() {
    let source_pane_id = PaneId::new();
    let target_pane_id = PaneId::new();
    let viewport_area = RatatuiRect::new(0, 0, 80, 8);
    let render_snapshot = build_render_snapshot(
        "session",
        &[("work", true)],
        &[
            (source_pane_id, build_cell_rect(10, 1, 40, 6), true),
            (target_pane_id, build_cell_rect(30, 1, 40, 6), true),
        ],
        Some(source_pane_id),
        LockMode::Normal,
        Size {
            column_count: 80,
            row_count: 8,
        },
    );
    let placement_presentation = PanePlacementPresentation {
        source_pane_id,
        target_pane_ids: vec![target_pane_id],
        source_message: build_placement_message("Moving pane", "Moving pane"),
        target_message: Some(build_placement_message(
            "Other pane will move here",
            "Other pane",
        )),
    };
    let render_buffer = render_placement_preview(
        &render_snapshot,
        &placement_presentation,
        None,
        ViewerChrome::default(),
        viewport_area,
    );

    assert_eq!(
        format_rendered_cells(&render_buffer, 4, 24..35),
        "Moving pane"
    );
    assert_eq!(
        format_rendered_cells(&render_buffer, 4, 54..64),
        "Other pane"
    );
    assert_eq!(render_buffer[(40, 2)].bg, Color::Rgb(0, 42, 51));
    assert_eq!(render_buffer[(60, 2)].bg, Color::Rgb(22, 12, 33));
}

#[test]
fn group_preview_uses_a_pane_wide_enough_for_its_role_message() {
    let narrow_target_pane_id = PaneId::new();
    let wide_target_pane_id = PaneId::new();
    let source_pane_id = PaneId::new();
    let viewport_area = RatatuiRect::new(0, 0, 40, 22);
    let render_snapshot = build_render_snapshot(
        "session",
        &[("work", true)],
        &[
            (narrow_target_pane_id, build_cell_rect(0, 1, 8, 19), true),
            (wide_target_pane_id, build_cell_rect(10, 1, 20, 6), true),
            (source_pane_id, build_cell_rect(30, 1, 10, 19), true),
        ],
        Some(source_pane_id),
        LockMode::Normal,
        Size {
            column_count: 40,
            row_count: 22,
        },
    );
    let placement_presentation = PanePlacementPresentation {
        source_pane_id,
        target_pane_ids: vec![narrow_target_pane_id, wide_target_pane_id],
        source_message: build_placement_message("Moving pane", "Moving pane"),
        target_message: Some(build_placement_message(
            "Other panes will make room",
            "Other panes",
        )),
    };
    let render_buffer = render_placement_preview(
        &render_snapshot,
        &placement_presentation,
        None,
        ViewerChrome::default(),
        viewport_area,
    );

    assert_eq!(
        format_rendered_cells(&render_buffer, 4, 14..25),
        "Other panes"
    );
}

#[test]
fn placement_preview_preserves_collapsed_source_header_title_and_position() {
    let source_pane_id = PaneId::new();
    let target_pane_id = PaneId::new();
    let viewport_area = RatatuiRect::new(0, 0, 14, 8);
    let mut render_snapshot = build_render_snapshot(
        "session",
        &[("work", true)],
        &[
            (source_pane_id, build_cell_rect(0, 1, 14, 1), false),
            (target_pane_id, build_cell_rect(0, 2, 14, 4), true),
        ],
        Some(target_pane_id),
        LockMode::Normal,
        Size {
            column_count: 14,
            row_count: 8,
        },
    );
    render_snapshot.pane_snapshots[0].pane_name = Some("logs".to_string());
    render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .stack_headers = vec![StackHeader {
        pane_id: source_pane_id,
        header_rect: build_cell_rect(0, 1, 14, 1),
        member_index: 1,
        member_count: 3,
    }];
    let placement_presentation = PanePlacementPresentation {
        source_pane_id,
        target_pane_ids: vec![target_pane_id],
        source_message: build_placement_message("Moving pane will land here", "Moving pane"),
        target_message: Some(build_placement_message(
            "Other pane will move here",
            "Other pane",
        )),
    };
    let render_buffer = render_placement_preview(
        &render_snapshot,
        &placement_presentation,
        None,
        ViewerChrome::default(),
        viewport_area,
    );

    assert_eq!(
        format_rendered_row_text(&render_buffer, 1),
        "▸ logs   [2/3]"
    );
    assert_eq!(render_buffer[(3, 1)].bg, Color::Rgb(0, 42, 51));
    assert_eq!(
        format_rendered_cells(&render_buffer, 4, 2..12),
        "Other pane"
    );
}

#[test]
fn placement_preview_preserves_collapsed_destination_header_title_and_position() {
    let source_pane_id = PaneId::new();
    let target_pane_id = PaneId::new();
    let viewport_area = RatatuiRect::new(0, 0, 14, 8);
    let mut render_snapshot = build_render_snapshot(
        "session",
        &[("work", true)],
        &[
            (source_pane_id, build_cell_rect(0, 2, 14, 4), true),
            (target_pane_id, build_cell_rect(0, 1, 14, 1), false),
        ],
        Some(source_pane_id),
        LockMode::Normal,
        Size {
            column_count: 14,
            row_count: 8,
        },
    );
    render_snapshot.pane_snapshots[1].pane_name = Some("logs".to_string());
    render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .stack_headers = vec![StackHeader {
        pane_id: target_pane_id,
        header_rect: build_cell_rect(0, 1, 14, 1),
        member_index: 1,
        member_count: 3,
    }];
    let placement_presentation = PanePlacementPresentation {
        source_pane_id,
        target_pane_ids: vec![target_pane_id],
        source_message: build_placement_message("Moving pane will land here", "Moving pane"),
        target_message: Some(build_placement_message(
            "Other pane will move here",
            "Other pane",
        )),
    };
    let render_buffer = render_placement_preview(
        &render_snapshot,
        &placement_presentation,
        None,
        ViewerChrome::default(),
        viewport_area,
    );

    assert_eq!(
        format_rendered_row_text(&render_buffer, 1),
        "▸ logs   [2/3]"
    );
    assert_eq!(render_buffer[(3, 1)].bg, Color::Rgb(22, 12, 33));
    assert_eq!(
        format_rendered_cells(&render_buffer, 4, 1..12),
        "Moving pane"
    );
}

#[test]
fn placement_preview_tints_pane_body_and_header_during_source_expansion() {
    let source_pane_id = PaneId::new();
    let target_pane_id = PaneId::new();
    let viewport_area = RatatuiRect::new(0, 0, 28, 8);
    let mut render_snapshot = build_render_snapshot(
        "session",
        &[("work", true)],
        &[
            (source_pane_id, build_cell_rect(0, 1, 14, 5), true),
            (target_pane_id, build_cell_rect(14, 1, 14, 5), true),
        ],
        Some(source_pane_id),
        LockMode::Normal,
        Size {
            column_count: 28,
            row_count: 8,
        },
    );
    render_snapshot.pane_snapshots[0].pane_name = Some("logs".to_string());
    render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .stack_headers = vec![StackHeader {
        pane_id: source_pane_id,
        header_rect: build_cell_rect(0, 3, 14, 1),
        member_index: 1,
        member_count: 3,
    }];
    let placement_presentation = PanePlacementPresentation {
        source_pane_id,
        target_pane_ids: vec![target_pane_id],
        source_message: build_placement_message("Moving pane will land here", "Moving pane"),
        target_message: Some(build_placement_message(
            "Other pane will move here",
            "Other pane",
        )),
    };
    let render_buffer = render_placement_preview(
        &render_snapshot,
        &placement_presentation,
        None,
        ViewerChrome::default(),
        viewport_area,
    );

    assert_eq!(render_buffer[(2, 2)].bg, Color::Rgb(0, 42, 51));
    assert_eq!(render_buffer[(3, 3)].bg, Color::Rgb(0, 42, 51));
    assert_eq!(
        format_rendered_cells(&render_buffer, 3, 0..14),
        "▸ logs   [2/3]"
    );
}

#[test]
fn placement_preview_preserves_destination_header_during_expansion() {
    let source_pane_id = PaneId::new();
    let target_pane_id = PaneId::new();
    let viewport_area = RatatuiRect::new(0, 0, 28, 8);
    let mut render_snapshot = build_render_snapshot(
        "session",
        &[("work", true)],
        &[
            (source_pane_id, build_cell_rect(14, 1, 14, 5), true),
            (target_pane_id, build_cell_rect(0, 1, 14, 5), true),
        ],
        Some(source_pane_id),
        LockMode::Normal,
        Size {
            column_count: 28,
            row_count: 8,
        },
    );
    render_snapshot.pane_snapshots[1].pane_name = Some("logs".to_string());
    render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .stack_headers = vec![StackHeader {
        pane_id: target_pane_id,
        header_rect: build_cell_rect(0, 3, 14, 1),
        member_index: 1,
        member_count: 3,
    }];
    let placement_presentation = PanePlacementPresentation {
        source_pane_id,
        target_pane_ids: vec![target_pane_id],
        source_message: build_placement_message("Moving pane will land here", "Moving pane"),
        target_message: Some(build_placement_message(
            "Other pane will move here",
            "Other pane",
        )),
    };
    let render_buffer = render_placement_preview(
        &render_snapshot,
        &placement_presentation,
        None,
        ViewerChrome::default(),
        viewport_area,
    );

    assert_eq!(render_buffer[(2, 2)].bg, Color::Rgb(22, 12, 33));
    assert_eq!(render_buffer[(3, 3)].bg, Color::Rgb(22, 12, 33));
    assert_eq!(
        format_rendered_cells(&render_buffer, 3, 0..14),
        "▸ logs   [2/3]"
    );
}

#[test]
fn placement_preview_preserves_other_pane_header_under_moving_message() {
    let source_pane_id = PaneId::new();
    let target_pane_id = PaneId::new();
    let viewport_area = RatatuiRect::new(0, 0, 28, 8);
    let mut render_snapshot = build_render_snapshot(
        "session",
        &[("work", true)],
        &[
            (source_pane_id, build_cell_rect(0, 1, 14, 5), true),
            (target_pane_id, build_cell_rect(14, 1, 14, 1), false),
        ],
        Some(source_pane_id),
        LockMode::Normal,
        Size {
            column_count: 28,
            row_count: 8,
        },
    );
    render_snapshot.pane_snapshots[1].pane_name = Some("logs".to_string());
    render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .stack_headers = vec![StackHeader {
        pane_id: target_pane_id,
        header_rect: build_cell_rect(0, 3, 14, 1),
        member_index: 1,
        member_count: 3,
    }];
    let placement_presentation = PanePlacementPresentation {
        source_pane_id,
        target_pane_ids: vec![target_pane_id],
        source_message: build_placement_message("Moving pane will land here", "Moving pane"),
        target_message: Some(build_placement_message(
            "Other pane will move here",
            "Other pane",
        )),
    };
    let render_buffer = render_placement_preview(
        &render_snapshot,
        &placement_presentation,
        None,
        ViewerChrome::default(),
        viewport_area,
    );

    assert_eq!(
        format_rendered_cells(&render_buffer, 3, 0..14),
        "▸ logs   [2/3]"
    );
    assert_eq!(
        format_rendered_cells(&render_buffer, 4, 1..12),
        "Moving pane"
    );
}

#[test]
fn placement_preview_preserves_other_pane_header_under_destination_message() {
    let source_pane_id = PaneId::new();
    let target_pane_id = PaneId::new();
    let collapsed_pane_id = PaneId::new();
    let viewport_area = RatatuiRect::new(0, 0, 28, 8);
    let mut render_snapshot = build_render_snapshot(
        "session",
        &[("work", true)],
        &[
            (source_pane_id, build_cell_rect(0, 1, 14, 5), true),
            (target_pane_id, build_cell_rect(14, 1, 14, 5), true),
            (collapsed_pane_id, build_cell_rect(14, 3, 14, 1), false),
        ],
        Some(source_pane_id),
        LockMode::Normal,
        Size {
            column_count: 28,
            row_count: 8,
        },
    );
    render_snapshot.pane_snapshots[2].pane_name = Some("logs".to_string());
    render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .stack_headers = vec![StackHeader {
        pane_id: collapsed_pane_id,
        header_rect: build_cell_rect(14, 3, 14, 1),
        member_index: 1,
        member_count: 3,
    }];
    let placement_presentation = PanePlacementPresentation {
        source_pane_id,
        target_pane_ids: vec![target_pane_id],
        source_message: build_placement_message("Moving pane will land here", "Moving pane"),
        target_message: Some(build_placement_message(
            "Other pane will move here",
            "Other pane",
        )),
    };
    let render_buffer = render_placement_preview(
        &render_snapshot,
        &placement_presentation,
        None,
        ViewerChrome::default(),
        viewport_area,
    );

    assert_eq!(
        format_rendered_cells(&render_buffer, 3, 14..28),
        "▸ logs   [2/3]"
    );
    assert_eq!(
        format_rendered_cells(&render_buffer, 4, 16..26),
        "Other pane"
    );
}

#[test]
fn placement_preview_preserves_border_of_a_two_row_pane() {
    let source_pane_id = PaneId::new();
    let viewport_area = RatatuiRect::new(0, 0, 14, 8);
    let mut render_snapshot = build_render_snapshot(
        "session",
        &[("work", true)],
        &[(source_pane_id, build_cell_rect(0, 1, 14, 2), true)],
        Some(source_pane_id),
        LockMode::Normal,
        Size {
            column_count: 14,
            row_count: 8,
        },
    );
    render_snapshot.pane_snapshots[0].pane_name = Some("shell".to_string());
    let ordinary_buffer = render_test_snapshot(&render_snapshot, 14, 8);
    let placement_presentation = PanePlacementPresentation {
        source_pane_id,
        target_pane_ids: Vec::new(),
        source_message: build_placement_message("Moving pane will land here", "Moving pane"),
        target_message: None,
    };
    let preview_buffer = render_placement_preview(
        &render_snapshot,
        &placement_presentation,
        None,
        ViewerChrome::default(),
        viewport_area,
    );

    assert_eq!(
        format_rendered_row_text(&preview_buffer, 1),
        format_rendered_row_text(&ordinary_buffer, 1)
    );
    assert_eq!(
        format_rendered_row_text(&preview_buffer, 2),
        format_rendered_row_text(&ordinary_buffer, 2)
    );
    assert_eq!(preview_buffer[(5, 1)].bg, Color::Rgb(0, 42, 51));
}

#[test]
fn hidden_pane_draws_no_border() {
    let pane_id = PaneId::new();
    let render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[(pane_id, build_cell_rect(0, 1, 40, 6), false)],
        Some(pane_id),
        LockMode::Normal,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);

    // No border cell anywhere the box would have been: rows 1..=6 are blank.
    for row_index in 1..=6 {
        assert_eq!(
            format_rendered_row_text(&render_buffer, row_index),
            " ".repeat(40),
            "row {row_index}"
        );
    }
}

#[test]
fn scroll_indicator_shown_only_when_scrolled_back() {
    let pane_id = PaneId::new();
    let column_count = 39;
    let mut render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[(pane_id, build_cell_rect(0, 1, column_count, 6), true)],
        Some(pane_id),
        LockMode::Normal,
        Size {
            column_count,
            row_count: 8,
        },
    );

    // At the live tail (offset 0): the pane's bottom border (row 6 — the box
    // spans rows 1..=6) is unbroken, and the tabline carries no indicator.
    let live_tail_render_buffer = render_test_snapshot(&render_snapshot, column_count, 8);
    assert_eq!(
        format_rendered_row_text(&live_tail_render_buffer, 6),
        format!("╰{}╯", "─".repeat(usize::from(column_count - 2)))
    );
    assert_eq!(
        format_rendered_row_text(&live_tail_render_buffer, 0),
        format_session_shell_tabline(column_count)
    );

    // Scrolled back three lines with 100 retained: the count sits right-aligned
    // in this pane's own bottom border. The tabline draws no mode tag.
    render_snapshot.pane_snapshots[0].terminal_grid_view = Some(GridView::from_grid(
        &Grid::build_blank(6, column_count, TermStyle::default()),
        3,
    ));
    render_snapshot.pane_snapshots[0]
        .scrollback_metadata
        .retained_line_count = 100;
    let render_buffer = render_test_snapshot(&render_snapshot, column_count, 8);
    assert_eq!(
        format_rendered_row_text(&render_buffer, 6),
        format!("╰{} 3/100 ╯", "─".repeat(usize::from(column_count - 9))),
        "the count is right-aligned and the corner glyph survives"
    );
    assert_eq!(
        format_rendered_row_text(&render_buffer, 0),
        format_session_shell_tabline(column_count),
        "no global indicator"
    );
}

#[test]
fn each_pane_shows_its_own_scroll_position() {
    let left_pane_id = PaneId::new();
    let right_pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[
            (left_pane_id, build_cell_rect(0, 1, 20, 6), true),
            (right_pane_id, build_cell_rect(20, 1, 20, 6), true),
        ],
        Some(left_pane_id),
        LockMode::Normal,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    // The left pane is scrolled 3 up of 100; the right pane 7 up of 50.
    render_snapshot.pane_snapshots[0].terminal_grid_view = Some(GridView::from_grid(
        &Grid::build_blank(6, 20, TermStyle::default()),
        3,
    ));
    render_snapshot.pane_snapshots[0]
        .scrollback_metadata
        .retained_line_count = 100;
    render_snapshot.pane_snapshots[1].terminal_grid_view = Some(GridView::from_grid(
        &Grid::build_blank(6, 20, TermStyle::default()),
        7,
    ));
    render_snapshot.pane_snapshots[1]
        .scrollback_metadata
        .retained_line_count = 50;

    // Both bottom borders are row 6; each carries its own count, right-aligned
    // in its own box.
    assert_eq!(
        format_rendered_row_text(&render_test_snapshot(&render_snapshot, 40, 8), 6),
        format!("╰{} 3/100 ╯╰{} 7/50 ╯", "─".repeat(11), "─".repeat(12))
    );
}

/// A scrolled-back pane whose box is `column_count` wide, in a viewport of the same
/// width: one tabline row, four box rows, one hint row.
fn build_narrow_scrolled_render_snapshot(column_count: u16) -> RenderSnapshot {
    let pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "s",
        &[("t", true)],
        &[(pane_id, build_cell_rect(0, 1, column_count, 4), true)],
        Some(pane_id),
        LockMode::Normal,
        Size {
            column_count,
            row_count: 6,
        },
    );
    render_snapshot.pane_snapshots[0].terminal_grid_view = Some(GridView::from_grid(
        &Grid::build_blank(2, column_count - 2, TermStyle::default()),
        3,
    ));
    render_snapshot.pane_snapshots[0]
        .scrollback_metadata
        .retained_line_count = 100;
    render_snapshot
}

#[test]
fn a_box_too_narrow_for_the_scroll_position_shows_none_of_it() {
    // ` 3/100 ` takes seven cells and never covers a corner glyph: it needs a
    // box nine cells wide. An eight-wide box keeps its bottom border whole.
    let render_buffer = render_test_snapshot(&build_narrow_scrolled_render_snapshot(8), 8, 6);
    assert_eq!(format_rendered_row_text(&render_buffer, 4), "╰──────╯");

    // One cell wider, and it sits between the two corners.
    let render_buffer = render_test_snapshot(&build_narrow_scrolled_render_snapshot(9), 9, 6);
    assert_eq!(format_rendered_row_text(&render_buffer, 4), "╰ 3/100 ╯");
}

#[test]
fn a_scrolled_pane_that_retained_nothing_shows_a_zero_total() {
    // The indicator reports the pane's own retained-line count verbatim. A pane
    // scrolled three lines up whose scrollback retained none reads ` 3/0 `.
    let pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[(pane_id, build_cell_rect(0, 1, 40, 6), true)],
        Some(pane_id),
        LockMode::Normal,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    render_snapshot.pane_snapshots[0].terminal_grid_view = Some(GridView::from_grid(
        &Grid::build_blank(4, 38, TermStyle::default()),
        3,
    ));
    render_snapshot.pane_snapshots[0]
        .scrollback_metadata
        .retained_line_count = 0;
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);

    assert_eq!(
        format_rendered_row_text(&render_buffer, 6),
        format!("╰{} 3/0 ╯", "─".repeat(33))
    );
}

#[test]
fn a_pane_with_no_grid_shows_no_scroll_position() {
    // The scroll position comes from the pane's grid view. A pane that carries
    // scrollback metadata but no grid reads as the live tail, so its bottom
    // border stays unbroken.
    let pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[(pane_id, build_cell_rect(0, 1, 40, 6), true)],
        Some(pane_id),
        LockMode::Normal,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    render_snapshot.pane_snapshots[0]
        .scrollback_metadata
        .retained_line_count = 100;
    assert_eq!(render_snapshot.pane_snapshots[0].terminal_grid_view, None);
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);

    assert_eq!(
        format_rendered_row_text(&render_buffer, 6),
        format!("╰{}╯", "─".repeat(38))
    );
}

#[test]
fn reused_buffer_is_blanked_before_painting() {
    let pane_id = PaneId::new();
    let render_snapshot = build_render_snapshot(
        "s",
        &[("t", true)],
        &[(pane_id, build_cell_rect(0, 1, 20, 4), true)],
        Some(pane_id),
        LockMode::Normal,
        Size {
            column_count: 24,
            row_count: 6,
        },
    );

    // A buffer reused across frames holds the previous frame's cells: every
    // cell starts as a stale `X`.
    let viewport_area = build_viewport_area(&render_snapshot);
    let mut render_buffer = Buffer::empty(viewport_area);
    for row_index in 0..viewport_area.height {
        for column_index in 0..viewport_area.width {
            render_buffer[(column_index, row_index)].set_symbol("X");
        }
    }

    render_frame(
        &build_frame_geometry(
            &render_snapshot,
            &build_whole_viewport_regions(viewport_area.width, viewport_area.height),
            &ViewerChrome::default(),
            viewport_area,
            &Theme::default(),
            &KeymapHints::default(),
        ),
        None,
        ImageRenderMode::Placeholder,
        &[],
        None,
        None,
        build_test_notification_view(&NotificationCenterEntries::default()),
        None,
        None,
        DrawnRows::Every,
        &mut render_buffer,
    );

    // Every cell matches a frame painted into a fresh buffer: no `X` is left.
    assert_eq!(
        render_buffer,
        render_test_snapshot(&render_snapshot, viewport_area.width, viewport_area.height)
    );
}

#[test]
fn stack_headers_render_collapsed_strips() {
    let active_pane_id = PaneId::new();
    let first_collapsed_pane_id = PaneId::new();
    let second_collapsed_pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[
            (active_pane_id, build_cell_rect(0, 3, 30, 4), true),
            (first_collapsed_pane_id, build_cell_rect(0, 1, 30, 1), false),
            (
                second_collapsed_pane_id,
                build_cell_rect(0, 2, 30, 1),
                false,
            ),
        ],
        Some(active_pane_id),
        LockMode::Normal,
        Size {
            column_count: 30,
            row_count: 8,
        },
    );
    render_snapshot.pane_snapshots[1].pane_name = Some("editor".to_string());
    render_snapshot.pane_snapshots[2].pane_name = Some("logs".to_string());
    render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .stack_headers = vec![
        StackHeader {
            pane_id: first_collapsed_pane_id,
            header_rect: build_cell_rect(0, 1, 30, 1),
            member_index: 1,
            member_count: 3,
        },
        StackHeader {
            pane_id: second_collapsed_pane_id,
            header_rect: build_cell_rect(0, 2, 30, 1),
            member_index: 2,
            member_count: 3,
        },
    ];
    let render_buffer = render_test_snapshot(&render_snapshot, 30, 8);

    // Row 1: the `editor` strip — arrow + title on the left, [2/3] right-aligned.
    assert_eq!(
        format_rendered_row_text(&render_buffer, 1),
        format!("▸ editor{}[2/3]", " ".repeat(17))
    );
    // Row 2: the `logs` strip.
    assert_eq!(
        format_rendered_row_text(&render_buffer, 2),
        format!("▸ logs{}[3/3]", " ".repeat(19))
    );

    // The whole strip row carries the theme's strip colors (the koshi-owned
    // marker), gap included.
    for column_index in 0..30 {
        assert_eq!(
            render_buffer[(column_index, 1)].fg,
            Color::Rgb(0xf4, 0xf1, 0xfa),
            "col {column_index} of strip"
        );
        assert_eq!(
            render_buffer[(column_index, 1)].bg,
            Color::Rgb(0x30, 0x0f, 0x4a),
            "col {column_index} of strip"
        );
    }
}

#[test]
fn the_hover_color_marks_an_unfocused_pane_but_never_the_focused_one() {
    let focused_pane_id = PaneId::new();
    let unfocused_pane_id = PaneId::new();
    let render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[
            (focused_pane_id, build_cell_rect(0, 1, 20, 6), true),
            (unfocused_pane_id, build_cell_rect(20, 1, 20, 6), true),
        ],
        Some(focused_pane_id),
        LockMode::Normal,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );

    // Hovering the focused pane changes nothing: it keeps the focus color.
    let render_buffer = render_snapshot_with_viewer_chrome(
        &render_snapshot,
        ViewerChrome {
            hovered_pane_id: Some(focused_pane_id),
            ..ViewerChrome::default()
        },
        40,
        8,
    );
    assert_eq!(
        render_buffer[(0, 1)].fg,
        Theme::default().focused_border_color,
        "the focused pane keeps its focus color even when hovered"
    );

    // Hovering the unfocused pane paints its border the hover color, and the
    // focused pane is untouched.
    let render_buffer = render_snapshot_with_viewer_chrome(
        &render_snapshot,
        ViewerChrome {
            hovered_pane_id: Some(unfocused_pane_id),
            ..ViewerChrome::default()
        },
        40,
        8,
    );
    assert_eq!(
        render_buffer[(20, 1)].fg,
        Theme::default().hover_border_color,
        "an unfocused pane under the pointer takes the hover color"
    );
    assert_eq!(
        render_buffer[(0, 1)].fg,
        Theme::default().focused_border_color,
        "the focused pane's border is unaffected by hovering elsewhere"
    );
}

#[test]
fn pane_placement_mode_keeps_focus_color_and_suppresses_hover_tint() {
    let focused_pane_id = PaneId::new();
    let hovered_pane_id = PaneId::new();
    let render_snapshot = build_render_snapshot(
        "sess",
        &[("a", true), ("b", true)],
        &[
            (focused_pane_id, build_cell_rect(0, 1, 20, 6), true),
            (hovered_pane_id, build_cell_rect(20, 1, 20, 6), true),
        ],
        Some(focused_pane_id),
        LockMode::Locked,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    let render_buffer = render_snapshot_with_viewer_chrome(
        &render_snapshot,
        ViewerChrome {
            hovered_pane_id: Some(hovered_pane_id),
            active_input_mode: Some(LockMode::PanePlacement),
            is_pane_placement_visible: true,
            ..ViewerChrome::default()
        },
        40,
        8,
    );

    assert_eq!(
        render_buffer[(20, 1)].fg,
        Theme::default().unfocused_border_color
    );
    assert_eq!(render_buffer[(20, 1)].modifier, Modifier::empty());
    assert_eq!(render_buffer[(21, 2)].bg, Color::Reset);
    assert_eq!(
        render_buffer[(0, 1)].fg,
        Theme::default().focused_border_color
    );
}

#[test]
fn five_child_stack_shows_n_minus_one_headers() {
    let active_pane_id = PaneId::new();
    let first_member_pane_id = PaneId::new();
    let second_member_pane_id = PaneId::new();
    let third_member_pane_id = PaneId::new();
    let fourth_member_pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[
            (active_pane_id, build_cell_rect(0, 5, 30, 3), true),
            (first_member_pane_id, build_cell_rect(0, 1, 30, 1), false),
            (second_member_pane_id, build_cell_rect(0, 2, 30, 1), false),
            (third_member_pane_id, build_cell_rect(0, 3, 30, 1), false),
            (fourth_member_pane_id, build_cell_rect(0, 4, 30, 1), false),
        ],
        Some(active_pane_id),
        LockMode::Normal,
        Size {
            column_count: 30,
            row_count: 10,
        },
    );
    let member_pane_ids = [
        first_member_pane_id,
        second_member_pane_id,
        third_member_pane_id,
        fourth_member_pane_id,
    ];
    render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .stack_headers = member_pane_ids
        .iter()
        .enumerate()
        .map(|(member_index, &pane_id)| StackHeader {
            pane_id,
            header_rect: build_cell_rect(0, (member_index + 1) as u16, 30, 1),
            member_index: member_index + 1,
            member_count: 5,
        })
        .collect();
    let render_buffer = render_test_snapshot(&render_snapshot, 30, 10);

    // Four collapsed strips (rows 1..=4). None of the members carries a title,
    // so each reads as the arrow, blanks, then its own right-aligned [k/5].
    for (row_index, stack_member_number) in (2..=5).enumerate() {
        assert_eq!(
            format_rendered_row_text(&render_buffer, (row_index + 1) as u16),
            format!("▸ {}[{stack_member_number}/5]", " ".repeat(23)),
            "row {}",
            row_index + 1
        );
    }
}

#[test]
fn stack_header_without_title_still_shows_arrow_and_indicator() {
    let active_pane_id = PaneId::new();
    let collapsed_pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[
            (active_pane_id, build_cell_rect(0, 2, 30, 4), true),
            (collapsed_pane_id, build_cell_rect(0, 1, 30, 1), false),
        ],
        Some(active_pane_id),
        LockMode::Normal,
        Size {
            column_count: 30,
            row_count: 8,
        },
    );
    // The collapsed member carries no title: `build_render_snapshot` sets
    // `pane_title` to `None`.
    render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .stack_headers = vec![StackHeader {
        pane_id: collapsed_pane_id,
        header_rect: build_cell_rect(0, 1, 30, 1),
        member_index: 0,
        member_count: 2,
    }];
    let render_buffer = render_test_snapshot(&render_snapshot, 30, 8);

    assert_eq!(
        format_rendered_row_text(&render_buffer, 1),
        format!("▸ {}[1/2]", " ".repeat(23))
    );
}

#[test]
fn a_stack_header_drawn_over_a_visible_pane_box_blanks_every_cell_of_its_row() {
    let active_pane_id = PaneId::new();
    let collapsed_pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[
            (active_pane_id, build_cell_rect(0, 2, 30, 4), true),
            (collapsed_pane_id, build_cell_rect(0, 1, 30, 1), true),
        ],
        Some(active_pane_id),
        LockMode::Normal,
        Size {
            column_count: 30,
            row_count: 8,
        },
    );
    render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .stack_headers = vec![StackHeader {
        pane_id: collapsed_pane_id,
        header_rect: build_cell_rect(0, 1, 30, 1),
        member_index: 0,
        member_count: 2,
    }];
    let render_buffer = render_test_snapshot(&render_snapshot, 30, 8);

    assert_eq!(
        format_rendered_row_text(&render_buffer, 1),
        format!("▸ {}[1/2]", " ".repeat(23))
    );
}

#[test]
fn narrow_stack_header_indicator_does_not_bleed_left() {
    let active_pane_id = PaneId::new();
    let collapsed_pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[
            (active_pane_id, build_cell_rect(0, 2, 20, 4), true),
            (collapsed_pane_id, build_cell_rect(10, 1, 3, 1), false),
        ],
        Some(active_pane_id),
        LockMode::Normal,
        Size {
            column_count: 20,
            row_count: 8,
        },
    );
    // A 3-wide strip at x=10 with a 7-wide indicator "[10/10]".
    render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .stack_headers = vec![StackHeader {
        pane_id: collapsed_pane_id,
        header_rect: build_cell_rect(10, 1, 3, 1),
        member_index: 9,
        member_count: 10,
    }];
    let render_buffer = render_test_snapshot(&render_snapshot, 20, 8);

    // The indicator clips inside the strip: its first three cells land on
    // x=10..13 and nothing is written left of x=10.
    assert_eq!(
        format_rendered_row_text(&render_buffer, 1),
        format!("{}[10{}", " ".repeat(10), " ".repeat(7))
    );
    for column_index in 0..10 {
        assert_ne!(
            render_buffer[(column_index, 1)].bg,
            Color::Rgb(0x30, 0x0f, 0x4a),
            "col {column_index} styled outside strip"
        );
    }
    // The strip's own cells (x=10..13) carry the strip background.
    for column_index in 10..13 {
        assert_eq!(
            render_buffer[(column_index, 1)].bg,
            Color::Rgb(0x30, 0x0f, 0x4a)
        );
    }
}

#[test]
fn a_stack_header_naming_a_pane_the_frame_dropped_shows_an_empty_title() {
    // A header can name a pane id absent from `pane_snapshots` (the pane exited
    // between the layout solve and the snapshot build): the title is empty and
    // the strip still draws its arrow and indicator.
    let active_pane_id = PaneId::new();
    let pruned_pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[(active_pane_id, build_cell_rect(0, 2, 30, 4), true)],
        Some(active_pane_id),
        LockMode::Normal,
        Size {
            column_count: 30,
            row_count: 8,
        },
    );
    render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .stack_headers = vec![StackHeader {
        pane_id: pruned_pane_id,
        header_rect: build_cell_rect(0, 1, 30, 1),
        member_index: 0,
        member_count: 2,
    }];
    let render_buffer = render_test_snapshot(&render_snapshot, 30, 8);

    assert_eq!(
        format_rendered_row_text(&render_buffer, 1),
        format!("▸ {}[1/2]", " ".repeat(23))
    );
    assert_eq!(render_buffer[(0, 1)].bg, Color::Rgb(0x30, 0x0f, 0x4a));
}

#[test]
fn a_zero_size_stack_header_strip_draws_nothing() {
    // A strip solved to zero columns or zero rows is skipped whole: its row
    // keeps the blank cells and the default background it was cleared to.
    let active_pane_id = PaneId::new();
    let collapsed_pane_id = PaneId::new();
    for header_rect in [build_cell_rect(0, 1, 0, 1), build_cell_rect(0, 1, 30, 0)] {
        let mut render_snapshot = build_render_snapshot(
            "sess",
            &[("shell", true)],
            &[(active_pane_id, build_cell_rect(0, 2, 30, 4), true)],
            Some(active_pane_id),
            LockMode::Normal,
            Size {
                column_count: 30,
                row_count: 8,
            },
        );
        render_snapshot
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .stack_headers = vec![StackHeader {
            pane_id: collapsed_pane_id,
            header_rect,
            member_index: 0,
            member_count: 2,
        }];
        let render_buffer = render_test_snapshot(&render_snapshot, 30, 8);

        assert_eq!(
            format_rendered_row_text(&render_buffer, 1),
            " ".repeat(30),
            "header_rect {header_rect:?}"
        );
        assert_eq!(
            render_buffer[(0, 1)].bg,
            Color::Reset,
            "header_rect {header_rect:?}"
        );
    }
}

/// A one-pane snapshot whose single visible pane, boxed by `outer_rect`,
/// shows `grid`.
fn build_content_render_snapshot(
    grid: Grid,
    outer_rect: Rect,
    is_reverse_video: bool,
    viewport_size: Size,
) -> RenderSnapshot {
    let pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[(pane_id, outer_rect, true)],
        Some(pane_id),
        LockMode::Normal,
        viewport_size,
    );
    render_snapshot.pane_snapshots[0].terminal_grid_view = Some(GridView::from_grid(&grid, 0));
    render_snapshot.pane_snapshots[0].is_reverse_video = is_reverse_video;
    render_snapshot
}

#[test]
fn pane_cells_render_with_glyphs_and_styles() {
    let mut grid = Grid::build_blank(4, 38, TermStyle::default());
    let mut style = TermStyle::default();
    style.set_foreground_color(TermColor::Rgb(10, 20, 30));
    style.set_background_color(TermColor::Indexed(4));
    style.set_bold(true);
    style.set_italic(true);
    *grid.get_cell_mut(0, 0).unwrap() = Cell::from_character('A', 1, style);
    let render_snapshot = build_content_render_snapshot(
        grid,
        build_cell_rect(0, 1, 40, 6),
        false,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);

    // Styled glyph at the content origin (inside the one-cell border).
    assert_eq!(render_buffer[(1, 2)].symbol(), "A");
    assert_eq!(render_buffer[(1, 2)].fg, Color::Rgb(10, 20, 30));
    assert_eq!(render_buffer[(1, 2)].bg, Color::Indexed(4));
    assert_eq!(
        render_buffer[(1, 2)].modifier,
        Modifier::BOLD | Modifier::ITALIC
    );

    // A default blank grid cell: a space in the terminal-default (reset) colors.
    assert_eq!(render_buffer[(2, 2)].symbol(), " ");
    assert_eq!(render_buffer[(2, 2)].fg, Color::Reset);
    assert_eq!(render_buffer[(2, 2)].bg, Color::Reset);
}

#[test]
fn wide_glyph_spans_two_columns_without_splitting() {
    let mut grid = Grid::build_blank(4, 38, TermStyle::default());
    *grid.get_cell_mut(0, 0).unwrap() = Cell::from_character('中', 2, TermStyle::default());
    // The continuation half of the wide glyph (width 0).
    *grid.get_cell_mut(0, 1).unwrap() = Cell::from_character(' ', 0, TermStyle::default());
    *grid.get_cell_mut(0, 2).unwrap() = Cell::from_character('x', 1, TermStyle::default());
    let render_snapshot = build_content_render_snapshot(
        grid,
        build_cell_rect(0, 1, 40, 6),
        false,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);

    // The wide glyph sits whole in its base column; its continuation column is
    // left blank, and the next real cell keeps its own grid column (no drift).
    assert_eq!(render_buffer[(1, 2)].symbol(), "中");
    assert_eq!(render_buffer[(2, 2)].symbol(), " ");
    assert_eq!(render_buffer[(3, 2)].symbol(), "x");
}

#[test]
fn wide_glyph_at_right_edge_is_padded() {
    // The content rect is 5 wide (outer 7 minus borders); a wide glyph in the
    // last column has no room for its second half.
    let mut grid = Grid::build_blank(1, 5, TermStyle::default());
    *grid.get_cell_mut(0, 4).unwrap() = Cell::from_character('中', 2, TermStyle::default());
    let render_snapshot = build_content_render_snapshot(
        grid,
        build_cell_rect(0, 1, 7, 3),
        false,
        Size {
            column_count: 7,
            row_count: 4,
        },
    );
    let render_buffer = render_test_snapshot(&render_snapshot, 7, 4);

    // Padded to a blank; a half-glyph never bleeds onto the right border.
    assert_eq!(render_buffer[(5, 2)].symbol(), " ");
    assert_eq!(render_buffer[(6, 2)].symbol(), "│");
}

#[test]
fn a_cluster_wider_than_its_one_column_cell_draws_its_base_character_alone() {
    // The content rect is 5 wide. Its last column holds `U+2764` with VS16 in
    // a 1-column cell, the width the terminal keeps it at on its right edge.
    let mut grid = Grid::build_blank(1, 5, TermStyle::default());
    let mut heart_cell = Cell::from_character('\u{2764}', 1, TermStyle::default());
    heart_cell.push_combining('\u{FE0F}');
    *grid.get_cell_mut(0, 4).unwrap() = heart_cell;
    let render_snapshot = build_content_render_snapshot(
        grid,
        build_cell_rect(0, 1, 7, 3),
        false,
        Size {
            column_count: 7,
            row_count: 4,
        },
    );
    let render_buffer = render_test_snapshot(&render_snapshot, 7, 4);

    assert_eq!(render_buffer[(5, 2)].symbol(), "\u{2764}");
    assert_eq!(render_buffer[(5, 2)].cell_width(), 1);
    let written_cells: Vec<(u16, u16, &str)> = Buffer::empty(render_buffer.area)
        .diff(&render_buffer)
        .into_iter()
        .filter(|(column_index, row_index, _)| *row_index == 2 && *column_index >= 5)
        .map(|(column_index, row_index, written_cell)| {
            (column_index, row_index, written_cell.symbol())
        })
        .collect();
    assert_eq!(written_cells, [(5, 2, "\u{2764}"), (6, 2, "│")]);
}

#[test]
fn a_pane_cell_holding_the_khmer_sign_beyyal_takes_one_column_and_the_cell_after_it_is_written() {
    let mut grid = Grid::build_blank(2, 5, TermStyle::default());
    // Row 0: `U+17D8` in a 1-column cell, then `x`.
    *grid.get_cell_mut(0, 0).unwrap() = Cell::from_character('\u{17D8}', 1, TermStyle::default());
    *grid.get_cell_mut(0, 1).unwrap() = Cell::from_character('x', 1, TermStyle::default());
    // Row 1: `U+17D8` in a 2-column cell and its continuation, then `x`.
    *grid.get_cell_mut(1, 0).unwrap() = Cell::from_character('\u{17D8}', 2, TermStyle::default());
    *grid.get_cell_mut(1, 1).unwrap() = Cell::from_character(' ', 0, TermStyle::default());
    *grid.get_cell_mut(1, 2).unwrap() = Cell::from_character('x', 1, TermStyle::default());
    let render_snapshot = build_content_render_snapshot(
        grid,
        build_cell_rect(0, 1, 7, 4),
        false,
        Size {
            column_count: 7,
            row_count: 6,
        },
    );
    let render_buffer = render_test_snapshot(&render_snapshot, 7, 6);

    // Grid row 0 is frame row 2 and grid row 1 is frame row 3, both from
    // column 1.
    for row_index in [2, 3] {
        assert_eq!(render_buffer[(1, row_index)].symbol(), "\u{17D8}");
        assert_eq!(render_buffer[(1, row_index)].cell_width(), 1);
    }
    let written_cells: Vec<(u16, u16, &str)> = Buffer::empty(render_buffer.area)
        .diff(&render_buffer)
        .into_iter()
        .filter(|(column_index, row_index, _)| {
            (2..=3).contains(row_index) && (1..=5).contains(column_index)
        })
        .filter(|(_, _, written_cell)| written_cell.symbol() != " ")
        .map(|(column_index, row_index, written_cell)| {
            (column_index, row_index, written_cell.symbol())
        })
        .collect();
    assert_eq!(
        written_cells,
        [
            (1, 2, "\u{17D8}"),
            (2, 2, "x"),
            (1, 3, "\u{17D8}"),
            (3, 3, "x")
        ]
    );
}

#[test]
fn combining_marks_join_the_base_into_one_symbol() {
    let mut grid = Grid::build_blank(4, 38, TermStyle::default());
    let mut cell = Cell::from_character('e', 1, TermStyle::default());
    cell.push_combining('\u{0301}'); // combining acute accent
    *grid.get_cell_mut(0, 0).unwrap() = cell;
    let render_snapshot = build_content_render_snapshot(
        grid,
        build_cell_rect(0, 1, 40, 6),
        false,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);

    assert_eq!(render_buffer[(1, 2)].symbol(), "e\u{0301}");
}

#[test]
fn several_marks_join_one_base_into_one_symbol_in_push_order() {
    let mut grid = Grid::build_blank(4, 38, TermStyle::default());
    let mut cell = Cell::from_character('e', 1, TermStyle::default());
    cell.push_combining('\u{0301}'); // combining acute accent
    cell.push_combining('\u{0308}'); // combining diaeresis
    *grid.get_cell_mut(0, 0).unwrap() = cell;
    let render_snapshot = build_content_render_snapshot(
        grid,
        build_cell_rect(0, 1, 40, 6),
        false,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);

    assert_eq!(render_buffer[(1, 2)].symbol(), "e\u{0301}\u{0308}");
}

#[test]
fn every_cell_attribute_maps_to_its_own_modifier() {
    let mut grid = Grid::build_blank(4, 38, TermStyle::default());
    let mut every_attribute_style = TermStyle::default();
    every_attribute_style.set_bold(true);
    every_attribute_style.set_faint(true);
    every_attribute_style.set_italic(true);
    every_attribute_style.set_underline(UnderlineStyle::Single);
    every_attribute_style.set_blinking(true);
    every_attribute_style.set_concealed(true);
    every_attribute_style.set_strikethrough(true);
    every_attribute_style.set_reverse(true);
    *grid.get_cell_mut(0, 0).unwrap() = Cell::from_character('a', 1, every_attribute_style);

    // A curly underline is one of the five underline styles ratatui cannot tell
    // apart; it draws as the single underline ratatui has.
    let mut curly_underline_style = TermStyle::default();
    curly_underline_style.set_underline(UnderlineStyle::Curly);
    *grid.get_cell_mut(0, 1).unwrap() = Cell::from_character('b', 1, curly_underline_style);

    // Overline and underline color have no ratatui modifier and draw nothing.
    let mut line_decoration_style = TermStyle::default();
    line_decoration_style.set_overlined(true);
    line_decoration_style.set_underline_color(Some(TermColor::Indexed(9)));
    *grid.get_cell_mut(0, 2).unwrap() = Cell::from_character('c', 1, line_decoration_style);

    let render_snapshot = build_content_render_snapshot(
        grid,
        build_cell_rect(0, 1, 40, 6),
        false,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);

    assert_eq!(
        render_buffer[(1, 2)].modifier,
        Modifier::BOLD
            | Modifier::DIM
            | Modifier::ITALIC
            | Modifier::UNDERLINED
            | Modifier::SLOW_BLINK
            | Modifier::HIDDEN
            | Modifier::CROSSED_OUT
            | Modifier::REVERSED
    );
    assert_eq!(render_buffer[(2, 2)].modifier, Modifier::UNDERLINED);
    assert_eq!(render_buffer[(3, 2)].modifier, Modifier::empty());
}

#[test]
fn reverse_video_toggles_reverse_per_cell() {
    let mut grid = Grid::build_blank(4, 38, TermStyle::default());
    *grid.get_cell_mut(0, 0).unwrap() = Cell::from_character('a', 1, TermStyle::default());
    let mut reversed_style = TermStyle::default();
    reversed_style.set_reverse(true);
    *grid.get_cell_mut(0, 1).unwrap() = Cell::from_character('b', 1, reversed_style);
    let render_snapshot = build_content_render_snapshot(
        grid,
        build_cell_rect(0, 1, 40, 6),
        true,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);

    // Screen reverse (DECSCNM) reverses a plain cell...
    assert_eq!(render_buffer[(1, 2)].modifier, Modifier::REVERSED);
    // ...and cancels a cell that is already reversed (reverse XOR reverse).
    assert_eq!(render_buffer[(2, 2)].modifier, Modifier::empty());
}

#[test]
fn visible_pane_without_grid_draws_no_content() {
    let pane_id = PaneId::new();
    let render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[(pane_id, build_cell_rect(0, 1, 40, 6), true)],
        Some(pane_id),
        LockMode::Normal,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    // `terminal_grid_view` is `None` (the pane has no grid): interior stays blank.
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);
    assert_eq!(
        format_rendered_row_text(&render_buffer, 2),
        format!("│{}│", " ".repeat(38))
    );
    assert_eq!(render_buffer[(1, 2)].fg, Color::Reset);
}

#[test]
fn grid_larger_than_content_rect_clips_without_bleeding() {
    // A grid wider and taller than the content rect: only the cells that fit
    // are drawn and nothing writes onto the border or past the pane.
    let mut grid = Grid::build_blank(20, 100, TermStyle::default());
    for column_index in 0..100u16 {
        *grid.get_cell_mut(0, column_index).unwrap() =
            Cell::from_character('#', 1, TermStyle::default());
    }
    let render_snapshot = build_content_render_snapshot(
        grid,
        build_cell_rect(0, 1, 40, 6),
        false,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);

    // Content fills the content columns (1..=38 of the first content row)...
    assert_eq!(render_buffer[(1, 2)].symbol(), "#");
    assert_eq!(render_buffer[(38, 2)].symbol(), "#");
    // ...and the right border (col 39) is untouched.
    assert_eq!(render_buffer[(39, 2)].symbol(), "│");
}

#[test]
fn grid_smaller_than_content_rect_fills_the_remainder_with_the_letterbox_color() {
    let mut grid = Grid::build_blank(1, 2, TermStyle::default());
    *grid.get_cell_mut(0, 0).unwrap() = Cell::from_character('h', 1, TermStyle::default());
    *grid.get_cell_mut(0, 1).unwrap() = Cell::from_character('i', 1, TermStyle::default());
    let render_snapshot = build_content_render_snapshot(
        grid,
        build_cell_rect(0, 1, 40, 6),
        false,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);

    assert_eq!(render_buffer[(1, 2)].symbol(), "h");
    assert_eq!(render_buffer[(2, 2)].symbol(), "i");
    // Beyond the two-cell grid the content rect keeps the letterbox color.
    assert_eq!(render_buffer[(3, 2)].symbol(), " ");
    assert_eq!(render_buffer[(3, 2)].bg, Theme::default().letterbox_color);
    assert_eq!(render_buffer[(1, 3)].symbol(), " ");
    assert_eq!(render_buffer[(1, 3)].bg, Theme::default().letterbox_color);
}

#[test]
fn cursor_at_focused_pane_maps_to_content_cell() {
    // Pane box (0,1) 40x6 → content origin (1,2). Cursor at row 2, col 5 within
    // the content area → absolute buffer cell (1+5, 2+2).
    let mut render_snapshot = build_content_render_snapshot(
        Grid::build_blank(4, 38, TermStyle::default()),
        build_cell_rect(0, 1, 40, 6),
        false,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    render_snapshot.pane_snapshots[0].cursor_snapshot = CursorSnapshot {
        row_index: 2,
        column_index: 5,
        is_visible: true,
        is_blinking: false,
        shape: None,
    };
    assert_eq!(
        get_whole_viewport_cursor_position(&render_snapshot),
        Some(Position::new(6, 4))
    );
}

#[test]
fn cursor_past_content_rect_is_clamped_inside_it() {
    // A frozen cursor (e.g. a dead pane whose content rect became smaller) beyond
    // the content area: the returned cell is clamped to the last cell inside the
    // rect, never onto the border or a neighbor. Content rect origin (1,2),
    // 38x4 → last cell (38, 5).
    let mut render_snapshot = build_content_render_snapshot(
        Grid::build_blank(4, 38, TermStyle::default()),
        build_cell_rect(0, 1, 40, 6),
        false,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    render_snapshot.pane_snapshots[0].cursor_snapshot = CursorSnapshot {
        row_index: 99,
        column_index: 99,
        is_visible: true,
        is_blinking: false,
        shape: None,
    };
    assert_eq!(
        get_whole_viewport_cursor_position(&render_snapshot),
        Some(Position::new(38, 5))
    );
}

#[test]
fn cursor_style_reports_the_focused_panes_shape_and_blink() {
    // vim in insert mode asked for a blinking bar; the caller passes that style
    // out to the terminal koshi is running in.
    let mut render_snapshot = build_content_render_snapshot(
        Grid::build_blank(4, 38, TermStyle::default()),
        build_cell_rect(0, 1, 40, 6),
        false,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    render_snapshot.pane_snapshots[0].cursor_snapshot = CursorSnapshot {
        row_index: 0,
        column_index: 0,
        is_visible: true,
        is_blinking: true,
        shape: Some(CursorShape::Bar),
    };
    assert_eq!(
        get_cursor_style(&render_snapshot),
        Some(CursorStyle::Shaped {
            shape: CursorShape::Bar,
            is_blinking: true
        })
    );
}

#[test]
fn a_pane_that_asked_for_no_shape_leaves_the_users_own_cursor_alone() {
    // A plain shell never sends DECSCUSR. Focusing it reports
    // `CursorStyle::UserDefault`: the cursor the user configured in their own
    // terminal.
    let render_snapshot = build_content_render_snapshot(
        Grid::build_blank(4, 38, TermStyle::default()),
        build_cell_rect(0, 1, 40, 6),
        false,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    assert_eq!(
        render_snapshot.pane_snapshots[0].cursor_snapshot.shape,
        None
    );
    assert_eq!(
        get_cursor_style(&render_snapshot),
        Some(CursorStyle::UserDefault)
    );
}

#[test]
fn cursor_style_is_none_without_a_focused_terminal_pane() {
    let mut render_snapshot = build_content_render_snapshot(
        Grid::build_blank(4, 38, TermStyle::default()),
        build_cell_rect(0, 1, 40, 6),
        false,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    // No focused pane: no cursor style.
    let focused_pane_id = render_snapshot.client_snapshot.focused_pane_id.take();
    assert_eq!(get_cursor_style(&render_snapshot), None);

    // A focused pane with no grid gives no cursor style.
    render_snapshot.client_snapshot.focused_pane_id = focused_pane_id;
    render_snapshot.pane_snapshots[0].terminal_grid_view = None;
    assert_eq!(get_cursor_style(&render_snapshot), None);
}

#[test]
fn hidden_cursor_places_nothing() {
    let mut render_snapshot = build_content_render_snapshot(
        Grid::build_blank(4, 38, TermStyle::default()),
        build_cell_rect(0, 1, 40, 6),
        false,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    render_snapshot.pane_snapshots[0].cursor_snapshot.is_visible = false;
    assert_eq!(get_whole_viewport_cursor_position(&render_snapshot), None);
}

#[test]
fn a_scrolled_back_view_places_no_cursor() {
    // The app's cursor is visible, but the view is scrolled into history: the
    // live cursor cell is off-screen and no hardware cursor is placed.
    let mut render_snapshot = build_content_render_snapshot(
        Grid::build_blank(4, 38, TermStyle::default()),
        build_cell_rect(0, 1, 40, 6),
        false,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    assert!(render_snapshot.pane_snapshots[0].cursor_snapshot.is_visible);
    render_snapshot.pane_snapshots[0]
        .terminal_grid_view
        .as_mut()
        .unwrap()
        .view_row_offset = 3;
    assert_eq!(get_whole_viewport_cursor_position(&render_snapshot), None);
}

#[test]
fn no_focused_pane_places_no_cursor() {
    let pane_id = PaneId::new();
    let render_snapshot = build_render_snapshot(
        "s",
        &[("t", true)],
        &[(pane_id, build_cell_rect(0, 1, 40, 6), true)],
        None,
        LockMode::Normal,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    assert_eq!(get_whole_viewport_cursor_position(&render_snapshot), None);
}

#[test]
fn a_focused_pane_with_no_grid_places_no_cursor() {
    // A visible focused pane with a visible cursor but no grid places no cursor.
    let pane_id = PaneId::new();
    let render_snapshot = build_render_snapshot(
        "s",
        &[("t", true)],
        &[(pane_id, build_cell_rect(0, 1, 40, 6), true)],
        Some(pane_id),
        LockMode::Normal,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    assert_eq!(render_snapshot.pane_snapshots[0].terminal_grid_view, None);
    assert!(render_snapshot.pane_snapshots[0].cursor_snapshot.is_visible);
    assert_eq!(get_whole_viewport_cursor_position(&render_snapshot), None);
}

#[test]
fn invisible_focused_pane_places_no_cursor() {
    // Focused pane suppressed / hidden (no content rect): nowhere to place it.
    let pane_id = PaneId::new();
    let render_snapshot = build_render_snapshot(
        "s",
        &[("t", true)],
        &[(pane_id, build_cell_rect(0, 1, 40, 6), false)],
        Some(pane_id),
        LockMode::Normal,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    assert_eq!(get_whole_viewport_cursor_position(&render_snapshot), None);
}

#[test]
fn cursor_follows_focus_and_never_leaks_to_unfocused_panes() {
    let left_pane_id = PaneId::new();
    let right_pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "s",
        &[("t", true)],
        &[
            (left_pane_id, build_cell_rect(0, 1, 20, 6), true),
            (right_pane_id, build_cell_rect(20, 1, 20, 6), true),
        ],
        Some(right_pane_id),
        LockMode::Normal,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    // Both panes carry a grid and a visible cursor at their own content origin.
    for pane_snapshot in &mut render_snapshot.pane_snapshots {
        pane_snapshot.terminal_grid_view = Some(GridView::from_grid(
            &Grid::build_blank(4, 18, TermStyle::default()),
            0,
        ));
    }

    // Focused on the right pane (content origin (21,2)): the cursor sits in
    // it, never in the left pane.
    assert_eq!(
        get_whole_viewport_cursor_position(&render_snapshot),
        Some(Position::new(21, 2))
    );

    // Refocus the left pane (content origin (1,2)): the cursor jumps there.
    render_snapshot.client_snapshot.focused_pane_id = Some(left_pane_id);
    assert_eq!(
        get_whole_viewport_cursor_position(&render_snapshot),
        Some(Position::new(1, 2))
    );
}

#[test]
fn cursor_style_follows_focus_between_panes() {
    // The vim pane is in insert mode (it asked for a blinking bar); the shell
    // pane asked for nothing. The style belongs to the outer terminal, not to a
    // pane's cells: moving focus reports the newly focused pane's style, and
    // focusing the shell drops vim's bar.
    let vim_pane_id = PaneId::new();
    let shell_pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "s",
        &[("t", true)],
        &[
            (vim_pane_id, build_cell_rect(0, 1, 20, 6), true),
            (shell_pane_id, build_cell_rect(20, 1, 20, 6), true),
        ],
        Some(vim_pane_id),
        LockMode::Normal,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    for pane_snapshot in &mut render_snapshot.pane_snapshots {
        pane_snapshot.terminal_grid_view = Some(GridView::from_grid(
            &Grid::build_blank(4, 18, TermStyle::default()),
            0,
        ));
    }
    render_snapshot.pane_snapshots[0].cursor_snapshot.shape = Some(CursorShape::Bar);
    render_snapshot.pane_snapshots[0]
        .cursor_snapshot
        .is_blinking = true;
    render_snapshot.pane_snapshots[1].cursor_snapshot.shape = None;

    assert_eq!(
        get_cursor_style(&render_snapshot),
        Some(CursorStyle::Shaped {
            shape: CursorShape::Bar,
            is_blinking: true
        })
    );

    render_snapshot.client_snapshot.focused_pane_id = Some(shell_pane_id);
    assert_eq!(
        get_cursor_style(&render_snapshot),
        Some(CursorStyle::UserDefault)
    );
}

/// A snapshot whose active tab has no room for any pane: every slot suppressed
/// and `is_every_pane_suppressed` set, as the layout solver produces on a
/// too-small tab.
pub(crate) fn build_too_small_render_snapshot(viewport_size: Size) -> RenderSnapshot {
    let pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[(pane_id, build_cell_rect(0, 1, 40, 6), false)],
        Some(pane_id),
        LockMode::Normal,
        viewport_size,
    );
    render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .is_every_pane_suppressed = true;
    render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots[0]
        .is_suppressed = true;
    render_snapshot
}

#[test]
fn too_small_overlay_shown_when_all_suppressed() {
    let render_snapshot = build_too_small_render_snapshot(Size {
        column_count: 60,
        row_count: 10,
    });
    let render_buffer = render_test_snapshot(&render_snapshot, 60, 10);

    // Centered on the middle row (10/2 = 5); the 35-wide message is horizontally
    // centered, starting at col (60-35)/2 = 12, and drawn bold.
    assert_eq!(
        format_rendered_row_text(&render_buffer, 5),
        format!(
            "{}Terminal too small — enlarge window{}",
            " ".repeat(12),
            " ".repeat(13)
        )
    );
    assert_eq!(render_buffer[(12, 5)].modifier, Modifier::BOLD);
}

#[test]
fn too_small_overlay_replaces_tabline_and_panes() {
    let render_snapshot = build_too_small_render_snapshot(Size {
        column_count: 60,
        row_count: 10,
    });
    let render_buffer = render_test_snapshot(&render_snapshot, 60, 10);

    // The overlay owns row 5 alone. Every other row is blank: no tabline, no
    // statusline, and no pane border anywhere.
    for row_index in (0..10).filter(|row_index| *row_index != 5) {
        assert_eq!(
            format_rendered_row_text(&render_buffer, row_index),
            " ".repeat(60),
            "row {row_index}"
        );
    }
}

#[test]
fn too_small_frame_places_no_cursor() {
    // Every pane is suppressed (no content area): the overlay frame shows no
    // hardware cursor.
    let render_snapshot = build_too_small_render_snapshot(Size {
        column_count: 60,
        row_count: 10,
    });
    assert_eq!(get_whole_viewport_cursor_position(&render_snapshot), None);
}

#[test]
fn too_small_overlay_clips_on_narrow_screen() {
    // Viewport narrower than the 35-wide message: it clips to the width with no
    // panic and no write past the right edge.
    let render_snapshot = build_too_small_render_snapshot(Size {
        column_count: 10,
        row_count: 4,
    });
    let render_buffer = render_test_snapshot(&render_snapshot, 10, 4);

    // Centered on row 2; the message saturates to col 0 and shows its 10-cell
    // clipped prefix.
    assert_eq!(format_rendered_row_text(&render_buffer, 2), "Terminal t");
}

#[test]
fn small_and_zero_size_areas_are_safe() {
    let pane_id = PaneId::new();
    let tabline_column_count = 39;
    let render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[(
            pane_id,
            build_cell_rect(0, 1, tabline_column_count, 6),
            true,
        )],
        Some(pane_id),
        LockMode::Normal,
        Size {
            column_count: tabline_column_count,
            row_count: 1,
        },
    );

    // One row tall: only the tabline, no bottom row, no panic.
    let one_row_render_buffer = render_test_snapshot(&render_snapshot, tabline_column_count, 1);
    assert_eq!(
        format_rendered_row_text(&one_row_render_buffer, 0),
        format_session_shell_tabline(tabline_column_count)
    );

    // Widths narrower than the tabline content (the mode tag is 6 cells): the
    // right-aligned segment saturates to col 0 and clips instead of
    // underflowing, and it takes the row whole — no room is left for a tab.
    let mut locked_render_snapshot = render_snapshot.clone();
    locked_render_snapshot.client_snapshot.lock_mode = LockMode::Locked;
    for (column_count, expected_mode_tag) in [(1, " "), (2, " L"), (3, " LO"), (6, " LOCK ")] {
        assert_eq!(
            format_rendered_row_text(
                &render_test_snapshot(&locked_render_snapshot, column_count, 4),
                0
            ),
            expected_mode_tag,
            "column_count {column_count}"
        );
    }

    // Zero area: nothing drawn, no panic.
    assert_eq!(
        render_test_snapshot(&render_snapshot, 0, 0),
        Buffer::empty(RatatuiRect::new(0, 0, 0, 0))
    );
}

/// A letterbox snapshot: a client `viewport_size` larger than the `tab_size` middle
/// pane region, with one visible pane laid out from that region's origin.
fn build_letterbox_render_snapshot(
    pane_id: PaneId,
    viewport_size: Size,
    tab_size: Size,
) -> RenderSnapshot {
    let mut render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[(
            pane_id,
            build_cell_rect(0, 0, tab_size.column_count, tab_size.row_count),
            true,
        )],
        Some(pane_id),
        LockMode::Normal,
        viewport_size,
    );
    render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .solved_size = tab_size;
    render_snapshot
}

#[test]
fn larger_viewport_centers_layout_and_letterboxes_margin() {
    let pane_id = PaneId::new();
    let render_snapshot = build_letterbox_render_snapshot(
        pane_id,
        Size {
            column_count: 60,
            row_count: 12,
        },
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    let render_buffer = render_test_snapshot(&render_snapshot, 60, 12);

    // Effective 40x8 pane region centered in 60x12 → offset (10, 2).
    assert_eq!(render_buffer[(10, 2)].symbol(), "╭");
    assert_eq!(render_buffer[(49, 2)].symbol(), "╮");
    assert_eq!(render_buffer[(10, 9)].symbol(), "╰");

    // Chrome stays on outer rows, independent of centered pane geometry.
    assert_eq!(
        format_rendered_row_text(&render_buffer, 0),
        format_session_shell_tabline(60)
    );

    // Margin cells around the pane region carry dim letterbox fill.
    for (column_index, row_index) in [(30, 1), (9, 5), (50, 5), (30, 10)] {
        assert_eq!(
            render_buffer[(column_index, row_index)].symbol(),
            " ",
            "margin ({column_index},{row_index})"
        );
        assert_eq!(
            render_buffer[(column_index, row_index)].bg,
            Theme::default().letterbox_color,
            "margin ({column_index},{row_index})"
        );
    }

    // A cell inside the content rect keeps the default background: the fill
    // lands only in the margin, never over the layout.
    assert_eq!(render_buffer[(11, 3)].bg, Color::Reset);
}

#[test]
fn cursor_shifts_into_centered_content() {
    let pane_id = PaneId::new();
    let mut render_snapshot = build_letterbox_render_snapshot(
        pane_id,
        Size {
            column_count: 60,
            row_count: 12,
        },
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    render_snapshot.pane_snapshots[0].terminal_grid_view = Some(GridView::from_grid(
        &Grid::build_blank(4, 38, TermStyle::default()),
        0,
    ));
    render_snapshot.pane_snapshots[0].cursor_snapshot = CursorSnapshot {
        row_index: 2,
        column_index: 5,
        is_visible: true,
        is_blinking: false,
        shape: None,
    };

    // Content origin offset (10,2); pane inner origin (1,1) places to (11,3);
    // cursor row 2, col 5 lands at (16,5).
    assert_eq!(
        get_whole_viewport_cursor_position(&render_snapshot),
        Some(Position::new(16, 5))
    );
}

#[test]
fn a_pane_whose_content_rect_holds_no_cells_places_no_cursor() {
    // A pane box of two columns insets to a zero-width content rect and is
    // still marked is_visible: there is no cell inside it to put the cursor on.
    let pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[(pane_id, build_cell_rect(4, 5, 2, 1), true)],
        Some(pane_id),
        LockMode::Normal,
        Size {
            column_count: 40,
            row_count: 10,
        },
    );
    render_snapshot.pane_snapshots[0].terminal_grid_view = Some(GridView::from_grid(
        &Grid::build_blank(4, 1, TermStyle::default()),
        0,
    ));
    assert_eq!(
        render_snapshot
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .pane_slots[0]
            .content_rect
            .expect("the slot is visible")
            .size,
        Size {
            column_count: 0,
            row_count: 0
        }
    );

    assert_eq!(get_whole_viewport_cursor_position(&render_snapshot), None);
}

#[test]
fn letterbox_clips_to_a_buffer_smaller_than_the_area() {
    // A resize race can hand `render_frame` a frame geometry whose viewport
    // area is larger than the buffer. The letterbox fill clips to the buffer.
    let pane_id = PaneId::new();
    let render_snapshot = build_letterbox_render_snapshot(
        pane_id,
        Size {
            column_count: 60,
            row_count: 12,
        },
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    let mut render_buffer = Buffer::empty(RatatuiRect::new(0, 0, 30, 6));
    render_frame(
        &build_frame_geometry(
            &render_snapshot,
            &build_core_regions(60, 12),
            &ViewerChrome::default(),
            RatatuiRect::new(0, 0, 60, 12),
            &Theme::default(),
            &KeymapHints::default(),
        ),
        None,
        ImageRenderMode::Placeholder,
        &[],
        None,
        None,
        build_test_notification_view(&NotificationCenterEntries::default()),
        None,
        None,
        DrawnRows::Every,
        &mut render_buffer,
    );

    // No panic, and a margin cell inside the smaller buffer still got the
    // fill (row 0 is the tabline's: the probe is the margin band below it).
    assert_eq!(render_buffer[(0, 1)].bg, Theme::default().letterbox_color);
}

#[test]
fn an_area_smaller_than_the_committed_regions_letterboxes_nothing_below_it() {
    // A terminal shrink between the session's last viewport report and this
    // paint: the committed solve is for 60x12, the render area only 30x6. The
    // centered content rect reaches past the area's bottom and right.
    let pane_id = PaneId::new();
    let render_snapshot = build_letterbox_render_snapshot(
        pane_id,
        Size {
            column_count: 60,
            row_count: 12,
        },
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    let viewport_area = RatatuiRect::new(0, 0, 30, 6);
    let mut render_buffer = Buffer::empty(viewport_area);
    render_frame(
        &build_frame_geometry(
            &render_snapshot,
            &build_core_regions(60, 12),
            &ViewerChrome::default(),
            viewport_area,
            &Theme::default(),
            &KeymapHints::default(),
        ),
        None,
        ImageRenderMode::Placeholder,
        &[],
        None,
        None,
        build_test_notification_view(&NotificationCenterEntries::default()),
        None,
        None,
        DrawnRows::Every,
        &mut render_buffer,
    );

    // The content rect starts at column 10, row 2: the band left of it carries
    // the fill and the cells inside it do not.
    assert_eq!(render_buffer[(9, 5)].bg, Theme::default().letterbox_color);
    assert_eq!(render_buffer[(10, 5)].bg, Color::Reset);
}

#[test]
fn chrome_below_a_shrunk_buffer_is_skipped_not_panicked() {
    // Resize race: the snapshot's layout was solved for a taller frame than the
    // current buffer. Chrome rows (stack-header strips) laid out below the buffer
    // are skipped.
    let active_pane_id = PaneId::new();
    let collapsed_pane_id = PaneId::new();
    let column_count = 22;
    let mut render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[
            (active_pane_id, build_cell_rect(0, 3, column_count, 6), true),
            (
                collapsed_pane_id,
                build_cell_rect(0, 8, column_count, 1),
                false,
            ),
        ],
        Some(active_pane_id),
        LockMode::Normal,
        Size {
            column_count,
            row_count: 10,
        },
    );
    render_snapshot.pane_snapshots[1].pane_name = Some("logs".to_string());
    // A strip at row 8 — below a buffer only 5 rows tall.
    render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .stack_headers = vec![StackHeader {
        pane_id: collapsed_pane_id,
        header_rect: build_cell_rect(0, 8, column_count, 1),
        member_index: 1,
        member_count: 2,
    }];

    // Buffer shorter than the solved layout; the render area matches the buffer.
    let render_buffer = render_test_snapshot(&render_snapshot, column_count, 5);

    // No panic, and the strip laid out at row 8 wrote nothing: row 0 is the
    // tabline, row 3 the pane box's top border, row
    // 4 the hint row with only the button `[?]`, and the rest blank.
    assert_eq!(
        format_rendered_row_text(&render_buffer, 0),
        format_session_shell_tabline(column_count)
    );
    assert_eq!(
        format_rendered_row_text(&render_buffer, 1),
        " ".repeat(column_count as usize)
    );
    assert_eq!(
        format_rendered_row_text(&render_buffer, 2),
        " ".repeat(column_count as usize)
    );
    assert_eq!(
        format_rendered_row_text(&render_buffer, 3),
        format!("╭{}╮", "─".repeat(column_count as usize - 2))
    );
    assert_eq!(
        format_rendered_row_text(&render_buffer, 4),
        format!("{}[?]", " ".repeat(column_count as usize - 3))
    );
}

#[test]
fn equal_viewport_draws_no_letterbox() {
    let pane_id = PaneId::new();
    let render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[(pane_id, build_cell_rect(0, 1, 40, 6), true)],
        Some(pane_id),
        LockMode::Normal,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);

    // Effective size equals the viewport: the layout fills the frame and no
    // cell carries the letterbox background.
    // Rows 1 to 6 are the pane area; a bar row wears the surface color.
    for row_index in 1..7 {
        for column_index in 0..40 {
            assert_ne!(
                render_buffer[(column_index, row_index)].bg,
                Theme::default().letterbox_color,
                "cell ({column_index},{row_index})"
            );
        }
    }
}

#[test]
fn an_effective_size_larger_than_the_pane_area_draws_no_letterbox() {
    // A client smaller than the size the tab was solved for: the content rect
    // is clamped to the pane area. It fills the frame and no margin is left.
    let pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[(pane_id, build_cell_rect(0, 1, 40, 6), true)],
        Some(pane_id),
        LockMode::Normal,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .solved_size = Size {
        column_count: 80,
        row_count: 20,
    };
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);

    // The layout is not shifted, and no cell carries the letterbox fill.
    assert_eq!(render_buffer[(0, 1)].symbol(), "╭");
    assert_eq!(render_buffer[(39, 6)].symbol(), "╯");
    // Rows 1 to 6 are the pane area; a bar row wears the surface color.
    for row_index in 1..7 {
        for column_index in 0..40 {
            assert_ne!(
                render_buffer[(column_index, row_index)].bg,
                Theme::default().letterbox_color,
                "cell ({column_index},{row_index})"
            );
        }
    }
}

#[test]
fn an_odd_letterbox_margin_is_one_cell_wider_right_and_below() {
    // 41x9 centered in 60x12 splits 19 spare columns and 3 spare rows unevenly:
    // the halves round down, so the left margin is 9 and the right 10, the top
    // margin 1 row and the bottom 2.
    let pane_id = PaneId::new();
    let render_snapshot = build_letterbox_render_snapshot(
        pane_id,
        Size {
            column_count: 60,
            row_count: 12,
        },
        Size {
            column_count: 41,
            row_count: 9,
        },
    );
    let render_buffer = render_test_snapshot(&render_snapshot, 60, 12);

    // The pane box starts at (9, 1) and ends at (49, 9).
    assert_eq!(render_buffer[(9, 1)].symbol(), "╭");
    assert_eq!(render_buffer[(49, 1)].symbol(), "╮");
    assert_eq!(render_buffer[(49, 9)].symbol(), "╯");

    // Last margin column on the left, first on the right, and the first margin
    // row below the content.
    assert_eq!(render_buffer[(8, 5)].bg, Theme::default().letterbox_color);
    assert_eq!(render_buffer[(50, 5)].bg, Theme::default().letterbox_color);
    assert_eq!(render_buffer[(30, 10)].bg, Theme::default().letterbox_color);
    // The border column just inside the left margin keeps the default fill.
    assert_eq!(render_buffer[(9, 5)].bg, Color::Reset);
}

/// A non-default palette recolors every chrome element the theme names.
#[test]
fn a_custom_theme_recolors_the_chrome() {
    let left_pane_id = PaneId::new();
    let right_pane_id = PaneId::new();
    let column_count = 46;
    let left_pane_column_count = column_count / 2;
    let render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true), ("logs", false)],
        &[
            (
                left_pane_id,
                build_cell_rect(0, 1, left_pane_column_count, 6),
                true,
            ),
            (
                right_pane_id,
                build_cell_rect(
                    left_pane_column_count,
                    1,
                    column_count - left_pane_column_count,
                    6,
                ),
                true,
            ),
        ],
        Some(left_pane_id),
        LockMode::Locked,
        Size {
            column_count,
            row_count: 8,
        },
    );
    let custom_theme = Theme {
        ramp_start: (0xff, 0x00, 0x00),
        ramp_end: (0x00, 0x88, 0xff),
        dimmed_ramp_text_color: Color::Rgb(0x00, 0xff, 0x00),
        focused_border_color: Color::Rgb(0xff, 0x88, 0x00),
        unfocused_border_color: Color::Rgb(0x11, 0x22, 0x33),
        ..Theme::default()
    };
    let render_buffer = render_frame_to_buffer(
        &render_snapshot,
        &build_whole_viewport_regions(column_count, 8),
        &custom_theme,
        &KeymapHints::default(),
        ViewerChrome::default(),
    );

    // Borders take the theme's border colors.
    assert_eq!(render_buffer[(0, 1)].fg, Color::Rgb(0xff, 0x88, 0x00));
    assert_eq!(
        render_buffer[(column_count / 2, 1)].fg,
        Color::Rgb(0x11, 0x22, 0x33)
    );
    // The session name takes the custom bar text color, the mode tag the
    // ramp's far end, and the active tab's block its start.
    assert_eq!(render_buffer[(1, 0)].fg, Color::Rgb(0x00, 0xff, 0x00));
    assert_eq!(
        render_buffer[(column_count - 2, 0)].fg,
        Color::Rgb(0x00, 0x88, 0xff)
    );
    let tab_number_column = (0..column_count)
        .find(|&column_index| render_buffer[(column_index, 0)].symbol() == "1")
        .expect("tab number drawn");
    assert_eq!(
        render_buffer[(tab_number_column, 0)].fg,
        Color::Rgb(0xff, 0x00, 0x00)
    );
}

#[test]
fn overlapping_panes_draw_in_layout_order_last_wins() {
    // Two visible pane rects overlap: each slot in `pane_slots` paints over
    // the slots before it, for both the border and the pane content.
    let first_pane_id = PaneId::new();
    let second_pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[
            (first_pane_id, build_cell_rect(0, 1, 20, 6), true),
            (second_pane_id, build_cell_rect(15, 1, 20, 6), true),
        ],
        Some(first_pane_id),
        LockMode::Normal,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    let mut first_pane_grid = Grid::build_blank(4, 18, TermStyle::default());
    *first_pane_grid.get_cell_mut(0, 0).unwrap() =
        Cell::from_character('Z', 1, TermStyle::default());
    *first_pane_grid.get_cell_mut(0, 15).unwrap() =
        Cell::from_character('X', 1, TermStyle::default());
    render_snapshot.pane_snapshots[0].terminal_grid_view =
        Some(GridView::from_grid(&first_pane_grid, 0));
    let mut second_pane_grid = Grid::build_blank(4, 18, TermStyle::default());
    *second_pane_grid.get_cell_mut(0, 0).unwrap() =
        Cell::from_character('Y', 1, TermStyle::default());
    *second_pane_grid.get_cell_mut(0, 17).unwrap() =
        Cell::from_character('W', 1, TermStyle::default());
    render_snapshot.pane_snapshots[1].terminal_grid_view =
        Some(GridView::from_grid(&second_pane_grid, 0));
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);

    // The first pane's own corner (outside the second pane's rect) survives
    // untouched...
    assert_eq!(render_buffer[(0, 1)].symbol(), "╭");
    assert_eq!(render_buffer[(0, 1)].fg, Color::Rgb(0x00, 0xaf, 0xd7));
    assert_eq!(render_buffer[(0, 1)].modifier, Modifier::BOLD);
    // ...but the second pane (drawn second) overwrites the first pane's right
    // border at x=19, inside its own top-border row: the glyph and color are
    // the second pane's. The BOLD modifier stays: a ratatui `Style` with no
    // `add_modifier` patches the cell and clears no modifier already set.
    assert_eq!(render_buffer[(19, 1)].symbol(), "─");
    assert_eq!(render_buffer[(19, 1)].fg, Color::Rgb(0x58, 0x58, 0x58));
    assert_eq!(render_buffer[(19, 1)].modifier, Modifier::BOLD);

    // Content: each pane's own, non-overlapping cell keeps its own glyph...
    assert_eq!(render_buffer[(1, 2)].symbol(), "Z");
    assert_eq!(render_buffer[(33, 2)].symbol(), "W");
    // ...but in the overlap region (screen x=16..19) the second pane's cell
    // wins.
    assert_eq!(render_buffer[(16, 2)].symbol(), "Y");
}

/// The top border row of one `outer_column_count`-column tiled pane titled
/// `pane_title`, drawn at `(0, 1)` in an `outer_column_count x 8` viewport,
/// with the pointer on its top border when `is_handle_shown` is `true`.
fn render_tiled_pane_top_border(
    outer_column_count: u16,
    pane_title: &str,
    is_handle_shown: bool,
) -> String {
    let pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[(pane_id, build_cell_rect(0, 1, outer_column_count, 6), true)],
        Some(pane_id),
        LockMode::Normal,
        Size {
            column_count: outer_column_count,
            row_count: 8,
        },
    );
    render_snapshot.pane_snapshots[0].pane_name = Some(pane_title.to_string());
    let viewer_chrome = ViewerChrome {
        placement_handle_hover: is_handle_shown
            .then_some(PlacementHandleHover::TiledTopBorder { pane_id }),
        ..ViewerChrome::default()
    };
    let render_buffer =
        render_snapshot_with_viewer_chrome(&render_snapshot, viewer_chrome, outer_column_count, 8);
    format_rendered_row_text(&render_buffer, 1)
}

#[test]
fn a_top_border_hover_shows_the_handle_and_only_a_handle_hover_adds_the_outline_and_tint() {
    let theme = Theme::default();
    let pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[(pane_id, build_cell_rect(0, 1, 20, 6), true)],
        None,
        LockMode::Normal,
        Size {
            column_count: 20,
            row_count: 8,
        },
    );
    render_snapshot.pane_snapshots[0].pane_name = Some("user@host".to_string());
    let render_hovered_pane = |placement_handle_hover| {
        render_snapshot_with_viewer_chrome(
            &render_snapshot,
            ViewerChrome {
                hovered_pane_id: Some(pane_id),
                placement_handle_hover: Some(placement_handle_hover),
                ..ViewerChrome::default()
            },
            20,
            8,
        )
    };

    let top_border_buffer = render_hovered_pane(PlacementHandleHover::TiledTopBorder { pane_id });
    let handle_buffer = render_hovered_pane(PlacementHandleHover::TiledHandle { pane_id });

    for render_buffer in [&top_border_buffer, &handle_buffer] {
        assert_eq!(
            format_rendered_row_text(render_buffer, 1),
            "╭⠿⠿⠿ us… │ ─ ⧉ □ ✕ ╮"
        );
    }
    assert_eq!(top_border_buffer[(1, 1)].fg, theme.hover_border_color);
    assert_eq!(top_border_buffer[(5, 3)].bg, Color::Reset);
    assert_eq!(handle_buffer[(1, 1)].fg, theme.accent_color);
    assert_eq!(handle_buffer[(5, 3)].bg, Color::Rgb(0x3a, 0x3a, 0x3a));
}

#[test]
fn a_shown_tiled_handle_and_the_title_take_separate_top_border_cells() {
    assert_eq!(
        render_tiled_pane_top_border(20, "user@host", false),
        "╭─── user@host ────╮"
    );
    assert_eq!(
        render_tiled_pane_top_border(20, "user@host", true),
        "╭⠿⠿⠿ us… │ ─ ⧉ □ ✕ ╮"
    );
}

#[test]
fn a_zoomed_tiled_pane_tags_its_label_and_cuts_the_title_before_the_tag() {
    let render_top_border = |outer_column_count: u16, pane_title: &str, is_zoomed: bool| {
        let pane_id = PaneId::new();
        let mut render_snapshot = build_render_snapshot(
            "sess",
            &[("shell", true)],
            &[(pane_id, build_cell_rect(0, 1, outer_column_count, 6), true)],
            Some(pane_id),
            LockMode::Normal,
            Size {
                column_count: outer_column_count,
                row_count: 8,
            },
        );
        render_snapshot.pane_snapshots[0].pane_name =
            (!pane_title.is_empty()).then(|| pane_title.to_string());
        if is_zoomed {
            render_snapshot
                .session_snapshot
                .active_tab_snapshot
                .layout_area
                .layout_mode = LayoutMode::Fullscreen {
                focused_pane_id: pane_id,
            };
        }
        let render_buffer = render_snapshot_with_viewer_chrome(
            &render_snapshot,
            ViewerChrome::default(),
            outer_column_count,
            8,
        );
        format_rendered_row_text(&render_buffer, 1)
    };

    // The label cells are the pane width less 6: 24, 16, 14 and 13 here.
    for (outer_column_count, pane_title, is_zoomed, expected_top_border) in [
        (30, "vim", false, format!("╭─── vim {}╮", "─".repeat(20))),
        (
            30,
            "vim",
            true,
            format!("╭─── vim [fullscreen] {}╮", "─".repeat(7)),
        ),
        (22, "vim", true, "╭─── … [fullscreen] ─╮".to_string()),
        (20, "vim", true, "╭─── [fullscreen] ─╮".to_string()),
        (19, "vim", true, format!("╭─── vim {}╮", "─".repeat(9))),
        (
            30,
            "",
            true,
            format!("╭─── [fullscreen] {}╮", "─".repeat(11)),
        ),
    ] {
        assert_eq!(
            render_top_border(outer_column_count, pane_title, is_zoomed),
            expected_top_border,
            "{outer_column_count} columns, title {pane_title:?}, zoomed: {is_zoomed}"
        );
    }
}

#[test]
fn a_tiled_pane_too_narrow_for_its_title_keeps_its_handle() {
    for (outer_column_count, is_handle_shown, expected_top_border) in [
        (4, true, "╭──╮"),
        (5, false, "╭───╮"),
        (5, true, "╭⠿⠿⠿╮"),
        (6, true, "╭⠿⠿⠿─╮"),
        (7, true, "╭⠿⠿⠿──╮"),
        (8, false, "╭─── …─╮"),
        (8, true, "╭⠿⠿⠿ …─╮"),
    ] {
        assert_eq!(
            render_tiled_pane_top_border(outer_column_count, "user@host", is_handle_shown),
            expected_top_border,
            "{outer_column_count} columns, handle shown: {is_handle_shown}"
        );
    }
}

#[test]
fn a_shown_tiled_handle_leaves_a_wide_character_title_whole() {
    assert_eq!(
        render_tiled_pane_top_border(14, "世界", true),
        "╭⠿⠿⠿ 世 界  ───╮"
    );
    assert_eq!(render_tiled_pane_top_border(9, "世界", true), "╭⠿⠿⠿ … ─╮");
}

#[test]
fn a_shown_handle_of_an_open_stack_member_leaves_its_title_and_the_header_above_whole() {
    let collapsed_pane_id = PaneId::new();
    let open_pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[
            (collapsed_pane_id, build_cell_rect(0, 1, 30, 1), false),
            (open_pane_id, build_cell_rect(0, 2, 30, 5), true),
        ],
        Some(open_pane_id),
        LockMode::Normal,
        Size {
            column_count: 30,
            row_count: 8,
        },
    );
    render_snapshot.pane_snapshots[0].pane_name = Some("nvim".to_string());
    render_snapshot.pane_snapshots[1].pane_name = Some("/work/koshi".to_string());
    render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .stack_headers = vec![StackHeader {
        pane_id: collapsed_pane_id,
        header_rect: build_cell_rect(0, 1, 30, 1),
        member_index: 0,
        member_count: 2,
    }];
    let viewer_chrome = ViewerChrome {
        placement_handle_hover: Some(PlacementHandleHover::TiledTopBorder {
            pane_id: open_pane_id,
        }),
        ..ViewerChrome::default()
    };

    let render_buffer = render_snapshot_with_viewer_chrome(&render_snapshot, viewer_chrome, 30, 8);

    assert_eq!(
        format_rendered_row_text(&render_buffer, 1),
        format!("▸ nvim{}[1/2]", " ".repeat(19))
    );
    assert_eq!(
        format_rendered_row_text(&render_buffer, 2),
        "╭⠿⠿⠿ /work/koshi ─ │ ─ ⧉ □ ✕ ╮"
    );
}

#[test]
fn pane_placement_mode_keeps_pane_and_stack_titles_visible() {
    let active_pane_id = PaneId::new();
    let collapsed_pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[
            (active_pane_id, build_cell_rect(0, 3, 40, 4), true),
            (collapsed_pane_id, build_cell_rect(0, 1, 40, 1), false),
        ],
        Some(active_pane_id),
        LockMode::Normal,
        Size {
            column_count: 60,
            row_count: 8,
        },
    );
    render_snapshot.pane_snapshots[0].pane_name = Some(String::from("/work/koshi"));
    render_snapshot.pane_snapshots[1].pane_name = Some(String::from("nvim"));
    render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .stack_headers = vec![StackHeader {
        pane_id: collapsed_pane_id,
        header_rect: build_cell_rect(0, 1, 40, 1),
        member_index: 1,
        member_count: 2,
    }];

    let normal_buffer = render_test_snapshot(&render_snapshot, 60, 8);
    let placement_viewer_chrome = ViewerChrome {
        is_pane_placement_visible: true,
        ..ViewerChrome::default()
    };
    let placement_buffer =
        render_snapshot_with_viewer_chrome(&render_snapshot, placement_viewer_chrome, 60, 8);

    let expected_pane_border_text =
        format!("╭─── /work/koshi {}╮{}", "─".repeat(22), " ".repeat(20));
    let expected_stack_header_text = format!("▸ nvim{}[2/2]{}", " ".repeat(29), " ".repeat(20));
    assert_eq!(
        format_rendered_row_text(&normal_buffer, 3),
        expected_pane_border_text
    );
    assert_eq!(
        format_rendered_row_text(&normal_buffer, 1),
        expected_stack_header_text
    );
    assert_eq!(
        format_rendered_row_text(&placement_buffer, 3),
        expected_pane_border_text
    );
    assert_eq!(
        format_rendered_row_text(&placement_buffer, 1),
        expected_stack_header_text
    );
}

#[test]
fn a_title_wider_than_the_box_is_clipped_short_of_the_corners() {
    // A 10-wide box gives the title four cells: it starts after the three
    // handle cells and stops two short of the box width, so ` abcdefghij `
    // shows as ` abc` and the dash before the top-right corner stays.
    let pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[(pane_id, build_cell_rect(0, 1, 10, 6), true)],
        Some(pane_id),
        LockMode::Normal,
        Size {
            column_count: 10,
            row_count: 8,
        },
    );
    render_snapshot.pane_snapshots[0].pane_name = Some("abcdefghij".to_string());
    let render_buffer = render_test_snapshot(&render_snapshot, 10, 8);

    assert_eq!(format_rendered_row_text(&render_buffer, 1), "╭─── ab…─╮");
}

#[test]
fn an_empty_pane_title_leaves_the_top_border_whole() {
    let pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[(pane_id, build_cell_rect(0, 1, 40, 6), true)],
        Some(pane_id),
        LockMode::Normal,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    render_snapshot.pane_snapshots[0].pane_name = Some(String::new());
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);

    assert_eq!(
        format_rendered_row_text(&render_buffer, 1),
        format!("╭{}╮", "─".repeat(38))
    );
}

#[test]
fn orphan_pane_slot_with_no_matching_snapshot_draws_border_only() {
    // A slot can name a pane id absent from `pane_snapshots` (the pane exited
    // between the layout solve and the snapshot build): the border still
    // draws with no title, and the content area stays blank.
    let pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[(pane_id, build_cell_rect(0, 1, 40, 6), true)],
        Some(pane_id),
        LockMode::Normal,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    render_snapshot.pane_snapshots.clear();
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);

    assert_eq!(
        format_rendered_row_text(&render_buffer, 1),
        format!("╭{}╮", "─".repeat(38))
    );
    assert_eq!(
        format_rendered_row_text(&render_buffer, 2),
        format!("│{}│", " ".repeat(38))
    );
}

#[test]
fn cursor_position_with_focused_pane_absent_from_layout_returns_none() {
    // The focused pane still has a `PaneSnapshot` in `pane_snapshots`, but its
    // slot is gone from `pane_slots` this frame: the slot lookup finds nothing.
    let visible_pane_id = PaneId::new();
    let orphaned_pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[
            (visible_pane_id, build_cell_rect(0, 1, 20, 6), true),
            (orphaned_pane_id, build_cell_rect(20, 1, 20, 6), true),
        ],
        Some(orphaned_pane_id),
        LockMode::Normal,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots
        .retain(|pane_slot| pane_slot.pane_id != orphaned_pane_id);
    // The orphaned pane carries a grid and a visible cursor.
    render_snapshot.pane_snapshots[1].terminal_grid_view = Some(GridView::from_grid(
        &Grid::build_blank(4, 18, TermStyle::default()),
        0,
    ));
    assert_eq!(get_whole_viewport_cursor_position(&render_snapshot), None);
}

#[test]
fn a_visible_slot_with_no_content_rect_places_no_cursor() {
    // `is_visible` and `content_rect` are separate fields. A slot that says it
    // is visible but carries no content rect places no cursor.
    let mut render_snapshot = build_content_render_snapshot(
        Grid::build_blank(4, 38, TermStyle::default()),
        build_cell_rect(0, 1, 40, 6),
        false,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots[0]
        .content_rect = None;
    assert!(
        render_snapshot
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .pane_slots[0]
            .is_visible
    );
    assert!(render_snapshot.pane_snapshots[0].cursor_snapshot.is_visible);
    assert_eq!(get_whole_viewport_cursor_position(&render_snapshot), None);
}

#[test]
fn a_slot_whose_pane_snapshot_is_gone_places_no_cursor() {
    // The focused pane still has a visible slot with a content rect, but the
    // frame carries no pane snapshot for it: no cursor is placed.
    let mut render_snapshot = build_content_render_snapshot(
        Grid::build_blank(4, 38, TermStyle::default()),
        build_cell_rect(0, 1, 40, 6),
        false,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    render_snapshot.pane_snapshots.clear();
    // Every guard before the pane lookup passes: the slot is there, visible,
    // and carries a content rect.
    assert!(
        render_snapshot
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .pane_slots[0]
            .is_visible
    );
    assert_eq!(
        render_snapshot
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .pane_slots[0]
            .content_rect,
        Some(build_cell_rect(1, 2, 38, 4))
    );
    assert_eq!(get_whole_viewport_cursor_position(&render_snapshot), None);
}

#[test]
fn cursor_style_is_none_when_the_focused_pane_has_no_snapshot() {
    // The focused id names a pane the frame carries no content for: no cursor
    // style.
    let mut render_snapshot = build_content_render_snapshot(
        Grid::build_blank(4, 38, TermStyle::default()),
        build_cell_rect(0, 1, 40, 6),
        false,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    render_snapshot.pane_snapshots.clear();
    assert_eq!(get_cursor_style(&render_snapshot), None);
}

#[test]
fn one_by_one_viewport_draws_without_panicking() {
    // The smallest non-zero area draws without a panic. The mode tag takes the
    // whole 1-cell row and leaves no room for the tab strip: the single cell
    // is the mode block's clipped leading cell, a space.
    let pane_id = PaneId::new();
    let render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[(pane_id, build_cell_rect(0, 1, 40, 6), true)],
        Some(pane_id),
        LockMode::Normal,
        Size {
            column_count: 1,
            row_count: 1,
        },
    );
    let render_buffer = render_test_snapshot(&render_snapshot, 1, 1);

    assert_eq!(render_buffer[(0, 0)].symbol(), " ");
}

// ============================================================================
// Drawing the highlight
// ============================================================================

/// `build_content_render_snapshot` of `grid` with `row_spans` highlighted.
/// Each span is `(row, first column, last column)`, both columns inclusive.
fn build_highlighted_render_snapshot(
    grid: Grid,
    row_spans: Vec<(u16, u16, u16)>,
) -> RenderSnapshot {
    let mut render_snapshot = build_content_render_snapshot(
        grid,
        build_cell_rect(0, 1, 40, 6),
        false,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    render_snapshot.pane_snapshots[0].selection_spans = Some(SelectionSpans { row_spans });
    render_snapshot
}

/// A grid whose row 0 reads `abcdef`.
fn build_abcdef_grid() -> Grid {
    let mut grid = Grid::build_blank(4, 38, TermStyle::default());
    for (column_index, character) in "abcdef".chars().enumerate() {
        *grid.get_cell_mut(0, column_index as u16).unwrap() =
            Cell::from_character(character, 1, TermStyle::default());
    }
    grid
}

#[test]
fn highlighted_cells_are_drawn_in_reverse_and_the_rest_are_not() {
    // Highlight columns 1..=3 of row 0: `bcd` of `abcdef`.
    let render_snapshot = build_highlighted_render_snapshot(build_abcdef_grid(), vec![(0, 1, 3)]);
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);

    // Content origin is (1, 2): the one-cell border offsets it.
    assert_eq!(
        render_buffer[(1, 2)].modifier,
        Modifier::empty(),
        "`a` is outside the highlight"
    );
    for column_index in 2..=4 {
        assert_eq!(
            render_buffer[(column_index, 2)].modifier,
            Modifier::REVERSED,
            "column {column_index} is highlighted"
        );
    }
    assert_eq!(
        render_buffer[(5, 2)].modifier,
        Modifier::empty(),
        "`e` is past the highlight"
    );
}

#[test]
fn a_pane_with_no_highlight_draws_nothing_in_reverse() {
    let render_snapshot = build_content_render_snapshot(
        build_abcdef_grid(),
        build_cell_rect(0, 1, 40, 6),
        false,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);

    for column_index in 1..=6 {
        assert_eq!(
            render_buffer[(column_index, 2)].modifier,
            Modifier::empty(),
            "column {column_index}"
        );
    }
}

#[test]
fn a_highlight_span_that_ends_before_it_starts_highlights_nothing() {
    // A span is `(row, first column, last column)`, both inclusive. `(0, 3, 1)`
    // names an empty range, and no cell on the row is drawn in reverse.
    let render_snapshot = build_highlighted_render_snapshot(build_abcdef_grid(), vec![(0, 3, 1)]);
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);

    for column_index in 1..=6 {
        assert_eq!(
            render_buffer[(column_index, 2)].modifier,
            Modifier::empty(),
            "column {column_index}"
        );
    }
}

#[test]
fn only_the_highlighted_row_is_reversed() {
    let mut grid = build_abcdef_grid();
    for (column_index, character) in "ghijkl".chars().enumerate() {
        *grid.get_cell_mut(1, column_index as u16).unwrap() =
            Cell::from_character(character, 1, TermStyle::default());
    }
    // Row 1 is highlighted; row 0 is not.
    let render_snapshot = build_highlighted_render_snapshot(grid, vec![(1, 0, 2)]);
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);

    assert_eq!(
        render_buffer[(1, 2)].modifier,
        Modifier::empty(),
        "row 0 is untouched"
    );
    assert_eq!(
        render_buffer[(1, 3)].modifier,
        Modifier::REVERSED,
        "row 1 is highlighted"
    );
}

#[test]
fn highlighting_a_cell_that_is_already_reverse_swaps_it_back() {
    // The highlight combines with the cell's own reverse by exclusive-or: a
    // reversed cell under the highlight draws unreversed.
    let mut grid = Grid::build_blank(4, 38, TermStyle::default());
    let mut reversed_style = TermStyle::default();
    reversed_style.set_reverse(true);
    *grid.get_cell_mut(0, 0).unwrap() = Cell::from_character('a', 1, reversed_style);
    let render_snapshot = build_highlighted_render_snapshot(grid, vec![(0, 0, 0)]);
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);

    assert_eq!(
        render_buffer[(1, 2)].modifier,
        Modifier::empty(),
        "already-reverse text highlighted swaps back to normal"
    );
}

#[test]
fn a_highlight_under_screen_wide_reverse_video_swaps_back() {
    // DECSCNM reverses the whole screen; a highlight on top of it swaps those
    // cells back, by the same exclusive-or.
    let mut render_snapshot = build_content_render_snapshot(
        build_abcdef_grid(),
        build_cell_rect(0, 1, 40, 6),
        true,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    render_snapshot.pane_snapshots[0].selection_spans = Some(SelectionSpans {
        row_spans: vec![(0, 0, 1)],
    });
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);

    assert_eq!(
        render_buffer[(1, 2)].modifier,
        Modifier::empty(),
        "highlighted, so swapped back out of the screen-wide reverse"
    );
    assert_eq!(
        render_buffer[(3, 2)].modifier,
        Modifier::REVERSED,
        "not highlighted, so still reverse from DECSCNM"
    );
}

#[test]
fn a_highlight_span_wider_than_the_grid_draws_only_real_cells() {
    // A span naming columns past the grid's width cannot paint outside it.
    let render_snapshot = build_highlighted_render_snapshot(build_abcdef_grid(), vec![(0, 0, 200)]);
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);

    // The pane's content is 38 wide from x=1, so x=38 is its last column.
    assert_eq!(render_buffer[(38, 2)].modifier, Modifier::REVERSED);
    // The border column past it keeps the focused border's own bold style.
    assert_eq!(render_buffer[(39, 2)].modifier, Modifier::BOLD);
    assert_eq!(render_buffer[(39, 2)].symbol(), "│");
}

#[test]
fn mode_indicator_joins_active_mode_labels() {
    // Plain mode with the mouse ungrabbed reads nothing; mouse-select alone reads
    // SELECT; locked and grabbing reads both, joined by ` · `.
    assert_eq!(build_mode_tags(LockMode::Normal, false, None), "");
    assert_eq!(build_mode_tags(LockMode::Normal, true, None), "SELECT");
    assert_eq!(
        build_mode_tags(LockMode::Locked, true, None),
        "LOCK · SELECT"
    );
}

#[test]
fn the_mode_indicator_names_every_lock_mode() {
    assert_eq!(build_mode_tags(LockMode::Normal, false, None), "");
    assert_eq!(build_mode_tags(LockMode::Locked, false, None), "LOCK");
    assert_eq!(
        build_mode_tags(LockMode::PanePlacement, false, None),
        "PLACE PANE"
    );
    assert_eq!(
        build_mode_tags(LockMode::PaneMoveChoice, false, None),
        "MOVE"
    );
    assert_eq!(
        build_mode_tags(LockMode::FloatingPaneMove, false, None),
        "MOVE FLOAT"
    );

    // Every non-plain mode joins the mouse-select mode tag the same way.
    assert_eq!(
        build_mode_tags(LockMode::PanePlacement, true, None),
        "PLACE PANE · SELECT"
    );
    assert_eq!(
        build_mode_tags(LockMode::FloatingPaneMove, true, None),
        "MOVE FLOAT · SELECT"
    );
}

#[test]
fn mode_indicator_puts_the_reconnecting_tag_first() {
    let reconnecting = Some(LinkTag::Reconnecting(Reconnecting {
        attempt: 3,
        retry_in_seconds: Some(8),
    }));
    let dialing = Some(LinkTag::Reconnecting(Reconnecting {
        attempt: 3,
        retry_in_seconds: None,
    }));

    // A reconnecting client in plain mode reads the link mode tag,
    // and the tag carries the dial it waits for and the seconds left before it.
    assert_eq!(
        build_mode_tags(LockMode::Normal, false, reconnecting),
        "RECONNECTING (attempt 3, retry in 8s)"
    );

    // While that dial runs, the tag reads `dialing` instead of the seconds.
    assert_eq!(
        build_mode_tags(LockMode::Normal, false, dialing),
        "RECONNECTING (attempt 3, dialing)"
    );

    // Reconnecting while locked and grabbing puts the link mode tag ahead of both.
    assert_eq!(
        build_mode_tags(LockMode::Locked, true, reconnecting),
        "RECONNECTING (attempt 3, retry in 8s) · LOCK · SELECT"
    );
    assert_eq!(
        build_mode_tags(LockMode::Locked, true, dialing),
        "RECONNECTING (attempt 3, dialing) · LOCK · SELECT"
    );

    // A redial that joined again reads `RECONNECTED` first.
    assert_eq!(
        build_mode_tags(
            LockMode::Normal,
            false,
            Some(LinkTag::Linked(LinkedTag::Reconnected))
        ),
        "RECONNECTED"
    );
    assert_eq!(
        build_mode_tags(
            LockMode::Locked,
            true,
            Some(LinkTag::Linked(LinkedTag::Reconnected))
        ),
        "RECONNECTED · LOCK · SELECT"
    );

    // Input with no answer reads its wait in the same place.
    let no_answer = Some(LinkTag::Linked(LinkedTag::NoAnswer { waited_seconds: 5 }));
    assert_eq!(
        build_mode_tags(LockMode::Normal, false, no_answer),
        "no answer for 5s"
    );
    assert_eq!(
        build_mode_tags(LockMode::Locked, true, no_answer),
        "no answer for 5s · LOCK · SELECT"
    );
}

#[test]
fn text_width_counts_display_cells_not_bytes_or_chars() {
    // Chrome text is placed in terminal cells: measuring uses display
    // width. "漢字" is 2 chars and 6 bytes but occupies 4 cells; an emoji is
    // 1 char and 4 bytes but occupies 2; a combining mark adds none.
    assert_eq!(get_text_width("漢字"), 4);
    assert_eq!(get_text_width("🦀"), 2);
    assert_eq!(
        get_text_width("e\u{0301}"),
        1,
        "e + combining acute is one cell"
    );
    assert_eq!(get_text_width(""), 0);

    // Past `u16::MAX` cells the count is held there, which every width
    // comparison reads as wider than the row.
    let oversized_text = "x".repeat(usize::from(u16::MAX) + 64);
    assert_eq!(get_text_width(&oversized_text), u16::MAX);
}

#[test]
fn line_width_sums_span_display_cells_and_saturates() {
    // Spans add up in display cells, and styles never change the count.
    let mixed_width_line = Line::from(vec![
        Span::styled("漢字", Style::default().fg(Color::Red)),
        Span::raw("🦀"),
        Span::raw("e\u{0301}"),
    ]);
    assert_eq!(get_line_width(&mixed_width_line), 7);
    assert_eq!(get_line_width(&Line::from("")), 0);

    // Two spans that together pass `u16::MAX` cells are held at `u16::MAX`,
    // never wrapped to a small number that would read as fitting.
    let half_width_text = "x".repeat(usize::from(u16::MAX));
    let oversized_line = Line::from(vec![
        Span::raw(half_width_text.clone()),
        Span::raw(half_width_text),
    ]);
    assert_eq!(get_line_width(&oversized_line), u16::MAX);
}

#[test]
fn text_width_counts_one_cell_for_each_halfwidth_katakana_sound_mark() {
    // `ｶﾞﾊﾟ`: 4 cells.
    let halfwidth_katakana_text = "\u{FF76}\u{FF9E}\u{FF8A}\u{FF9F}";
    assert_eq!(get_text_width(halfwidth_katakana_text), 4);
    // `ｶﾞ` then `x`: 3 cells.
    let marked_line = Line::from(vec![Span::raw("\u{FF76}\u{FF9E}"), Span::raw("x")]);
    assert_eq!(get_line_width(&marked_line), 3);
}

#[test]
fn text_width_counts_one_cell_for_the_khmer_sign_beyyal() {
    assert_eq!(get_text_width("\u{17D8}x"), 2);
    let khmer_line = Line::from(vec![Span::raw("\u{17D8}"), Span::raw("漢")]);
    assert_eq!(get_line_width(&khmer_line), 3);
}

#[test]
fn a_line_puts_each_grapheme_at_its_display_width_in_the_line_and_span_style() {
    let buffer_area = RatatuiRect::new(0, 0, 6, 1);
    let mut render_buffer = Buffer::empty(buffer_area);
    render_buffer.set_string(0, 0, "abcdef", Style::default());
    let khmer_line = Line::from(vec![
        Span::styled("\u{17D8}x", Style::default().bg(Color::Blue)),
        Span::raw("漢"),
    ])
    .style(Style::default().fg(Color::Red));

    set_line_clipped(&mut render_buffer, 0, 0, &khmer_line, 6);

    let row_cells: Vec<&str> = (0..6)
        .map(|column_index| render_buffer[(column_index, 0)].symbol())
        .collect();
    assert_eq!(row_cells, ["\u{17D8}", "x", "漢", " ", "e", "f"]);
    assert_eq!(render_buffer[(0, 0)].fg, Color::Red);
    assert_eq!(render_buffer[(0, 0)].bg, Color::Blue);
    assert_eq!(render_buffer[(2, 0)].fg, Color::Red);
    assert_eq!(render_buffer[(2, 0)].bg, Color::Reset);
}

#[test]
fn a_span_stops_at_its_first_grapheme_that_does_not_fit_and_the_next_span_takes_the_columns_left() {
    let buffer_area = RatatuiRect::new(0, 0, 4, 1);
    let mut render_buffer = Buffer::empty(buffer_area);
    render_buffer.set_string(0, 0, "wxyz", Style::default());
    let clipped_line = Line::from(vec![Span::raw("a漢c"), Span::raw("b")]);

    set_line_clipped(&mut render_buffer, 1, 0, &clipped_line, 2);

    let row_cells: Vec<&str> = (0..4)
        .map(|column_index| render_buffer[(column_index, 0)].symbol())
        .collect();
    assert_eq!(row_cells, ["w", "a", "b", "z"]);
}

#[test]
fn a_line_leaves_out_each_grapheme_that_holds_a_control_character_or_takes_no_column() {
    // `ESC` and `TAB` are control characters, and `U+200B` takes 0 columns.
    let buffer_area = RatatuiRect::new(0, 0, 4, 1);
    let mut render_buffer = Buffer::empty(buffer_area);
    let left_out_line = Line::from("a\u{1b}b\tc\u{200B}");

    set_line_clipped(&mut render_buffer, 0, 0, &left_out_line, 4);

    let row_cells: Vec<&str> = (0..4)
        .map(|column_index| render_buffer[(column_index, 0)].symbol())
        .collect();
    assert_eq!(row_cells, ["a", "b", "c", " "]);
    assert_eq!(get_line_width(&left_out_line), 3);
}

#[test]
fn a_line_on_a_row_outside_the_buffer_writes_nothing() {
    let buffer_area = RatatuiRect::new(0, 0, 4, 1);
    let mut render_buffer = Buffer::empty(buffer_area);

    set_line_clipped(&mut render_buffer, 0, 1, &Line::from("ab"), 4);

    assert_eq!(render_buffer, Buffer::empty(buffer_area));
}

#[test]
fn display_widths_force_only_a_glyph_ratatui_measures_at_another_width() {
    let buffer_area = RatatuiRect::new(0, 0, 8, 1);
    let mut previous_buffer = Buffer::empty(buffer_area);
    previous_buffer.set_string(0, 0, "abcdefgh", Style::default());
    let mut render_buffer = Buffer::empty(buffer_area);
    // ratatui places `U+17D8` in columns 0 to 2, `x` in column 3 and `漢` in
    // columns 4 and 5.
    render_buffer.set_string(0, 0, "\u{17D8}x漢", Style::default());

    apply_display_widths(buffer_area, DrawnRows::Every, &mut render_buffer);

    assert_eq!(render_buffer[(0, 0)].cell_width(), 1);
    assert_eq!(render_buffer[(4, 0)].diff_option, CellDiffOption::None);
    let written_cells: Vec<(u16, &str)> = previous_buffer
        .diff(&render_buffer)
        .into_iter()
        .map(|(column_index, _, written_cell)| (column_index, written_cell.symbol()))
        .collect();
    assert_eq!(
        written_cells,
        [
            (0, "\u{17D8}"),
            (1, " "),
            (2, " "),
            (3, "x"),
            (4, "漢"),
            (6, " "),
            (7, " ")
        ]
    );
}

/// A `60x12` client over the compiled-in regions, whose pane area starts at
/// row `1`, viewing a `40x8` tiled layout centered at `(10, 2)`. On top shows
/// one focused floating pane with outer rect `(9, 0)` `30x8` and content rect
/// `(10, 2)` `28x5`, whose `5x28` grid has its cursor at row `2`, column `5`.
/// Returns the frame and the floating pane id.
fn build_focused_floating_pane_render_snapshot() -> (RenderSnapshot, PaneId) {
    let tiled_pane_id = PaneId::new();
    let mut render_snapshot = build_letterbox_render_snapshot(
        tiled_pane_id,
        Size {
            column_count: 60,
            row_count: 12,
        },
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    let floating_slot_pane_id = PaneId::new();
    let floating_outer_rect = build_cell_rect(9, 0, 30, 8);
    render_snapshot
        .session_snapshot
        .floating_pane_slots
        .push(build_one_pane_floating_pane_slot(
            floating_slot_pane_id,
            floating_outer_rect,
            false,
        ));
    let mut floating_pane_snapshot = render_snapshot.pane_snapshots[0].clone();
    floating_pane_snapshot.pane_id = floating_slot_pane_id;
    floating_pane_snapshot.terminal_grid_view = Some(GridView::from_grid(
        &Grid::build_blank(5, 28, TermStyle::default()),
        0,
    ));
    floating_pane_snapshot.cursor_snapshot = CursorSnapshot {
        row_index: 2,
        column_index: 5,
        is_visible: true,
        is_blinking: false,
        shape: None,
    };
    render_snapshot.pane_snapshots.push(floating_pane_snapshot);
    render_snapshot.client_snapshot.focused_pane_id = Some(floating_slot_pane_id);
    (render_snapshot, floating_slot_pane_id)
}

/// The content snapshot of `pane_id` in `render_snapshot`, for in-place edits.
pub(crate) fn get_pane_snapshot_mut(
    render_snapshot: &mut RenderSnapshot,
    pane_id: PaneId,
) -> &mut PaneSnapshot {
    render_snapshot
        .pane_snapshots
        .iter_mut()
        .find(|pane_snapshot| pane_snapshot.pane_id == pane_id)
        .expect("the pane has a content snapshot")
}

/// The cursor cell [`get_cursor_position`] reports for `render_snapshot`
/// over the compiled-in regions of its client's viewport, with
/// `viewer_chrome`.
fn get_core_cursor_position(
    render_snapshot: &RenderSnapshot,
    viewer_chrome: ViewerChrome,
) -> Option<Position> {
    let viewport_area = build_viewport_area(render_snapshot);
    get_cursor_position(&build_frame_geometry(
        render_snapshot,
        &build_core_regions(viewport_area.width, viewport_area.height),
        &viewer_chrome,
        viewport_area,
        &Theme::default(),
        &KeymapHints::default(),
    ))
}

#[test]
fn a_focused_floating_panes_cursor_maps_from_its_content_cell_with_no_letterbox_offset() {
    let (render_snapshot, _floating_slot_pane_id) = build_focused_floating_pane_render_snapshot();

    // Content `(10, 2)` in the pane area starting at `(0, 1)` is screen
    // `(10, 3)`; row `2`, column `5` from there is `(15, 5)`.
    assert_eq!(
        get_core_cursor_position(&render_snapshot, ViewerChrome::default()),
        Some(Position::new(15, 5))
    );
}

#[test]
fn a_focused_floating_panes_cursor_is_clamped_to_its_last_content_cell() {
    let (mut render_snapshot, floating_slot_pane_id) =
        build_focused_floating_pane_render_snapshot();
    let cursor_snapshot =
        &mut get_pane_snapshot_mut(&mut render_snapshot, floating_slot_pane_id).cursor_snapshot;
    cursor_snapshot.row_index = 99;
    cursor_snapshot.column_index = 99;

    // Content `(10, 3)` `28x5` on screen ends at `(37, 7)`.
    assert_eq!(
        get_core_cursor_position(&render_snapshot, ViewerChrome::default()),
        Some(Position::new(37, 7))
    );
}

#[test]
fn a_focused_floating_pane_scrolled_back_hiding_its_cursor_or_without_a_grid_places_no_cursor() {
    let (mut scrolled_render_snapshot, floating_slot_pane_id) =
        build_focused_floating_pane_render_snapshot();
    get_pane_snapshot_mut(&mut scrolled_render_snapshot, floating_slot_pane_id)
        .terminal_grid_view
        .as_mut()
        .expect("grid view")
        .view_row_offset = 1;
    assert_eq!(
        get_core_cursor_position(&scrolled_render_snapshot, ViewerChrome::default()),
        None
    );

    let (mut hidden_render_snapshot, floating_slot_pane_id) =
        build_focused_floating_pane_render_snapshot();
    get_pane_snapshot_mut(&mut hidden_render_snapshot, floating_slot_pane_id)
        .cursor_snapshot
        .is_visible = false;
    assert_eq!(
        get_core_cursor_position(&hidden_render_snapshot, ViewerChrome::default()),
        None
    );

    let (mut gridless_render_snapshot, floating_slot_pane_id) =
        build_focused_floating_pane_render_snapshot();
    get_pane_snapshot_mut(&mut gridless_render_snapshot, floating_slot_pane_id)
        .terminal_grid_view = None;
    assert_eq!(
        get_core_cursor_position(&gridless_render_snapshot, ViewerChrome::default()),
        None
    );
}

#[test]
fn a_focused_floating_pane_places_no_cursor_while_pane_placement_shows() {
    let (render_snapshot, _floating_slot_pane_id) = build_focused_floating_pane_render_snapshot();

    assert_eq!(
        get_core_cursor_position(
            &render_snapshot,
            ViewerChrome {
                is_pane_placement_visible: true,
                ..ViewerChrome::default()
            }
        ),
        None
    );
}

#[test]
fn a_floating_pane_over_the_focused_tiled_panes_cursor_cell_hides_the_cursor() {
    let (mut render_snapshot, _floating_slot_pane_id) =
        build_focused_floating_pane_render_snapshot();
    let tiled_pane_id = render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots[0]
        .pane_id;
    render_snapshot.client_snapshot.focused_pane_id = Some(tiled_pane_id);
    get_pane_snapshot_mut(&mut render_snapshot, tiled_pane_id).terminal_grid_view = Some(
        GridView::from_grid(&Grid::build_blank(6, 38, TermStyle::default()), 0),
    );
    let tiled_cursor_snapshot =
        &mut get_pane_snapshot_mut(&mut render_snapshot, tiled_pane_id).cursor_snapshot;
    tiled_cursor_snapshot.row_index = 2;
    tiled_cursor_snapshot.column_index = 5;

    // The tiled content starts at `(11, 3)`, so the cursor cell is `(16, 5)`,
    // inside the floating pane's outer area `(9, 1)` `30x8`.
    assert_eq!(
        get_core_cursor_position(&render_snapshot, ViewerChrome::default()),
        None
    );

    render_snapshot.session_snapshot.floating_pane_slots.clear();
    assert_eq!(
        get_core_cursor_position(&render_snapshot, ViewerChrome::default()),
        Some(Position::new(16, 5))
    );
}

#[test]
fn a_floating_pane_drawn_above_the_focused_floating_pane_hides_its_cursor_cell() {
    let (mut render_snapshot, _floating_slot_pane_id) =
        build_focused_floating_pane_render_snapshot();
    let covering_outer_rect = build_cell_rect(14, 4, 10, 5);
    render_snapshot
        .session_snapshot
        .floating_pane_slots
        .push(build_one_pane_floating_pane_slot(
            PaneId::new(),
            covering_outer_rect,
            false,
        ));

    // The covering pane's outer area `(14, 5)` `10x5` holds the cursor cell
    // `(15, 5)`.
    assert_eq!(
        get_core_cursor_position(&render_snapshot, ViewerChrome::default()),
        None
    );

    render_snapshot.session_snapshot.floating_pane_slots[1].outer_rect =
        build_cell_rect(30, 0, 10, 5);
    assert_eq!(
        get_core_cursor_position(&render_snapshot, ViewerChrome::default()),
        Some(Position::new(15, 5))
    );
}

#[test]
fn a_floating_panes_cursor_cell_past_the_pane_area_places_no_cursor() {
    let (mut render_snapshot, floating_slot_pane_id) =
        build_focused_floating_pane_render_snapshot();
    render_snapshot.session_snapshot.floating_pane_slots[0] = build_one_pane_floating_pane_slot(
        floating_slot_pane_id,
        build_cell_rect(9, 5, 30, 8),
        false,
    );

    // The content starts at screen `(10, 8)` and the pane area ends after row
    // `10`: cursor row `2` lands on row `10`, inside it.
    assert_eq!(
        get_core_cursor_position(&render_snapshot, ViewerChrome::default()),
        Some(Position::new(15, 10))
    );

    get_pane_snapshot_mut(&mut render_snapshot, floating_slot_pane_id)
        .cursor_snapshot
        .row_index = 3;
    assert_eq!(
        get_core_cursor_position(&render_snapshot, ViewerChrome::default()),
        None
    );
}

/// The seed of the first frame the listed-row equivalence test draws.
const LISTED_ROWS_FIRST_SEED: u64 = 0x6b6f_7368_6900_0012;

/// How many seeded frames the listed-row equivalence test draws: 400.
const LISTED_ROWS_FRAME_COUNT: u64 = 400;

/// A seeded cell style: a palette foreground, a truecolor background, bold,
/// or the default style, one time in four each.
fn pick_seeded_cell_style(seeded_sequence: &mut SeededSequence) -> TermStyle {
    let mut cell_style = TermStyle::default();
    match seeded_sequence.compute_next_index(4) {
        0 => cell_style.set_foreground_color(TermColor::Indexed(
            seeded_sequence.compute_next_index(256) as u8,
        )),
        1 => cell_style.set_background_color(TermColor::Rgb(0x10, 0x20, 0x30)),
        2 => cell_style.set_bold(true),
        _ => {}
    }
    cell_style
}

/// A seeded `row_count x column_count` grid. Each cell holds, in a seeded
/// style, a lowercase letter, `中` two columns wide, `U+2764` with VS16 two
/// columns wide, `e` with `U+0301`, Thai `U+0E01` with `U+0E34`, or
/// `U+17D8`. A two-column character takes the next column as its spacer, and
/// in the last column a letter takes its place.
fn build_seeded_grid(
    seeded_sequence: &mut SeededSequence,
    row_count: u16,
    column_count: u16,
) -> Grid {
    let mut grid = Grid::build_blank(row_count, column_count, TermStyle::default());
    for row_index in 0..row_count {
        let mut column_index = 0;
        while column_index < column_count {
            let cell_style = pick_seeded_cell_style(seeded_sequence);
            let has_spacer_column = column_index + 1 < column_count;
            let seeded_cell = match seeded_sequence.compute_next_index(10) {
                0 if has_spacer_column => Cell::from_character('中', 2, cell_style),
                1 if has_spacer_column => {
                    let mut heart_cell = Cell::from_character('\u{2764}', 2, cell_style);
                    heart_cell.push_combining('\u{FE0F}');
                    heart_cell
                }
                2 => {
                    let mut accented_cell = Cell::from_character('e', 1, cell_style);
                    accented_cell.push_combining('\u{0301}');
                    accented_cell
                }
                3 => {
                    let mut thai_cell = Cell::from_character('\u{0E01}', 1, cell_style);
                    thai_cell.push_combining('\u{0E34}');
                    thai_cell
                }
                4 => Cell::from_character('\u{17D8}', 1, cell_style),
                _ => Cell::from_character(
                    char::from(b'a' + seeded_sequence.compute_next_index(26) as u8),
                    1,
                    cell_style,
                ),
            };
            let cell_width = seeded_cell.get_display_width();
            *grid
                .get_cell_mut(row_index, column_index)
                .expect("the column is inside the grid") = seeded_cell;
            if cell_width == 2 {
                *grid
                    .get_cell_mut(row_index, column_index + 1)
                    .expect("the spacer column is inside the grid") =
                    Cell::from_character(' ', 0, cell_style);
            }
            column_index += u16::from(cell_width);
        }
    }
    grid
}

/// Give `pane_snapshot`, whose content area is `content_size`, a seeded
/// title and, five times in six, a seeded grid. The grid has one row fewer,
/// the same rows or one row more than `content_size`, 1 at least, and its
/// columns are seeded the same way. The grid may show reverse video, a
/// selection over two rows, a view scrolled back from 40 retained lines,
/// and an unavailable image of up to `4x4` cells.
fn decorate_seeded_pane(
    seeded_sequence: &mut SeededSequence,
    pane_snapshot: &mut PaneSnapshot,
    content_size: Size,
) {
    pane_snapshot.pane_name = match seeded_sequence.compute_next_index(4) {
        0 => None,
        1 => Some("vim".to_string()),
        2 => Some("build 中文 log".to_string()),
        _ => Some("htop \u{2764}\u{FE0F} e\u{0301}".to_string()),
    };
    if seeded_sequence.compute_next_index(6) == 0 {
        return;
    }
    let grid_row_count = (content_size.row_count + seeded_sequence.compute_next_index(3) as u16)
        .saturating_sub(1)
        .max(1);
    let grid_column_count = (content_size.column_count
        + seeded_sequence.compute_next_index(3) as u16)
        .saturating_sub(1)
        .max(1);
    let grid = build_seeded_grid(seeded_sequence, grid_row_count, grid_column_count);
    let view_row_offset = if seeded_sequence.compute_next_index(4) == 0 {
        seeded_sequence.compute_next_in_range(1, 40)
    } else {
        0
    };
    pane_snapshot.terminal_grid_view = Some(GridView::from_grid(&grid, view_row_offset));
    pane_snapshot.scrollback_metadata.retained_line_count = 40;
    pane_snapshot.is_reverse_video = seeded_sequence.compute_next_index(6) == 0;
    if seeded_sequence.compute_next_index(3) == 0 {
        let first_row_index =
            seeded_sequence.compute_next_index(usize::from(grid_row_count)) as u16;
        let first_column_index =
            seeded_sequence.compute_next_index(usize::from(grid_column_count)) as u16;
        let last_column_index = seeded_sequence.compute_next_in_range(
            usize::from(first_column_index),
            usize::from(grid_column_count - 1),
        ) as u16;
        pane_snapshot.selection_spans = Some(SelectionSpans {
            row_spans: vec![
                (first_row_index, first_column_index, last_column_index),
                (first_row_index + 1, 0, last_column_index),
            ],
        });
    }
    if seeded_sequence.compute_next_index(4) == 0 {
        let anchor_cell = (
            seeded_sequence.compute_next_index(usize::from(grid_row_count)) as u16,
            seeded_sequence.compute_next_index(usize::from(grid_column_count)) as u16,
        );
        pane_snapshot.image_placement_snapshots = vec![ImagePlacementSnapshot::build_unavailable(
            1,
            1,
            anchor_cell,
            seeded_sequence.compute_next_in_range(1, 4) as u16,
            seeded_sequence.compute_next_in_range(1, 4) as u16,
        )
        .expect("a valid placement")];
    }
}

/// A seeded frame and the viewer chrome it is drawn with: a client of 12 to
/// 48 columns and 5 to 18 rows over the compiled-in region solve, whose tab
/// is letterboxed when it is smaller than the pane area. The tab holds one to
/// three tiled panes side by side and up to two floating panes, each
/// decorated by [`decorate_seeded_pane`]. A stack header strip, a hovered
/// pane, a placement handle and the too-small overlay each show in some
/// frames.
fn build_seeded_frame(seeded_sequence: &mut SeededSequence) -> (RenderSnapshot, ViewerChrome) {
    let viewport_size = Size {
        column_count: seeded_sequence.compute_next_in_range(12, 48) as u16,
        row_count: seeded_sequence.compute_next_in_range(5, 18) as u16,
    };
    let pane_area_row_count = viewport_size.row_count - 2;
    let tab_size = Size {
        column_count: seeded_sequence.compute_next_in_range(
            usize::from(viewport_size.column_count / 2),
            usize::from(viewport_size.column_count),
        ) as u16,
        row_count: seeded_sequence.compute_next_in_range(3, usize::from(pane_area_row_count))
            as u16,
    };
    let tiled_pane_count =
        (seeded_sequence.compute_next_in_range(1, 3) as u16).min(tab_size.column_count / 3);
    let tiled_pane_column_count = tab_size.column_count / tiled_pane_count;
    let tiled_pane_layouts: Vec<(PaneId, Rect, bool)> = (0..tiled_pane_count)
        .map(|tiled_pane_index| {
            let left_column = tiled_pane_index * tiled_pane_column_count;
            let column_count = if tiled_pane_index + 1 == tiled_pane_count {
                tab_size.column_count - left_column
            } else {
                tiled_pane_column_count
            };
            (
                PaneId::new(),
                build_cell_rect(left_column, 0, column_count, tab_size.row_count),
                true,
            )
        })
        .collect();
    let mut render_snapshot = build_render_snapshot(
        "seeded",
        &[("one", true), ("two", false)],
        &tiled_pane_layouts,
        Some(tiled_pane_layouts[0].0),
        LockMode::Normal,
        viewport_size,
    );
    let active_tab_snapshot = &mut render_snapshot.session_snapshot.active_tab_snapshot;
    active_tab_snapshot.layout_area.solved_size = tab_size;
    active_tab_snapshot.layout_area.is_every_pane_suppressed =
        seeded_sequence.compute_next_index(20) == 0;
    if seeded_sequence.compute_next_index(4) == 0 {
        let header_outer_rect = tiled_pane_layouts[0].1;
        active_tab_snapshot.layout_area.stack_headers = vec![StackHeader {
            pane_id: PaneId::new(),
            header_rect: build_cell_rect(
                header_outer_rect.origin.column,
                seeded_sequence.compute_next_index(usize::from(tab_size.row_count)) as u16,
                header_outer_rect.size.column_count,
                1,
            ),
            member_index: 1,
            member_count: 2,
        }];
    }
    for _ in 0..seeded_sequence.compute_next_index(3) {
        let floating_slot_pane_id = PaneId::new();
        let outer_rect = build_cell_rect(
            seeded_sequence.compute_next_index(usize::from(viewport_size.column_count)) as u16,
            seeded_sequence.compute_next_index(usize::from(pane_area_row_count)) as u16,
            seeded_sequence.compute_next_in_range(4, usize::from(viewport_size.column_count))
                as u16,
            seeded_sequence.compute_next_in_range(3, usize::from(pane_area_row_count)) as u16,
        );
        let is_pinned = seeded_sequence.compute_next_index(2) == 0;
        render_snapshot.session_snapshot.floating_pane_slots.push(
            build_one_pane_floating_pane_slot(floating_slot_pane_id, outer_rect, is_pinned),
        );
        let mut floating_pane_snapshot = render_snapshot.pane_snapshots[0].clone();
        floating_pane_snapshot.pane_id = floating_slot_pane_id;
        render_snapshot.pane_snapshots.push(floating_pane_snapshot);
    }
    let content_sizes: Vec<(PaneId, Size)> = render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots
        .iter()
        .filter_map(|pane_slot| {
            pane_slot
                .content_rect
                .map(|content_rect| (pane_slot.pane_id, content_rect.size))
        })
        .chain(
            render_snapshot
                .session_snapshot
                .floating_pane_slots
                .iter()
                .map(|floating_pane_slot| {
                    (
                        floating_pane_slot.pane_id,
                        compute_floating_content_rect(floating_pane_slot.outer_rect).size,
                    )
                }),
        )
        .collect();
    for (pane_id, content_size) in content_sizes {
        decorate_seeded_pane(
            seeded_sequence,
            get_pane_snapshot_mut(&mut render_snapshot, pane_id),
            content_size,
        );
    }
    let pane_ids: Vec<PaneId> = render_snapshot
        .pane_snapshots
        .iter()
        .map(|pane_snapshot| pane_snapshot.pane_id)
        .collect();
    let mut viewer_chrome = ViewerChrome::default();
    if seeded_sequence.compute_next_index(2) == 0 {
        viewer_chrome.hovered_pane_id =
            Some(pane_ids[seeded_sequence.compute_next_index(pane_ids.len())]);
    }
    if seeded_sequence.compute_next_index(3) == 0 {
        let pane_id = pane_ids[seeded_sequence.compute_next_index(pane_ids.len())];
        viewer_chrome.placement_handle_hover =
            Some(if seeded_sequence.compute_next_index(2) == 0 {
                PlacementHandleHover::TiledTopBorder { pane_id }
            } else {
                PlacementHandleHover::TiledHandle { pane_id }
            });
    }
    (render_snapshot, viewer_chrome)
}

/// A `viewport_area` buffer whose every cell holds a seeded symbol, palette
/// foreground, truecolor background, bold reverse modifier and diff option.
fn build_stale_buffer(seeded_sequence: &mut SeededSequence, viewport_area: RatatuiRect) -> Buffer {
    let mut stale_buffer = Buffer::empty(viewport_area);
    for stale_cell in &mut stale_buffer.content {
        stale_cell.set_symbol(
            ["Z", "中", "\u{2764}\u{FE0F}", " "][seeded_sequence.compute_next_index(4)],
        );
        stale_cell.fg = Color::Indexed(seeded_sequence.compute_next_index(256) as u8);
        stale_cell.bg = Color::Rgb(0x01, 0x02, 0x03);
        stale_cell.modifier = Modifier::REVERSED | Modifier::BOLD;
        stale_cell.set_diff_option(
            [
                CellDiffOption::None,
                CellDiffOption::Skip,
                CellDiffOption::AlwaysUpdate,
                CellDiffOption::ForcedWidth(NonZeroU16::new(2).expect("2 is not zero")),
            ][seeded_sequence.compute_next_index(4)],
        );
    }
    stale_buffer
}

/// Paint `render_snapshot` over the compiled-in region solve of its client's
/// viewport into `screen_buffer`, in the default theme, with no hints,
/// `viewer_chrome`, images in `image_render_mode` with no placement named
/// unavailable, and the rows `drawn_rows`.
fn render_core_frame_rows(
    render_snapshot: &RenderSnapshot,
    viewer_chrome: ViewerChrome,
    image_render_mode: ImageRenderMode,
    drawn_rows: DrawnRows<'_>,
    screen_buffer: &mut Buffer,
) {
    render_frame(
        &build_frame_geometry(
            render_snapshot,
            &CommittedRegions::build_core(render_snapshot.client_snapshot.viewport_size, 0),
            &viewer_chrome,
            build_viewport_area(render_snapshot),
            &Theme::default(),
            &KeymapHints::default(),
        ),
        None,
        image_render_mode,
        &[],
        None,
        None,
        build_test_notification_view(&NotificationCenterEntries::default()),
        None,
        None,
        drawn_rows,
        screen_buffer,
    );
}

#[test]
fn each_listed_row_ends_as_a_frame_that_draws_every_row_leaves_it_and_no_cell_reaches_past_its_row()
{
    for frame_index in 0..LISTED_ROWS_FRAME_COUNT {
        let seed = LISTED_ROWS_FIRST_SEED + frame_index;
        let mut seeded_sequence = SeededSequence::from_seed(seed);
        let (render_snapshot, viewer_chrome) = build_seeded_frame(&mut seeded_sequence);
        let image_render_mode = if seeded_sequence.compute_next_index(2) == 0 {
            ImageRenderMode::Placeholder
        } else {
            ImageRenderMode::Native
        };
        let viewport_area = build_viewport_area(&render_snapshot);
        let mut every_row_buffer = Buffer::empty(viewport_area);
        render_core_frame_rows(
            &render_snapshot,
            viewer_chrome.clone(),
            image_render_mode,
            DrawnRows::Every,
            &mut every_row_buffer,
        );
        for row_index in 0..viewport_area.height {
            for column_index in 0..viewport_area.width {
                let screen_cell = &every_row_buffer[(column_index, row_index)];
                assert!(
                    column_index + screen_cell.cell_width() <= viewport_area.width,
                    "seed {seed:#x}: {:?} at ({column_index}, {row_index}) reaches past its row",
                    screen_cell.symbol()
                );
            }
        }
        for _ in 0..3 {
            let listed_rows: Vec<u16> = (0..viewport_area.height)
                .filter(|_| seeded_sequence.compute_next_index(3) == 0)
                .collect();
            let mut listed_row_buffer = build_stale_buffer(&mut seeded_sequence, viewport_area);
            render_core_frame_rows(
                &render_snapshot,
                viewer_chrome.clone(),
                image_render_mode,
                DrawnRows::Listed(&listed_rows),
                &mut listed_row_buffer,
            );
            let row_width = usize::from(viewport_area.width);
            for listed_row in &listed_rows {
                let row_cell_range = usize::from(*listed_row) * row_width
                    ..(usize::from(*listed_row) + 1) * row_width;
                assert_eq!(
                    listed_row_buffer.content[row_cell_range.clone()],
                    every_row_buffer.content[row_cell_range],
                    "seed {seed:#x}, listed rows {listed_rows:?}, row {listed_row}"
                );
            }
        }
    }
}

/// A `20x10` client over the compiled-in region solve whose `20x8` tab holds
/// one focused pane with outer rect `(0, 0)` `20x8`, and that pane's blank
/// `6x18` grid shown at the live tail. The pane's content area starts at
/// buffer cell `(1, 2)`.
fn build_one_grid_render_snapshot() -> (RenderSnapshot, Grid) {
    let pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "rows",
        &[("one", true)],
        &[(pane_id, build_cell_rect(0, 0, 20, 8), true)],
        Some(pane_id),
        LockMode::Normal,
        Size {
            column_count: 20,
            row_count: 10,
        },
    );
    render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .solved_size = Size {
        column_count: 20,
        row_count: 8,
    };
    let grid = Grid::build_blank(6, 18, TermStyle::default());
    render_snapshot.pane_snapshots[0].terminal_grid_view = Some(GridView::from_grid(&grid, 0));
    (render_snapshot, grid)
}

/// Write `x` into the cell at (`row_index`, `0`) of `grid`.
fn write_x_at_row_start(grid: &mut Grid, row_index: u16) {
    *grid
        .get_cell_mut(row_index, 0)
        .expect("the row is inside the grid") = Cell::from_character('x', 1, TermStyle::default());
}

/// [`list_changed_screen_rows`] from `previous_render_snapshot`, with the
/// peer cursor markers of its own frame, to `next_render_snapshot`, each over
/// the compiled-in region solve of its client's viewport, with the default
/// viewer chrome.
fn list_core_changed_screen_rows(
    previous_render_snapshot: &RenderSnapshot,
    next_render_snapshot: &RenderSnapshot,
) -> Option<Vec<u16>> {
    let previous_committed_regions =
        CommittedRegions::build_core(previous_render_snapshot.client_snapshot.viewport_size, 0);
    let frame_theme = Theme::default();
    let default_keymap_hints = KeymapHints::default();
    let viewer_chrome_for_geometry = ViewerChrome::default();
    let previous_frame_geometry = build_frame_geometry(
        previous_render_snapshot,
        &previous_committed_regions,
        &viewer_chrome_for_geometry,
        build_viewport_area(previous_render_snapshot),
        &frame_theme,
        &default_keymap_hints,
    );
    list_changed_screen_rows(
        previous_render_snapshot,
        previous_frame_geometry.get_peer_cursor_markers(),
        previous_frame_geometry.get_pane_chip_groups(),
        previous_frame_geometry.get_tooltip(),
        &build_frame_geometry(
            next_render_snapshot,
            &CommittedRegions::build_core(next_render_snapshot.client_snapshot.viewport_size, 0),
            &ViewerChrome::default(),
            build_viewport_area(next_render_snapshot),
            &Theme::default(),
            &KeymapHints::default(),
        ),
    )
}

#[test]
fn a_replaced_grid_row_lists_the_buffer_row_it_lands_on() {
    let (previous_render_snapshot, mut grid) = build_one_grid_render_snapshot();
    write_x_at_row_start(&mut grid, 3);
    let mut next_render_snapshot = previous_render_snapshot.clone();
    next_render_snapshot.pane_snapshots[0].terminal_grid_view = Some(GridView::from_grid(&grid, 0));

    assert_eq!(
        list_core_changed_screen_rows(&previous_render_snapshot, &next_render_snapshot),
        Some(vec![5])
    );
}

#[test]
fn a_change_drawn_into_no_cell_lists_no_rows() {
    let (previous_render_snapshot, _) = build_one_grid_render_snapshot();
    let mut next_render_snapshot = previous_render_snapshot.clone();
    let next_pane_snapshot = &mut next_render_snapshot.pane_snapshots[0];
    next_pane_snapshot.cursor_snapshot.row_index = 4;
    next_pane_snapshot.cursor_snapshot.is_visible = false;
    next_pane_snapshot.mouse_tracking = MouseTracking::AnyMotion;
    next_pane_snapshot.is_alternate_scroll_enabled = true;
    next_pane_snapshot.is_on_alternate_screen = true;
    next_pane_snapshot.view_top_row_index = 7;
    next_pane_snapshot.has_selection = true;
    next_pane_snapshot.scrollback_metadata.retained_line_count = 12;

    assert_eq!(
        list_core_changed_screen_rows(&previous_render_snapshot, &next_render_snapshot),
        Some(Vec::new())
    );
}

#[test]
fn only_the_printing_pane_of_four_lists_its_rows() {
    let pane_ids: Vec<PaneId> = (0..4).map(|_| PaneId::new()).collect();
    let pane_layouts: Vec<(PaneId, Rect, bool)> = (0..4)
        .map(|pane_index| {
            (
                pane_ids[pane_index],
                build_cell_rect(pane_index as u16 * 10, 0, 10, 8),
                true,
            )
        })
        .collect();
    let mut previous_render_snapshot = build_render_snapshot(
        "rows",
        &[("one", true)],
        &pane_layouts,
        Some(pane_ids[0]),
        LockMode::Normal,
        Size {
            column_count: 40,
            row_count: 10,
        },
    );
    previous_render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .solved_size = Size {
        column_count: 40,
        row_count: 8,
    };
    let mut grids: Vec<Grid> = (0..4)
        .map(|_| Grid::build_blank(6, 8, TermStyle::default()))
        .collect();
    for (pane_snapshot, grid) in previous_render_snapshot
        .pane_snapshots
        .iter_mut()
        .zip(&grids)
    {
        pane_snapshot.terminal_grid_view = Some(GridView::from_grid(grid, 0));
    }
    write_x_at_row_start(&mut grids[2], 0);
    write_x_at_row_start(&mut grids[2], 5);
    let mut next_render_snapshot = previous_render_snapshot.clone();
    next_render_snapshot.pane_snapshots[2].terminal_grid_view =
        Some(GridView::from_grid(&grids[2], 0));

    assert_eq!(
        list_core_changed_screen_rows(&previous_render_snapshot, &next_render_snapshot),
        Some(vec![2, 7])
    );
}

#[test]
fn a_grid_row_below_the_content_area_lists_no_row() {
    let (mut previous_render_snapshot, _) = build_one_grid_render_snapshot();
    let mut grid = Grid::build_blank(8, 18, TermStyle::default());
    previous_render_snapshot.pane_snapshots[0].terminal_grid_view =
        Some(GridView::from_grid(&grid, 0));
    write_x_at_row_start(&mut grid, 5);
    write_x_at_row_start(&mut grid, 7);
    let mut next_render_snapshot = previous_render_snapshot.clone();
    next_render_snapshot.pane_snapshots[0].terminal_grid_view = Some(GridView::from_grid(&grid, 0));

    assert_eq!(
        list_core_changed_screen_rows(&previous_render_snapshot, &next_render_snapshot),
        Some(vec![7])
    );
}

#[test]
fn a_letterboxed_pane_row_lists_the_row_its_centered_content_area_shows_it_on() {
    let (mut previous_render_snapshot, _) = build_one_grid_render_snapshot();
    let active_tab_snapshot = &mut previous_render_snapshot
        .session_snapshot
        .active_tab_snapshot;
    active_tab_snapshot.layout_area.solved_size = Size {
        column_count: 10,
        row_count: 6,
    };
    active_tab_snapshot.layout_area.pane_slots[0].outer_rect = build_cell_rect(0, 0, 10, 6);
    active_tab_snapshot.layout_area.pane_slots[0].content_rect = Some(build_cell_rect(1, 1, 8, 4));
    let mut grid = Grid::build_blank(4, 8, TermStyle::default());
    previous_render_snapshot.pane_snapshots[0].terminal_grid_view =
        Some(GridView::from_grid(&grid, 0));
    write_x_at_row_start(&mut grid, 2);
    let mut next_render_snapshot = previous_render_snapshot.clone();
    next_render_snapshot.pane_snapshots[0].terminal_grid_view = Some(GridView::from_grid(&grid, 0));

    // The `10x6` tab centers in the `20x8` pane area at `(5, 2)`, so the
    // content area starts at `(6, 3)`.
    assert_eq!(
        list_core_changed_screen_rows(&previous_render_snapshot, &next_render_snapshot),
        Some(vec![5])
    );
}

#[test]
fn a_floating_pane_row_lists_the_row_its_visible_content_area_shows_it_on() {
    let (mut previous_render_snapshot, _) = build_one_grid_render_snapshot();
    let floating_slot_pane_id = PaneId::new();
    previous_render_snapshot
        .session_snapshot
        .floating_pane_slots
        .push(build_one_pane_floating_pane_slot(
            floating_slot_pane_id,
            build_cell_rect(2, 4, 12, 7),
            false,
        ));
    let mut floating_pane_snapshot = previous_render_snapshot.pane_snapshots[0].clone();
    floating_pane_snapshot.pane_id = floating_slot_pane_id;
    let mut floating_grid = Grid::build_blank(3, 10, TermStyle::default());
    floating_pane_snapshot.terminal_grid_view = Some(GridView::from_grid(&floating_grid, 0));
    previous_render_snapshot
        .pane_snapshots
        .push(floating_pane_snapshot);
    for row_index in 0..3 {
        write_x_at_row_start(&mut floating_grid, row_index);
    }
    let mut next_render_snapshot = previous_render_snapshot.clone();
    next_render_snapshot.pane_snapshots[1].terminal_grid_view =
        Some(GridView::from_grid(&floating_grid, 0));

    // The content rect starts at pane-area row `6`, buffer row `7`, and the
    // pane area ends after buffer row `8`: grid row `2` is not shown.
    assert_eq!(
        list_core_changed_screen_rows(&previous_render_snapshot, &next_render_snapshot),
        Some(vec![7, 8])
    );
}

/// One named change to a render snapshot: the name an assertion message
/// carries, and the edit that makes the change.
type RenderSnapshotChange = (&'static str, fn(&mut RenderSnapshot));

#[test]
fn a_change_drawn_outside_the_grid_rows_lists_no_rows() {
    let (mut previous_render_snapshot, _) = build_one_grid_render_snapshot();
    previous_render_snapshot.pane_snapshots[0]
        .terminal_grid_view
        .as_mut()
        .expect("the pane has a grid")
        .view_row_offset = 2;
    previous_render_snapshot.pane_snapshots[0]
        .scrollback_metadata
        .retained_line_count = 30;
    let changes: [RenderSnapshotChange; 13] = [
        ("the session name", |render_snapshot| {
            render_snapshot.session_snapshot.session_name = "other".to_string();
        }),
        ("the focused pane", |render_snapshot| {
            render_snapshot.client_snapshot.focused_pane_id = None;
        }),
        ("a pane title", |render_snapshot| {
            render_snapshot.pane_snapshots[0].pane_name = Some("vim".to_string());
        }),
        ("reverse video", |render_snapshot| {
            render_snapshot.pane_snapshots[0].is_reverse_video = true;
        }),
        ("a selection", |render_snapshot| {
            render_snapshot.pane_snapshots[0].selection_spans = Some(SelectionSpans {
                row_spans: vec![(0, 0, 3)],
            });
        }),
        ("an image placement", |render_snapshot| {
            render_snapshot.pane_snapshots[0].image_placement_snapshots = vec![
                ImagePlacementSnapshot::build_unavailable(1, 1, (0, 0), 2, 2)
                    .expect("a valid placement"),
            ];
        }),
        ("the grid row count", |render_snapshot| {
            render_snapshot.pane_snapshots[0].terminal_grid_view = Some(GridView::from_grid(
                &Grid::build_blank(7, 18, TermStyle::default()),
                2,
            ));
        }),
        ("the grid column count", |render_snapshot| {
            render_snapshot.pane_snapshots[0]
                .terminal_grid_view
                .as_mut()
                .expect("the pane has a grid")
                .column_count = 17;
        }),
        ("the scroll offset", |render_snapshot| {
            render_snapshot.pane_snapshots[0]
                .terminal_grid_view
                .as_mut()
                .expect("the pane has a grid")
                .view_row_offset = 3;
        }),
        (
            "the retained line count while scrolled back",
            |render_snapshot| {
                render_snapshot.pane_snapshots[0]
                    .scrollback_metadata
                    .retained_line_count = 31;
            },
        ),
        ("a dropped grid", |render_snapshot| {
            render_snapshot.pane_snapshots[0].terminal_grid_view = None;
        }),
        ("another pane", |render_snapshot| {
            render_snapshot.pane_snapshots[0].pane_id = PaneId::new();
        }),
        ("an added pane snapshot", |render_snapshot| {
            let added_pane_snapshot = render_snapshot.pane_snapshots[0].clone();
            render_snapshot.pane_snapshots.push(added_pane_snapshot);
        }),
    ];
    for (change_name, apply_change) in changes {
        let mut next_render_snapshot = previous_render_snapshot.clone();
        apply_change(&mut next_render_snapshot);

        assert_eq!(
            list_core_changed_screen_rows(&previous_render_snapshot, &next_render_snapshot),
            None,
            "{change_name}"
        );
    }
}

#[test]
fn a_pane_border_draws_the_cells_a_bordered_ratatui_block_draws() {
    let buffer_area = RatatuiRect::new(2, 1, 12, 8);
    let border_style = Style::default()
        .fg(Color::Indexed(33))
        .add_modifier(Modifier::BOLD);
    let mut seeded_sequence = SeededSequence::from_seed(0x6b6f_7368_6900_0014);
    for area_index in 0..300 {
        let pane_area = RatatuiRect::new(
            seeded_sequence.compute_next_in_range(0, 16) as u16,
            seeded_sequence.compute_next_in_range(0, 11) as u16,
            seeded_sequence.compute_next_in_range(0, 14) as u16,
            seeded_sequence.compute_next_in_range(0, 10) as u16,
        );
        let stale_buffer = build_stale_buffer(&mut seeded_sequence, buffer_area);
        let mut block_buffer = stale_buffer.clone();
        Widget::render(
            Block::new()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(border_style),
            pane_area,
            &mut block_buffer,
        );
        let mut border_buffer = stale_buffer;

        draw_pane_border(
            pane_area,
            border_style,
            BorderGlyphSet::Rounded,
            DrawnRows::Every,
            &mut border_buffer,
        );

        assert_eq!(
            border_buffer, block_buffer,
            "area {area_index}: {pane_area:?}"
        );
    }
}

#[test]
fn a_tiled_pane_printing_under_a_floating_pane_keeps_the_floating_cells_on_top() {
    let (mut previous_render_snapshot, mut tiled_grid) = build_one_grid_render_snapshot();
    let floating_slot_pane_id = PaneId::new();
    previous_render_snapshot
        .session_snapshot
        .floating_pane_slots
        .push(build_one_pane_floating_pane_slot(
            floating_slot_pane_id,
            build_cell_rect(4, 1, 10, 6),
            false,
        ));
    let mut floating_grid = Grid::build_blank(2, 8, TermStyle::default());
    for row_index in 0..2 {
        for column_index in 0..8 {
            *floating_grid
                .get_cell_mut(row_index, column_index)
                .expect("the cell is inside the grid") =
                Cell::from_character('f', 1, TermStyle::default());
        }
    }
    let mut floating_pane_snapshot = previous_render_snapshot.pane_snapshots[0].clone();
    floating_pane_snapshot.pane_id = floating_slot_pane_id;
    floating_pane_snapshot.terminal_grid_view = Some(GridView::from_grid(&floating_grid, 0));
    previous_render_snapshot
        .pane_snapshots
        .push(floating_pane_snapshot);
    for column_index in 0..18 {
        *tiled_grid
            .get_cell_mut(3, column_index)
            .expect("the cell is inside the grid") =
            Cell::from_character('x', 1, TermStyle::default());
    }
    let mut next_render_snapshot = previous_render_snapshot.clone();
    next_render_snapshot.pane_snapshots[0].terminal_grid_view =
        Some(GridView::from_grid(&tiled_grid, 0));
    let viewport_area = build_viewport_area(&next_render_snapshot);
    let mut shown_buffer = Buffer::empty(viewport_area);
    render_core_frame_rows(
        &previous_render_snapshot,
        ViewerChrome::default(),
        ImageRenderMode::Placeholder,
        DrawnRows::Every,
        &mut shown_buffer,
    );
    let changed_rows =
        list_core_changed_screen_rows(&previous_render_snapshot, &next_render_snapshot)
            .expect("only a pane row changed");

    render_core_frame_rows(
        &next_render_snapshot,
        ViewerChrome::default(),
        ImageRenderMode::Placeholder,
        DrawnRows::Listed(&changed_rows),
        &mut shown_buffer,
    );

    // The tiled content row 3 lands on buffer row 5, the floating pane's
    // first content row: columns 5 to 12.
    assert_eq!(changed_rows, vec![5]);
    assert_eq!(
        format_rendered_cells(&shown_buffer, 5, 0..20),
        "│xxx│ffffffff│xxxxx│"
    );
    let mut every_row_buffer = Buffer::empty(viewport_area);
    render_core_frame_rows(
        &next_render_snapshot,
        ViewerChrome::default(),
        ImageRenderMode::Placeholder,
        DrawnRows::Every,
        &mut every_row_buffer,
    );
    assert_eq!(shown_buffer, every_row_buffer);
}

#[test]
fn the_visible_layout_area_pane_walk_keeps_slot_order_and_leaves_out_hidden_rectless_and_snapshotless_slots(
) {
    let first_shown_pane_id = PaneId::new();
    let hidden_pane_id = PaneId::new();
    let rectless_pane_id = PaneId::new();
    let snapshotless_pane_id = PaneId::new();
    let second_shown_pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "s",
        &[("a", true)],
        &[
            (first_shown_pane_id, build_cell_rect(0, 0, 10, 5), true),
            (hidden_pane_id, build_cell_rect(10, 0, 10, 5), false),
            (rectless_pane_id, build_cell_rect(20, 0, 10, 5), true),
            (snapshotless_pane_id, build_cell_rect(30, 0, 10, 5), true),
            (second_shown_pane_id, build_cell_rect(40, 0, 10, 5), true),
        ],
        None,
        LockMode::Normal,
        Size {
            column_count: 50,
            row_count: 5,
        },
    );
    let pane_slots = &mut render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots;
    pane_slots[1].content_rect = Some(build_cell_rect(11, 1, 8, 3));
    pane_slots[2].content_rect = None;
    render_snapshot
        .pane_snapshots
        .retain(|pane_snapshot| pane_snapshot.pane_id != snapshotless_pane_id);
    render_snapshot.pane_snapshots.reverse();

    let walked_panes: Vec<(PaneId, RatatuiRect)> = list_visible_layout_area_panes(
        &render_snapshot,
        &render_snapshot
            .session_snapshot
            .active_tab_snapshot
            .layout_area,
        Point { column: 3, row: 2 },
    )
    .map(|(pane_snapshot, placed_content_rect)| (pane_snapshot.pane_id, placed_content_rect))
    .collect();

    assert_eq!(
        walked_panes,
        vec![
            (
                first_shown_pane_id,
                RatatuiRect {
                    x: 4,
                    y: 3,
                    width: 8,
                    height: 3,
                },
            ),
            (
                second_shown_pane_id,
                RatatuiRect {
                    x: 44,
                    y: 3,
                    width: 8,
                    height: 3,
                },
            ),
        ]
    );
}

/// A one-pane `20x5` frame of the viewer of index `viewer_color_index` with
/// one peer per entry of `peer_color_indices`, in that order.
fn build_frame_with_peers(viewer_color_index: u32, peer_color_indices: &[u32]) -> RenderSnapshot {
    let pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "s",
        &[("a", true)],
        &[(pane_id, build_cell_rect(0, 1, 20, 3), true)],
        Some(pane_id),
        LockMode::Normal,
        Size {
            column_count: 20,
            row_count: 5,
        },
    );
    render_snapshot.client_snapshot.color_index = viewer_color_index;
    for &color_index in peer_color_indices {
        render_snapshot.session_snapshot.peers.push(PeerSnapshot {
            client_id: ClientId::new(),
            color_index,
            label: String::new(),
            origin: ClientOrigin::Local { is_same_user: true },
            typed_pane_id: None,
            recent_input_pane_ids: Vec::new(),
        });
    }
    render_snapshot
}

#[test]
fn list_client_colors_is_empty_while_the_session_has_no_peer() {
    let render_snapshot = build_frame_with_peers(0, &[]);

    assert_eq!(
        list_client_colors(
            &render_snapshot.session_snapshot,
            render_snapshot.client_snapshot.color_index,
            &Theme::default(),
        ),
        Vec::new()
    );
}

#[test]
fn list_client_colors_gives_the_viewer_then_each_peer_in_list_order() {
    let render_snapshot = build_frame_with_peers(1, &[2, 0]);

    assert_eq!(
        list_client_colors(
            &render_snapshot.session_snapshot,
            render_snapshot.client_snapshot.color_index,
            &Theme::default(),
        ),
        vec![
            ClientColor {
                fill_color: Color::Rgb(0x00, 0xff, 0x4a),
                text_color: Color::Rgb(0x00, 0x00, 0x00),
            },
            ClientColor {
                fill_color: Color::Rgb(0x95, 0x00, 0xff),
                text_color: Color::Rgb(0xff, 0xff, 0xff),
            },
            ClientColor {
                fill_color: Color::Rgb(0xff, 0x00, 0x00),
                text_color: Color::Rgb(0x00, 0x00, 0x00),
            },
        ]
    );
}

#[test]
fn a_waiting_pane_border_takes_the_attention_style_over_focus_and_hover() {
    let theme = Theme::default();
    let focused_pane_id = PaneId::new();
    let unfocused_pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[
            (focused_pane_id, build_cell_rect(0, 1, 20, 6), true),
            (unfocused_pane_id, build_cell_rect(20, 1, 20, 6), true),
        ],
        Some(focused_pane_id),
        LockMode::Normal,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    let hover_viewer_chrome = ViewerChrome {
        hovered_pane_id: Some(unfocused_pane_id),
        ..ViewerChrome::default()
    };
    let attention_color_and_modifier = (theme.attention_border_color, Modifier::BOLD);

    render_snapshot.pane_snapshots[0].is_waiting = true;
    let render_buffer =
        render_snapshot_with_viewer_chrome(&render_snapshot, hover_viewer_chrome.clone(), 40, 8);
    assert_eq!(
        (render_buffer[(0, 1)].fg, render_buffer[(0, 1)].modifier),
        attention_color_and_modifier
    );
    assert_eq!(render_buffer[(20, 1)].fg, theme.hover_border_color);

    render_snapshot.pane_snapshots[1].is_waiting = true;
    let render_buffer =
        render_snapshot_with_viewer_chrome(&render_snapshot, hover_viewer_chrome, 40, 8);
    assert_eq!(
        (render_buffer[(20, 1)].fg, render_buffer[(20, 1)].modifier),
        attention_color_and_modifier
    );
}

#[test]
fn a_waiting_collapsed_stack_member_draws_its_header_in_the_attention_style() {
    let theme = Theme::default();
    let active_pane_id = PaneId::new();
    let collapsed_pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[
            (active_pane_id, build_cell_rect(0, 2, 30, 4), true),
            (collapsed_pane_id, build_cell_rect(0, 1, 30, 1), false),
        ],
        Some(active_pane_id),
        LockMode::Normal,
        Size {
            column_count: 30,
            row_count: 8,
        },
    );
    render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .stack_headers = vec![StackHeader {
        pane_id: collapsed_pane_id,
        header_rect: build_cell_rect(0, 1, 30, 1),
        member_index: 1,
        member_count: 2,
    }];
    let quiet_render_buffer = render_test_snapshot(&render_snapshot, 30, 8);

    render_snapshot.pane_snapshots[1].is_waiting = true;
    let waiting_render_buffer = render_test_snapshot(&render_snapshot, 30, 8);

    assert_eq!(
        format_rendered_row_text(&quiet_render_buffer, 1),
        "▸                        [2/2]"
    );
    assert_eq!(
        format_rendered_row_text(&waiting_render_buffer, 1),
        "▸ ●                      [2/2]"
    );
    for column_index in [0, 29] {
        assert_eq!(
            (
                waiting_render_buffer[(column_index, 1)].fg,
                waiting_render_buffer[(column_index, 1)].modifier
            ),
            (theme.attention_border_color, Modifier::BOLD),
            "column {column_index}"
        );
    }
}

#[test]
fn a_change_of_a_waiting_mark_repaints_the_whole_frame() {
    let (previous_render_snapshot, _) = build_one_grid_render_snapshot();
    let waiting_mark_changes: [fn(&mut RenderSnapshot); 3] = [
        |render_snapshot| render_snapshot.pane_snapshots[0].is_waiting = true,
        |render_snapshot| render_snapshot.session_snapshot.waiting_pane_count = 1,
        |render_snapshot| render_snapshot.session_snapshot.tabs_metadata[0].has_waiting_pane = true,
    ];

    for (waiting_mark_change_index, waiting_mark_change) in waiting_mark_changes.iter().enumerate()
    {
        let mut next_render_snapshot = previous_render_snapshot.clone();
        waiting_mark_change(&mut next_render_snapshot);

        assert_eq!(
            list_core_changed_screen_rows(&previous_render_snapshot, &next_render_snapshot),
            None,
            "waiting mark change {waiting_mark_change_index}"
        );
    }
}

/// A render snapshot of `grid`, whose pane holds the links `hyperlinks` under
/// the hyperlink pane number `hyperlink_pane_number`.
fn build_linked_render_snapshot(
    grid: Grid,
    hyperlinks: Vec<PaneHyperlink>,
    hyperlink_pane_number: u32,
) -> RenderSnapshot {
    let mut render_snapshot = build_content_render_snapshot(
        grid,
        build_cell_rect(0, 1, 40, 6),
        false,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    render_snapshot.pane_snapshots[0].hyperlinks = hyperlinks;
    render_snapshot.pane_snapshots[0].hyperlink_pane_number =
        NonZeroU32::new(hyperlink_pane_number);
    render_snapshot
}

/// A style in `hyperlink_id_number` with the default colors.
fn build_linked_cell_style(hyperlink_id_number: u16) -> TermStyle {
    let mut linked_style = TermStyle::default();
    linked_style.set_hyperlink_id(HyperlinkId::from_number(hyperlink_id_number));
    linked_style
}

/// The link entry of `hyperlink_id_number`, link number 17 and `uri`.
fn build_test_pane_hyperlink(hyperlink_id_number: u16, uri: &str) -> PaneHyperlink {
    PaneHyperlink {
        hyperlink_id: HyperlinkId::from_number(hyperlink_id_number).expect("the id is in range"),
        link_number: 17,
        uri: Arc::from(uri),
    }
}

#[test]
fn a_linked_cell_draws_its_written_id_and_its_glyph() {
    let mut grid = Grid::build_blank(4, 38, TermStyle::default());
    *grid.get_cell_mut(0, 0).unwrap() = Cell::from_character('n', 1, build_linked_cell_style(3));
    let render_snapshot = build_linked_render_snapshot(
        grid,
        vec![build_test_pane_hyperlink(3, "https://example.com/notes")],
        4,
    );
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);

    // Pane 4 of the frame, link number 17.
    assert_eq!(
        render_buffer[(1, 2)].symbol(),
        "\u{1b}]8;id=koshi-4-17\u{1b}\\n"
    );
    assert_eq!(
        render_buffer[(1, 2)].diff_option,
        CellDiffOption::ForcedWidth(NonZeroU16::new(1).expect("1 is not zero"))
    );
    // The cell after it draws no link.
    assert_eq!(render_buffer[(2, 2)].symbol(), " ");
}

#[test]
fn a_linked_wide_glyph_forces_its_two_columns() {
    let mut grid = Grid::build_blank(4, 38, TermStyle::default());
    *grid.get_cell_mut(0, 0).unwrap() = Cell::from_character('世', 2, build_linked_cell_style(3));
    *grid.get_cell_mut(0, 1).unwrap() = Cell::from_character(' ', 0, build_linked_cell_style(3));
    let render_snapshot = build_linked_render_snapshot(
        grid,
        vec![build_test_pane_hyperlink(3, "https://example.com")],
        1,
    );
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);

    assert_eq!(
        render_buffer[(1, 2)].symbol(),
        "\u{1b}]8;id=koshi-1-17\u{1b}\\世"
    );
    assert_eq!(
        render_buffer[(1, 2)].diff_option,
        CellDiffOption::ForcedWidth(NonZeroU16::new(2).expect("2 is not zero"))
    );
}

#[test]
fn a_linked_cell_with_combining_marks_draws_one_link_around_them() {
    let mut grid = Grid::build_blank(4, 38, TermStyle::default());
    let mut cell = Cell::from_character('e', 1, build_linked_cell_style(3));
    cell.push_combining('\u{0301}');
    *grid.get_cell_mut(0, 0).unwrap() = cell;
    let render_snapshot = build_linked_render_snapshot(
        grid,
        vec![build_test_pane_hyperlink(3, "https://example.com")],
        1,
    );
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);

    assert_eq!(
        render_buffer[(1, 2)].symbol(),
        "\u{1b}]8;id=koshi-1-17\u{1b}\\e\u{0301}"
    );
}

#[test]
fn a_cell_whose_link_the_pane_does_not_hold_draws_no_link() {
    // One cell names link 3, another names link 9, and the pane holds only
    // link 3.
    let mut grid = Grid::build_blank(4, 38, TermStyle::default());
    *grid.get_cell_mut(0, 0).unwrap() = Cell::from_character('a', 1, build_linked_cell_style(3));
    *grid.get_cell_mut(0, 1).unwrap() = Cell::from_character('b', 1, build_linked_cell_style(9));
    let render_snapshot = build_linked_render_snapshot(
        grid,
        vec![build_test_pane_hyperlink(3, "https://example.com")],
        1,
    );
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);

    assert_eq!(
        render_buffer[(1, 2)].symbol(),
        "\u{1b}]8;id=koshi-1-17\u{1b}\\a"
    );
    assert_eq!(render_buffer[(2, 2)].symbol(), "b");
    assert_eq!(render_buffer[(2, 2)].diff_option, CellDiffOption::None);
}

#[test]
fn two_panes_that_hold_one_link_number_write_different_ids() {
    // Two panes, each holding link number 17 under its own id, at frame
    // positions 0 and 1.
    let mut first_grid = Grid::build_blank(4, 38, TermStyle::default());
    *first_grid.get_cell_mut(0, 0).unwrap() =
        Cell::from_character('a', 1, build_linked_cell_style(3));
    let mut second_grid = Grid::build_blank(4, 38, TermStyle::default());
    *second_grid.get_cell_mut(0, 0).unwrap() =
        Cell::from_character('b', 1, build_linked_cell_style(3));
    let first_render_snapshot = build_linked_render_snapshot(
        first_grid,
        vec![build_test_pane_hyperlink(3, "https://first.example")],
        1,
    );
    let second_render_snapshot = build_linked_render_snapshot(
        second_grid,
        vec![build_test_pane_hyperlink(3, "https://second.example")],
        2,
    );

    assert_eq!(
        render_test_snapshot(&first_render_snapshot, 40, 8)[(1, 2)].symbol(),
        "\u{1b}]8;id=koshi-1-17\u{1b}\\a"
    );
    assert_eq!(
        render_test_snapshot(&second_render_snapshot, 40, 8)[(1, 2)].symbol(),
        "\u{1b}]8;id=koshi-2-17\u{1b}\\b"
    );
}

#[test]
fn a_linked_cell_symbol_holds_no_uri() {
    let mut grid = Grid::build_blank(4, 38, TermStyle::default());
    *grid.get_cell_mut(0, 0).unwrap() = Cell::from_character('n', 1, build_linked_cell_style(3));
    let uri = format!("https://example.com/{}", "a".repeat(1000));
    let render_snapshot =
        build_linked_render_snapshot(grid, vec![build_test_pane_hyperlink(3, &uri)], 4);
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);

    // The symbol holds the written id and the glyph, and no part of the URI.
    assert_eq!(
        render_buffer[(1, 2)].symbol(),
        "\u{1b}]8;id=koshi-4-17\u{1b}\\n"
    );
    assert!(!render_buffer[(1, 2)].symbol().contains(&uri));
}

#[test]
fn a_changed_hyperlink_list_lists_no_rows_and_a_changed_hyperlink_pane_number_neither() {
    // A link entry that changed draws another symbol on cells whose rows did
    // not change, and the answer is `None`.
    let (previous_render_snapshot, _) = build_one_grid_render_snapshot();
    let mut next_render_snapshot = previous_render_snapshot.clone();
    next_render_snapshot.pane_snapshots[0].hyperlinks =
        vec![build_test_pane_hyperlink(3, "https://example.com")];
    assert_eq!(
        list_core_changed_screen_rows(&previous_render_snapshot, &next_render_snapshot),
        None
    );

    let mut next_render_snapshot = previous_render_snapshot.clone();
    next_render_snapshot.pane_snapshots[0].hyperlink_pane_number = NonZeroU32::new(4);
    assert_eq!(
        list_core_changed_screen_rows(&previous_render_snapshot, &next_render_snapshot),
        None
    );
}

#[test]
fn a_snapshot_with_no_hyperlink_pane_number_draws_no_link_symbol() {
    // A server-built snapshot holds no hyperlink pane number, and its linked
    // cells draw their glyph alone.
    let mut grid = Grid::build_blank(4, 38, TermStyle::default());
    *grid.get_cell_mut(0, 0).unwrap() = Cell::from_character('n', 1, build_linked_cell_style(3));
    let mut render_snapshot = build_content_render_snapshot(
        grid,
        build_cell_rect(0, 1, 40, 6),
        false,
        Size {
            column_count: 40,
            row_count: 8,
        },
    );
    render_snapshot.pane_snapshots[0].hyperlinks =
        vec![build_test_pane_hyperlink(3, "https://example.com/notes")];
    assert_eq!(
        render_snapshot.pane_snapshots[0].hyperlink_pane_number,
        None
    );
    let render_buffer = render_test_snapshot(&render_snapshot, 40, 8);

    assert_eq!(render_buffer[(1, 2)].symbol(), "n");
    assert_eq!(render_buffer[(1, 2)].diff_option, CellDiffOption::None);
}

/// An `80x8` frame of one focused pane and one unfocused pane, both in
/// `~/api`, named `claude` and `zsh`.
fn build_two_named_panes_snapshot() -> RenderSnapshot {
    let focused_pane_id = PaneId::new();
    let other_pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "sess",
        &[("shell", true)],
        &[
            (focused_pane_id, build_cell_rect(0, 1, 40, 6), true),
            (other_pane_id, build_cell_rect(40, 1, 40, 6), true),
        ],
        Some(focused_pane_id),
        LockMode::Normal,
        Size {
            column_count: 80,
            row_count: 8,
        },
    );
    for (pane_snapshot, pane_name) in render_snapshot
        .pane_snapshots
        .iter_mut()
        .zip(["claude", "zsh"])
    {
        pane_snapshot.pane_name = Some(pane_name.to_string());
        pane_snapshot.pane_folder = Some("~/api".to_string());
    }
    render_snapshot
}

#[test]
fn a_top_border_reads_the_name_bold_on_the_focused_pane_and_the_folder_in_the_quiet_color() {
    let theme = Theme::default();

    let render_buffer = render_test_snapshot(&build_two_named_panes_snapshot(), 80, 8);

    assert_eq!(
        format_rendered_row_text(&render_buffer, 1),
        "╭─── claude  ~/api ────────────────────╮╭─── zsh  ~/api ───────────────────────╮"
    );
    let get_text_style = |column_index: u16| {
        let cell = &render_buffer[(column_index, 1)];
        (cell.fg, cell.modifier)
    };
    assert_eq!(get_text_style(5), (Color::Reset, Modifier::BOLD));
    assert_eq!(get_text_style(45), (Color::Reset, Modifier::empty()));
    assert_eq!(
        get_text_style(13),
        (theme.compute_quiet_text_color(), Modifier::empty())
    );
}

#[test]
fn a_waiting_pane_marks_its_name_with_a_dot() {
    let mut render_snapshot = build_two_named_panes_snapshot();
    render_snapshot.pane_snapshots[1].is_waiting = true;
    let theme = Theme::default();

    let render_buffer = render_test_snapshot(&render_snapshot, 80, 8);

    assert_eq!(
        format_rendered_row_text(&render_buffer, 1),
        "╭─── claude  ~/api ────────────────────╮╭─── ● zsh  ~/api ─────────────────────╮"
    );
    assert_eq!(
        (render_buffer[(45, 1)].fg, render_buffer[(45, 1)].modifier),
        (theme.attention_border_color, Modifier::BOLD)
    );
}

/// The two bar rows of a `column_count`-wide, 12-row frame of the session
/// `quiet-lake`: the active tab `claude` in `~/storefront`, the tab `vim`
/// in `~/api`, and the waiting tab `pnpm` in `~/web`.
fn list_drawn_bar_rows(column_count: u16, lock_mode: LockMode) -> [String; 2] {
    let pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(
        "quiet-lake",
        &[("claude", true), ("vim", false), ("pnpm", false)],
        &[(pane_id, build_cell_rect(0, 1, column_count, 10), true)],
        Some(pane_id),
        lock_mode,
        Size {
            column_count,
            row_count: 12,
        },
    );
    for (tab_metadata, pane_folder) in render_snapshot
        .session_snapshot
        .tabs_metadata
        .iter_mut()
        .zip(["~/storefront", "~/api", "~/web"])
    {
        tab_metadata.pane_folder = Some(pane_folder.to_string());
    }
    render_snapshot.session_snapshot.tabs_metadata[2].has_waiting_pane = true;
    let render_buffer = render_frame_to_buffer(
        &render_snapshot,
        &build_whole_viewport_regions(column_count, 12),
        &Theme::default(),
        &build_lock_hint_keymap(),
        ViewerChrome::default(),
    );
    [0, 11].map(|row_index| format_rendered_row_text(&render_buffer, row_index))
}

#[test]
fn the_bars_of_a_40_column_and_an_80_column_screen_are_drawn_whole() {
    assert_eq!(
        list_drawn_bar_rows(40, LockMode::Normal),
        [
            " quiet-lake     1 claude        ●▶ ●  ⧉ ",
            " Ctrl +  l Lock                      [?]",
        ]
    );
    assert_eq!(
        list_drawn_bar_rows(80, LockMode::Locked),
        [
            " quiet-lake   1 claude ~/storefront   2 vim ~/api  ● 3 pnpm ~/web    ●  ⧉  LOCK ",
            " Ctrl +  l Lock                                                              [?]",
        ]
    );
}
