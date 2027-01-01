//! Tests for [`build_wire_frame`] and the placement preview builder: the
//! session, tab, slot, floating pane slot, client and per-pane scalars come
//! across unchanged; an image placement and its record travel apart; a large
//! image's frames stay under the frame cap; and a placement preview travels
//! field for field.

use std::num::NonZeroUsize;
use std::sync::Arc;

use koshi_core::geometry::SplitDirection;
use koshi_core::geometry::{Point, Rect, Size};
use koshi_core::ids::{ClientId, CommandId, PaneId, SessionId, TabId};
use koshi_core::lock::LockMode;
use koshi_core::mouse::MouseTracking;
use koshi_ipc::event::SessionEvent;
use koshi_ipc::frame::MAX_FRAME_IMAGE_CHUNK_BYTE_COUNT;
use koshi_ipc::image_chunk::build_image_chunk_frame_head;
use koshi_ipc::transport::MAX_FRAME_BYTE_COUNT;
use koshi_layout::mode::LayoutMode;
use koshi_layout::placement::PlacementTabSizes;
use koshi_layout::solver::{solve_layout_with_sizing, PaneSizing, StackHeader};
use koshi_layout::tree::{LayoutNode, SplitNode};
use koshi_renderer::snapshot::{
    ClientSnapshot, CursorSnapshot, FloatingPane, FloatingPaneSlot, GridView,
    ImagePlacementSnapshot, LayoutAreaSnapshot, PaneSlot, PaneSnapshot, PlacementSnapshot,
    RenderSnapshot, ScrollbackMetadata, SelectionSpans, SessionSnapshot, TabMetadata, TabSnapshot,
};
use koshi_terminal::graphics::{
    DecodedImage, GraphicsProtocol, ImageAction, ImageDimension, ImageDisplay, ImageRecord,
    SixelBackground,
};
use koshi_terminal::grid::state::{Cell, Grid};
use koshi_terminal::state::CursorShape;
use koshi_terminal::style::{Color, Style, UnderlineStyle};

use koshi_test_support::fixtures::build_floating_pane_id;

use super::*;
use crate::runtime::painted_update::PaintedUpdateSender;

/// The style the one written cell carries: every field set away from its
/// default.
fn build_test_style() -> Style {
    let mut test_style = Style::default();
    test_style.set_foreground_color(Color::Indexed(4));
    test_style.set_background_color(Color::Rgb(10, 20, 30));
    test_style.set_underline_color(Some(Color::Indexed(9)));
    test_style.set_bold(true);
    test_style.set_italic(true);
    test_style.set_reverse(true);
    test_style.set_faint(true);
    test_style.set_blinking(true);
    test_style.set_concealed(true);
    test_style.set_strikethrough(true);
    test_style.set_overlined(true);
    test_style.set_underline(UnderlineStyle::Curly);
    test_style
}

/// A 1×3 grid: a styled `e` carrying a combining acute accent (U+0301), then
/// two blank cells in the default style.
fn build_test_grid() -> Grid {
    let mut test_grid = Grid::build_blank(1, 3, Style::default());
    let written_cell = test_grid
        .get_cell_mut(0, 0)
        .expect("the grid has a cell at (0, 0)");
    *written_cell = Cell::from_character('e', 1, build_test_style());
    written_cell.push_combining('\u{301}');
    test_grid
}

/// One 2×1 Kitty placement with pixels that make byte and field mistakes easy
/// to see in the wire assertions.
fn build_image_placement_snapshot() -> ImagePlacementSnapshot {
    ImagePlacementSnapshot::from_image_record(
        41,
        Arc::new(ImageRecord {
            protocol: GraphicsProtocol::Kitty,
            image: (DecodedImage {
                pixel_width: 2,
                pixel_height: 1,
                rgba_bytes: vec![255, 0, 0, 255, 0, 255, 0, 255],
            })
            .into(),
            animation: None,
            action: ImageAction::TransmitAndDisplay,
            display: ImageDisplay {
                response_suppression_level: 0,
                requested_width: Some(ImageDimension::Cells(3)),
                requested_height: Some(ImageDimension::Pixels(1)),
                is_aspect_ratio_preserved: false,
                sixel_background: Some(SixelBackground::Preserve),
                image_id: Some(7),
                image_number: Some(8),
                placement_id: Some(9),
                usage_hints: 0x12,
                is_unicode_placeholder: true,
                requested_column_count: Some(2),
                requested_row_count: Some(1),
                z_index: -2,
                source_pixel_offset_x: Some(1),
                source_pixel_offset_y: Some(0),
                cell_pixel_offset_x: Some(6),
                cell_pixel_offset_y: Some(7),
                relative_image_id: None,
                relative_placement_id: None,
                relative_column_offset: 0,
                relative_row_offset: 0,
                should_move_cursor: false,
            },
            anchor: (0, 2),
        }),
        (0, 1),
        2,
        1,
    )
    .expect("test image placement is valid")
}

/// One pane holding [`build_test_grid`], scrolled 7 lines back, reporting any-motion mouse
/// tracking and a truncated scrollback of 500 retained lines.
fn build_pane_snapshot(pane_id: PaneId) -> PaneSnapshot {
    PaneSnapshot {
        pane_id,
        hyperlink_pane_number: None,
        hyperlinks: Vec::new(),
        pane_name: Some(String::from("~/work")),
        pane_folder: None,
        cursor_snapshot: CursorSnapshot {
            row_index: 0,
            column_index: 2,
            is_visible: true,
            is_blinking: true,
            shape: Some(CursorShape::Bar),
        },
        terminal_grid_view: Some(GridView::from_grid(&build_test_grid(), 7)),
        image_placement_snapshots: vec![build_image_placement_snapshot()],
        is_reverse_video: true,
        mouse_tracking: MouseTracking::AnyMotion,
        is_alternate_scroll_enabled: true,
        is_on_alternate_screen: false,
        view_top_row_index: 493,
        selection_spans: Some(SelectionSpans {
            row_spans: vec![(0, 1, 2)],
        }),
        has_selection: true,
        scrollback_metadata: ScrollbackMetadata {
            retained_line_count: 500,
        },
        is_waiting: false,
        input_sequences: None,
    }
}

/// A frame with one tab, two slots, and the two panes above.
pub(crate) fn build_render_snapshot(
    content_pane_id: PaneId,
    empty_pane_id: PaneId,
) -> RenderSnapshot {
    let tab_id = TabId::new();
    let other_tab_id = TabId::new();
    let client_id = ClientId::new();
    RenderSnapshot {
        session_snapshot: SessionSnapshot {
            session_id: SessionId::new(),
            session_name: String::from("session"),
            active_tab_snapshot: TabSnapshot {
                tab_id,
                tab_name: String::from("tab"),
                layout_area: LayoutAreaSnapshot {
                    solved_size: Size {
                        column_count: 10,
                        row_count: 3,
                    },
                    pane_slots: vec![
                        PaneSlot {
                            pane_id: content_pane_id,
                            outer_rect: Rect {
                                origin: Point { column: 0, row: 0 },
                                size: Size {
                                    column_count: 5,
                                    row_count: 3,
                                },
                            },
                            content_rect: Some(Rect {
                                origin: Point { column: 1, row: 1 },
                                size: Size {
                                    column_count: 3,
                                    row_count: 1,
                                },
                            }),
                            is_visible: true,
                            is_suppressed: false,
                        },
                        PaneSlot {
                            pane_id: empty_pane_id,
                            outer_rect: Rect {
                                origin: Point { column: 5, row: 0 },
                                size: Size {
                                    column_count: 5,
                                    row_count: 3,
                                },
                            },
                            content_rect: None,
                            is_visible: false,
                            is_suppressed: true,
                        },
                    ],
                    stack_headers: Vec::new(),
                    layout_mode: LayoutMode::Fullscreen {
                        focused_pane_id: content_pane_id,
                    },
                    is_every_pane_suppressed: false,
                    gap_cell_count: 0,
                },
                last_pane_placement: None,
            },
            tabs_metadata: vec![
                TabMetadata {
                    tab_id,
                    tab_name: String::from("tab"),
                    tab_index: 0,
                    is_active: true,
                    has_waiting_pane: false,
                    pane_name: None,
                    pane_folder: None,
                },
                TabMetadata {
                    tab_id: other_tab_id,
                    tab_name: String::from("other"),
                    tab_index: 1,
                    is_active: false,
                    has_waiting_pane: false,
                    pane_name: None,
                    pane_folder: None,
                },
            ],
            floating_pane_slots: Vec::new(),
            floating_panes: Vec::new(),
            peers: Vec::new(),
            waiting_pane_count: 0,
        },
        pane_snapshots: vec![
            build_pane_snapshot(content_pane_id),
            PaneSnapshot::from_empty_pane(empty_pane_id),
        ],
        client_snapshot: ClientSnapshot {
            client_id,
            color_index: 0,
            label: String::new(),
            viewport_size: Size {
                column_count: 20,
                row_count: 6,
            },
            active_tab_id: tab_id,
            focused_pane_id: Some(content_pane_id),
            active_tab_focused_pane_id: Some(content_pane_id),
            lock_mode: LockMode::Locked,
            last_settled_lock_command_id: Some(CommandId::new()),
            last_applied_floating_pane_move_command_id: Some(CommandId::new()),
            is_mouse_selection_enabled: true,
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

#[test]
fn an_oversized_image_frame_splits_into_bounded_wire_events() {
    let source_pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(source_pane_id, PaneId::new());
    let image_record = Arc::new(ImageRecord {
        protocol: GraphicsProtocol::Kitty,
        image: (DecodedImage {
            pixel_width: 4_096,
            pixel_height: 1_024,
            rgba_bytes: vec![0x7f; 16 * 1024 * 1024],
        })
        .into(),
        animation: None,
        action: ImageAction::Display,
        display: ImageDisplay::default(),
        anchor: (0, 0),
    });
    render_snapshot.pane_snapshots[0].image_placement_snapshots[0] =
        ImagePlacementSnapshot::from_image_record(41, Arc::clone(&image_record), (0, 0), 2, 1)
            .expect("test image placement is valid");
    let painted_frame = build_wire_frame(&render_snapshot);

    let part_payloads = PaintedUpdateSender::new()
        .build_update_frames(&render_snapshot, &painted_frame, false)
        .expect("the painted update fits the frame cap")
        .expect("a first update is sent");
    assert_eq!(part_payloads.len(), 1);
    assert!(part_payloads[0].len() <= MAX_FRAME_BYTE_COUNT as usize);

    let image_transfer = build_wire_image_transfer(1, &image_record);
    assert_eq!(image_transfer.image_content_id, 1);
    assert_eq!(image_transfer.image_byte_count, 16 * 1024 * 1024);
    assert!(
        serde_json::to_vec(&SessionEvent::ImageContentStart { image_transfer })
            .expect("the image start encodes")
            .len()
            <= MAX_FRAME_BYTE_COUNT as usize
    );

    let image_chunks: Vec<(u64, bool, usize)> = build_wire_image_chunk_sources(&image_record)
        .map(|(byte_offset, is_last, chunk_bytes)| (byte_offset, is_last, chunk_bytes.len()))
        .collect();
    let expected_image_chunks: Vec<(u64, bool, usize)> = (0..16u64)
        .map(|chunk_index| {
            (
                chunk_index * 1024 * 1024,
                chunk_index == 15,
                MAX_FRAME_IMAGE_CHUNK_BYTE_COUNT,
            )
        })
        .collect();
    assert_eq!(image_chunks, expected_image_chunks);
    for (byte_offset, is_last_chunk, chunk_bytes) in build_wire_image_chunk_sources(&image_record) {
        let chunk_frame_head = build_image_chunk_frame_head(1, byte_offset, is_last_chunk);
        assert!(chunk_frame_head.len() + chunk_bytes.len() <= MAX_FRAME_BYTE_COUNT as usize);
    }
}

#[test]
fn a_placement_preview_travels_field_for_field() {
    let (source_pane_id, other_pane_id) = (PaneId::new(), PaneId::new());
    let tab_id = TabId::new();
    let layout_tree = LayoutNode::Split(SplitNode::with_equal_weights(
        SplitDirection::Horizontal,
        vec![
            LayoutNode::Pane(source_pane_id),
            LayoutNode::Pane(other_pane_id),
        ],
    ));
    let tab_size = Size {
        column_count: 40,
        row_count: 10,
    };
    let pane_sizing = PaneSizing::default();
    let layout_solve = solve_layout_with_sizing(
        &layout_tree,
        Rect::from_size_at_origin(tab_size),
        pane_sizing,
    );
    let tab_snapshot = TabSnapshot {
        tab_id,
        tab_name: String::from("work"),
        layout_area: LayoutAreaSnapshot::from_layout_solve(
            &layout_solve,
            tab_size,
            LayoutMode::Tiled,
            pane_sizing.gap_cell_count,
        ),
        last_pane_placement: None,
    };
    let insertion_tab_sizes = PlacementTabSizes {
        destination_tab_size: Some(tab_size),
        source_tab_size: None,
    };
    let placement_preview = PlacementPreview::Available(Box::new(PlacementSnapshot {
        source_pane_id,
        source: PlacementSource::Tiled(Box::new(PlacementTabSnapshot {
            layout_tree: layout_tree.clone(),
            focus_history: vec![source_pane_id],
            tab_snapshot: tab_snapshot.clone(),
        })),
        destination_tab_id: tab_id,
        destination_tab_snapshot: None,
        pane_sizing,
        insertion_tab_sizes,
        swap_tab_sizes: Vec::new(),
    }));

    let wire_placement_preview = build_wire_placement_preview(&placement_preview);

    let expected_wire_placement_snapshot = WirePlacementSnapshot {
        source_pane_id,
        source: WirePlacementSource::Tiled(Box::new(WirePlacementTabSnapshot {
            layout_tree,
            focus_history: vec![source_pane_id],
            tab_snapshot: build_wire_tab(&tab_snapshot),
        })),
        destination_tab_id: tab_id,
        destination_tab_snapshot: None,
        pane_sizing: WirePlacementSizing::from(pane_sizing),
        insertion_tab_sizes,
        swap_tab_sizes: Vec::new(),
    };
    assert_eq!(expected_wire_placement_snapshot.validate(), Ok(()));
    assert_eq!(
        wire_placement_preview,
        WirePlacementPreview::Available(Box::new(expected_wire_placement_snapshot))
    );
    assert_eq!(
        build_wire_placement_preview(&PlacementPreview::Unavailable {
            source_pane_id,
            destination_tab_id: tab_id,
        }),
        WirePlacementPreview::Unavailable {
            source_pane_id,
            destination_tab_id: tab_id,
        }
    );
}

#[test]
fn a_pane_with_no_grid_travels_with_its_remaining_fields_at_rest() {
    let empty_pane_id = PaneId::new();
    let painted_frame = build_wire_frame(&build_render_snapshot(PaneId::new(), empty_pane_id));

    let pane_snapshot = &painted_frame.pane_snapshots[1];
    assert_eq!(pane_snapshot.pane_id, empty_pane_id);
    assert_eq!(pane_snapshot.pane_name, None);
    assert_eq!(pane_snapshot.image_placement_snapshots, Vec::new());
    assert_eq!(pane_snapshot.mouse_tracking, MouseTracking::Off);
    assert!(!pane_snapshot.is_reverse_video);
    assert!(!pane_snapshot.is_alternate_scroll_enabled);
    assert!(!pane_snapshot.is_on_alt_screen);
    assert_eq!(pane_snapshot.selection_spans, None);
    assert!(!pane_snapshot.has_selection);
}

#[test]
fn the_title_mode_and_selection_scalars_come_through_unchanged() {
    let source_pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(source_pane_id, PaneId::new());
    render_snapshot.pane_snapshots[0].is_waiting = true;
    let painted_frame = build_wire_frame(&render_snapshot);

    let pane_snapshot = &painted_frame.pane_snapshots[0];
    assert_eq!(pane_snapshot.pane_id, source_pane_id);
    assert_eq!(pane_snapshot.mouse_tracking, MouseTracking::AnyMotion);
    assert_eq!(pane_snapshot.pane_name, Some(String::from("~/work")));
    assert!(pane_snapshot.is_reverse_video);
    assert!(pane_snapshot.is_alternate_scroll_enabled);
    assert!(!pane_snapshot.is_on_alt_screen);
    assert!(pane_snapshot.has_selection);
    assert_eq!(
        pane_snapshot.selection_spans,
        Some(FrameSelection {
            row_spans: vec![(0, 1, 2)],
        })
    );
    assert_eq!(
        painted_frame
            .pane_snapshots
            .iter()
            .map(|frame_pane| frame_pane.is_waiting)
            .collect::<Vec<_>>(),
        [true, false]
    );
}

#[test]
fn an_image_placement_and_its_record_travel_in_separate_values() {
    let source_pane_id = PaneId::new();
    let source_render_snapshot = build_render_snapshot(source_pane_id, PaneId::new());
    let image_record = source_render_snapshot.pane_snapshots[0].image_placement_snapshots[0]
        .clone_image_record()
        .expect("the source placement has image content");
    let painted_frame = build_wire_frame(&source_render_snapshot);
    let image_placement = &painted_frame.pane_snapshots[0].image_placement_snapshots[0];
    let image_transfer = build_wire_image_transfer(image_placement.image_content_id, &image_record);

    assert_eq!(image_placement.placement_id, 41);
    assert_eq!(image_placement.image_content_id, 1);
    assert_eq!(image_placement.anchor_cell, (0, 1));
    assert_eq!(image_placement.column_count, 2);
    assert_eq!(image_placement.row_count, 1);
    assert_eq!(image_transfer.image_content_id, 1);
    assert_eq!(
        image_transfer.image_record.protocol,
        FrameGraphicsProtocol::Kitty
    );
    assert_eq!(
        image_transfer.image_record.image_action,
        FrameImageAction::TransmitAndDisplay
    );
    assert_eq!(image_transfer.image_record.pixel_width, 2);
    assert_eq!(image_transfer.image_record.pixel_height, 1);
    assert_eq!(image_transfer.image_byte_count, 8);
    assert_eq!(
        image_record.image.rgba_bytes,
        vec![255, 0, 0, 255, 0, 255, 0, 255]
    );
    assert_eq!(image_transfer.image_record.display.image_id, Some(7));
    assert_eq!(image_transfer.image_record.display.image_number, Some(8));
    assert_eq!(image_transfer.image_record.display.placement_id, Some(9));
    assert_eq!(
        image_transfer.image_record.display.requested_width,
        Some(FrameImageDimension::Cells(3))
    );
    assert_eq!(
        image_transfer.image_record.display.requested_height,
        Some(FrameImageDimension::Pixels(1))
    );
    assert!(
        !image_transfer
            .image_record
            .display
            .is_aspect_ratio_preserved
    );
    assert_eq!(
        image_transfer.image_record.display.sixel_background,
        Some(FrameSixelBackground::Preserve)
    );
    assert_eq!(image_transfer.image_record.display.usage_hints, 0x12);
    assert!(image_transfer.image_record.display.is_unicode_placeholder);
    assert_eq!(
        image_transfer.image_record.display.requested_column_count,
        Some(2)
    );
    assert_eq!(
        image_transfer.image_record.display.requested_row_count,
        Some(1)
    );
    assert_eq!(image_transfer.image_record.display.z_index, -2);
    assert_eq!(
        image_transfer.image_record.display.source_pixel_offset_x,
        Some(1)
    );
    assert_eq!(
        image_transfer.image_record.display.source_pixel_offset_y,
        Some(0)
    );
    assert_eq!(
        image_transfer.image_record.display.cell_pixel_offset_x,
        Some(6)
    );
    assert_eq!(
        image_transfer.image_record.display.cell_pixel_offset_y,
        Some(7)
    );
    assert!(!image_transfer.image_record.display.should_move_cursor);
    assert_eq!(image_transfer.image_record.anchor_cell, (0, 2));
}

#[test]
fn floating_pane_slots_copy_straight_across_back_to_front() {
    let mut render_snapshot = build_render_snapshot(PaneId::new(), PaneId::new());
    let (lower_floating_pane_id, upper_floating_pane_id) = (PaneId::new(), PaneId::new());
    let lower_outer_rect = Rect {
        origin: Point { column: 2, row: 1 },
        size: Size {
            column_count: 8,
            row_count: 5,
        },
    };
    let upper_outer_rect = Rect {
        origin: Point { column: 6, row: 0 },
        size: Size {
            column_count: 6,
            row_count: 6,
        },
    };
    let collapsed_pane_id = PaneId::new();
    let collapsed_header_rect = Rect {
        origin: Point { column: 0, row: 0 },
        size: Size {
            column_count: 6,
            row_count: 1,
        },
    };
    let stack_header = StackHeader {
        pane_id: collapsed_pane_id,
        header_rect: collapsed_header_rect,
        member_index: 0,
        member_count: 2,
    };
    let lower_pane_rect = Rect {
        origin: Point { column: 0, row: 0 },
        size: Size {
            column_count: 8,
            row_count: 4,
        },
    };
    let upper_pane_rect = Rect {
        origin: Point { column: 0, row: 1 },
        size: Size {
            column_count: 6,
            row_count: 4,
        },
    };
    render_snapshot.session_snapshot.floating_pane_slots = vec![
        FloatingPaneSlot {
            floating_pane_id: build_floating_pane_id(lower_floating_pane_id),
            pane_id: lower_floating_pane_id,
            outer_rect: lower_outer_rect,
            is_pinned: false,
            layout_area: LayoutAreaSnapshot {
                solved_size: lower_pane_rect.size,
                pane_slots: vec![PaneSlot {
                    pane_id: lower_floating_pane_id,
                    outer_rect: lower_pane_rect,
                    content_rect: Some(lower_pane_rect.compute_inner_with_border()),
                    is_visible: true,
                    is_suppressed: false,
                }],
                stack_headers: Vec::new(),
                layout_mode: LayoutMode::Tiled,
                is_every_pane_suppressed: false,
                gap_cell_count: 0,
            },
        },
        FloatingPaneSlot {
            floating_pane_id: build_floating_pane_id(upper_floating_pane_id),
            pane_id: upper_floating_pane_id,
            outer_rect: upper_outer_rect,
            is_pinned: true,
            layout_area: LayoutAreaSnapshot {
                solved_size: Size {
                    column_count: 6,
                    row_count: 5,
                },
                pane_slots: vec![
                    PaneSlot {
                        pane_id: collapsed_pane_id,
                        outer_rect: collapsed_header_rect,
                        content_rect: None,
                        is_visible: false,
                        is_suppressed: true,
                    },
                    PaneSlot {
                        pane_id: upper_floating_pane_id,
                        outer_rect: upper_pane_rect,
                        content_rect: Some(upper_pane_rect.compute_inner_with_border()),
                        is_visible: true,
                        is_suppressed: false,
                    },
                ],
                stack_headers: vec![stack_header],
                layout_mode: LayoutMode::Fullscreen {
                    focused_pane_id: upper_floating_pane_id,
                },
                is_every_pane_suppressed: false,
                gap_cell_count: 1,
            },
        },
    ];
    let minimized_pane_id = PaneId::new();
    let untitled_minimized_pane_id = PaneId::new();
    render_snapshot.session_snapshot.floating_panes = vec![
        FloatingPane::Shown {
            floating_pane_id: build_floating_pane_id(upper_floating_pane_id),
            pane_id: upper_floating_pane_id,
        },
        FloatingPane::Minimized {
            floating_pane_id: build_floating_pane_id(minimized_pane_id),
            pane_id: minimized_pane_id,
            pane_name: Some("htop".to_string()),
            pane_folder: None,
            pane_count: NonZeroUsize::new(3).expect("3 is above 0"),
            is_waiting: true,
        },
        FloatingPane::Shown {
            floating_pane_id: build_floating_pane_id(lower_floating_pane_id),
            pane_id: lower_floating_pane_id,
        },
        FloatingPane::Minimized {
            floating_pane_id: build_floating_pane_id(untitled_minimized_pane_id),
            pane_id: untitled_minimized_pane_id,
            pane_name: None,
            pane_folder: None,
            pane_count: NonZeroUsize::MIN,
            is_waiting: false,
        },
    ];

    let painted_frame = build_wire_frame(&render_snapshot);

    assert_eq!(
        painted_frame.session_snapshot.floating_pane_slots,
        [
            FrameFloatingPaneSlot {
                floating_pane_id: build_floating_pane_id(lower_floating_pane_id),
                pane_id: lower_floating_pane_id,
                outer_rect: lower_outer_rect,
                is_pinned: false,
                layout_area: FrameLayoutArea {
                    solved_size: lower_pane_rect.size,
                    pane_slots: vec![FrameSlot {
                        pane_id: lower_floating_pane_id,
                        outer_rect: lower_pane_rect,
                        content_rect: Some(lower_pane_rect.compute_inner_with_border()),
                        is_visible: true,
                        is_suppressed: false,
                    }],
                    stack_headers: Vec::new(),
                    layout_mode: LayoutMode::Tiled,
                    is_every_pane_suppressed: false,
                    gap_cell_count: 0,
                },
            },
            FrameFloatingPaneSlot {
                floating_pane_id: build_floating_pane_id(upper_floating_pane_id),
                pane_id: upper_floating_pane_id,
                outer_rect: upper_outer_rect,
                is_pinned: true,
                layout_area: FrameLayoutArea {
                    solved_size: Size {
                        column_count: 6,
                        row_count: 5,
                    },
                    pane_slots: vec![
                        FrameSlot {
                            pane_id: collapsed_pane_id,
                            outer_rect: collapsed_header_rect,
                            content_rect: None,
                            is_visible: false,
                            is_suppressed: true,
                        },
                        FrameSlot {
                            pane_id: upper_floating_pane_id,
                            outer_rect: upper_pane_rect,
                            content_rect: Some(upper_pane_rect.compute_inner_with_border()),
                            is_visible: true,
                            is_suppressed: false,
                        },
                    ],
                    stack_headers: vec![stack_header],
                    layout_mode: LayoutMode::Fullscreen {
                        focused_pane_id: upper_floating_pane_id,
                    },
                    is_every_pane_suppressed: false,
                    gap_cell_count: 1,
                },
            },
        ]
    );
    assert_eq!(
        painted_frame.session_snapshot.floating_panes,
        [
            FrameFloatingPane::Shown {
                floating_pane_id: build_floating_pane_id(upper_floating_pane_id),
                pane_id: upper_floating_pane_id,
            },
            FrameFloatingPane::Minimized {
                floating_pane_id: build_floating_pane_id(minimized_pane_id),
                pane_id: minimized_pane_id,
                pane_name: Some("htop".to_string()),
                pane_folder: None,
                pane_count: NonZeroUsize::new(3).expect("3 is above 0"),
                is_waiting: true,
            },
            FrameFloatingPane::Shown {
                floating_pane_id: build_floating_pane_id(lower_floating_pane_id),
                pane_id: lower_floating_pane_id,
            },
            FrameFloatingPane::Minimized {
                floating_pane_id: build_floating_pane_id(untitled_minimized_pane_id),
                pane_id: untitled_minimized_pane_id,
                pane_name: None,
                pane_folder: None,
                pane_count: NonZeroUsize::MIN,
                is_waiting: false,
            },
        ]
    );
}

#[test]
fn the_session_tab_slot_and_client_fields_copy_straight_across() {
    let focused_pane_id = PaneId::new();
    let empty_pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(focused_pane_id, empty_pane_id);
    render_snapshot.client_snapshot.color_index = 300;
    render_snapshot.client_snapshot.active_tab_focused_pane_id = Some(empty_pane_id);
    render_snapshot
        .client_snapshot
        .last_applied_placement_command_id = Some(CommandId::new());
    render_snapshot.client_snapshot.typed_pane_id = Some(focused_pane_id);
    render_snapshot
        .client_snapshot
        .input_pane_moved_by_others_count = 4;
    render_snapshot.client_snapshot.dropped_input_request_count = 5;
    render_snapshot.session_snapshot.tabs_metadata[1].has_waiting_pane = true;
    render_snapshot.session_snapshot.waiting_pane_count = 2;

    let painted_frame = build_wire_frame(&render_snapshot);

    assert_eq!(painted_frame.session_snapshot.waiting_pane_count, 2);
    assert_eq!(
        painted_frame.session_snapshot.session_id,
        render_snapshot.session_snapshot.session_id
    );
    assert_eq!(
        painted_frame.session_snapshot.session_name,
        String::from("session")
    );
    assert_eq!(
        painted_frame.session_snapshot.active_tab_snapshot.tab_id,
        render_snapshot.session_snapshot.active_tab_snapshot.tab_id
    );
    assert_eq!(
        painted_frame.session_snapshot.active_tab_snapshot.tab_name,
        String::from("tab")
    );
    assert_eq!(
        painted_frame
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .solved_size,
        Size {
            column_count: 10,
            row_count: 3
        }
    );
    assert_eq!(
        painted_frame
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .stack_headers,
        Vec::new()
    );
    assert_eq!(
        painted_frame
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .layout_mode,
        LayoutMode::Fullscreen { focused_pane_id }
    );
    assert!(
        !painted_frame
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .is_every_pane_suppressed
    );
    assert_eq!(
        painted_frame
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .pane_slots,
        vec![
            FrameSlot {
                pane_id: focused_pane_id,
                outer_rect: Rect {
                    origin: Point { column: 0, row: 0 },
                    size: Size {
                        column_count: 5,
                        row_count: 3
                    },
                },
                content_rect: Some(Rect {
                    origin: Point { column: 1, row: 1 },
                    size: Size {
                        column_count: 3,
                        row_count: 1
                    },
                }),
                is_visible: true,
                is_suppressed: false,
            },
            FrameSlot {
                pane_id: empty_pane_id,
                outer_rect: Rect {
                    origin: Point { column: 5, row: 0 },
                    size: Size {
                        column_count: 5,
                        row_count: 3
                    },
                },
                content_rect: None,
                is_visible: false,
                is_suppressed: true,
            },
        ]
    );
    assert_eq!(
        painted_frame.session_snapshot.tab_snapshots,
        vec![
            FrameTabMetadata {
                tab_id: render_snapshot.session_snapshot.active_tab_snapshot.tab_id,
                tab_name: String::from("tab"),
                tab_index: 0,
                is_active: true,
                has_waiting_pane: false,
                pane_name: None,
                pane_folder: None,
            },
            FrameTabMetadata {
                tab_id: render_snapshot.session_snapshot.tabs_metadata[1].tab_id,
                tab_name: String::from("other"),
                tab_index: 1,
                is_active: false,
                has_waiting_pane: true,
                pane_name: None,
                pane_folder: None,
            },
        ]
    );
    assert_eq!(
        painted_frame.client_snapshot,
        FrameClient {
            client_id: render_snapshot.client_snapshot.client_id,
            color_index: 300,
            label: String::new(),
            viewport_size: Size {
                column_count: 20,
                row_count: 6
            },
            active_tab_id: render_snapshot.session_snapshot.active_tab_snapshot.tab_id,
            focused_pane_id: Some(focused_pane_id),
            active_tab_focused_pane_id: Some(empty_pane_id),
            lock_mode: LockMode::Locked,
            last_settled_lock_command_id: render_snapshot
                .client_snapshot
                .last_settled_lock_command_id,
            last_applied_floating_pane_move_command_id: render_snapshot
                .client_snapshot
                .last_applied_floating_pane_move_command_id,
            last_applied_placement_command_id: render_snapshot
                .client_snapshot
                .last_applied_placement_command_id,
            is_mouse_selection_enabled: true,
            typed_pane_id: Some(focused_pane_id),
            input_pane_moved_by_others_count: 4,
            dropped_input_request_count: 5,
            last_taken_request_id: 0,
            input_refusal_count: 0,
        }
    );
}

#[test]
fn the_tab_gap_travels_with_the_frame() {
    let focused_pane_id = PaneId::new();
    let empty_pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(focused_pane_id, empty_pane_id);
    render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .gap_cell_count = 2;

    let painted_frame = build_wire_frame(&render_snapshot);

    assert_eq!(
        painted_frame
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .gap_cell_count,
        2
    );
}

#[test]
fn the_tab_stack_headers_and_all_suppressed_flag_travel_with_the_frame() {
    let focused_pane_id = PaneId::new();
    let empty_pane_id = PaneId::new();
    let stack_header = StackHeader {
        pane_id: empty_pane_id,
        header_rect: Rect {
            origin: Point { column: 5, row: 0 },
            size: Size {
                column_count: 5,
                row_count: 1,
            },
        },
        member_index: 1,
        member_count: 2,
    };
    let mut render_snapshot = build_render_snapshot(focused_pane_id, empty_pane_id);
    render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .stack_headers = vec![stack_header];
    render_snapshot
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .is_every_pane_suppressed = true;

    let painted_frame = build_wire_frame(&render_snapshot);

    assert_eq!(
        painted_frame
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .stack_headers,
        vec![stack_header]
    );
    assert!(
        painted_frame
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .is_every_pane_suppressed
    );
}

/// The link entry `hyperlink_id_number` of link number `link_number` and
/// `uri`, in the renderer's form.
fn build_test_pane_hyperlink(
    hyperlink_id_number: u16,
    link_number: u64,
    uri: &str,
) -> koshi_renderer::snapshot::PaneHyperlink {
    koshi_renderer::snapshot::PaneHyperlink {
        hyperlink_id: koshi_terminal::style::HyperlinkId::from_number(hyperlink_id_number)
            .expect("the id is in range"),
        link_number,
        uri: Arc::from(uri),
    }
}

#[test]
fn a_pane_travels_its_visible_links_in_row_order() {
    let source_pane_id = PaneId::new();
    let mut render_snapshot = build_render_snapshot(source_pane_id, PaneId::new());
    render_snapshot.pane_snapshots[0].hyperlinks = vec![
        build_test_pane_hyperlink(3, 17, "https://example.com/notes"),
        build_test_pane_hyperlink(4, 18, "https://example.com/other"),
    ];
    let painted_frame = build_wire_frame(&render_snapshot);

    assert_eq!(
        painted_frame.pane_snapshots[0].hyperlinks,
        vec![
            FrameHyperlink {
                hyperlink_id: 3,
                link_number: 17,
                uri: String::from("https://example.com/notes"),
            },
            FrameHyperlink {
                hyperlink_id: 4,
                link_number: 18,
                uri: String::from("https://example.com/other"),
            },
        ]
    );
    // A pane that shows no link travels with no field.
    assert_eq!(painted_frame.pane_snapshots[1].hyperlinks, Vec::new());
}

/// The entry numbers a pane's wire hyperlinks name, with their URI lengths.
fn list_frame_hyperlink_shape(frame_hyperlinks: &[FrameHyperlink]) -> Vec<(u16, u64, usize)> {
    frame_hyperlinks
        .iter()
        .map(|frame_hyperlink| {
            (
                frame_hyperlink.hyperlink_id,
                frame_hyperlink.link_number,
                frame_hyperlink.uri.len(),
            )
        })
        .collect()
}

#[test]
fn a_frame_past_one_mib_of_uris_leaves_out_the_entries_that_do_not_fit() {
    let almost_half_budget_uri = "a".repeat(MAX_FRAME_HYPERLINK_BYTE_COUNT / 2 - 8);
    let half_budget_uri = "b".repeat(MAX_FRAME_HYPERLINK_BYTE_COUNT / 2);
    let small_uri = "c".repeat(16);
    let large_uri = "d".repeat(32);

    // The first pane takes all but 8 bytes of the budget, and neither entry of
    // the second pane fits.
    let mut render_snapshot = build_render_snapshot(PaneId::new(), PaneId::new());
    render_snapshot.pane_snapshots[0].hyperlinks = vec![
        build_test_pane_hyperlink(3, 17, &half_budget_uri),
        build_test_pane_hyperlink(4, 18, &almost_half_budget_uri),
    ];
    render_snapshot.pane_snapshots[1].hyperlinks = vec![
        build_test_pane_hyperlink(5, 19, &large_uri),
        build_test_pane_hyperlink(6, 20, &small_uri),
    ];
    let painted_frame = build_wire_frame(&render_snapshot);
    assert_eq!(
        list_frame_hyperlink_shape(&painted_frame.pane_snapshots[0].hyperlinks),
        vec![
            (3, 17, MAX_FRAME_HYPERLINK_BYTE_COUNT / 2),
            (4, 18, MAX_FRAME_HYPERLINK_BYTE_COUNT / 2 - 8),
        ]
    );
    assert_eq!(painted_frame.pane_snapshots[1].hyperlinks, Vec::new());

    // The first pane takes all but 16 bytes of the budget: the second pane's
    // first entry does not fit, and its second one still joins.
    let mut render_snapshot = build_render_snapshot(PaneId::new(), PaneId::new());
    render_snapshot.pane_snapshots[0].hyperlinks = vec![build_test_pane_hyperlink(
        3,
        17,
        &"a".repeat(MAX_FRAME_HYPERLINK_BYTE_COUNT - 16),
    )];
    render_snapshot.pane_snapshots[1].hyperlinks = vec![
        build_test_pane_hyperlink(5, 19, &large_uri),
        build_test_pane_hyperlink(6, 20, &small_uri),
    ];
    let painted_frame = build_wire_frame(&render_snapshot);
    assert_eq!(
        list_frame_hyperlink_shape(&painted_frame.pane_snapshots[1].hyperlinks),
        vec![(6, 20, 16)]
    );
}
