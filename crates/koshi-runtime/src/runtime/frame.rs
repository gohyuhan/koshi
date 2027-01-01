//! The wire-frame builder: turning the in-process [`RenderSnapshot`] into the
//! [`PaintedFrame`] a client in another process draws.
//!
//! [`build_wire_frame`] is a plain field-for-field mapping of everything but
//! the rows, the cursor and the scroll position: the session, its solved
//! active tab, the tab-bar entries, the floating panes with their solved
//! trees, each pane's title,
//! modes, highlight and image placements, and the viewing client's own state.
//! Those parts already hold shared types
//! ([`Rect`](koshi_core::geometry::Rect),
//! [`Size`](koshi_core::geometry::Size),
//! [`StackHeader`](koshi_layout::solver::StackHeader),
//! [`LayoutMode`](koshi_layout::mode::LayoutMode),
//! [`MouseTracking`](koshi_core::mouse::MouseTracking)), so they copy straight
//! across. The rows, the cursor and the scroll position travel in the painted
//! update ([`crate::runtime::painted_update`]).
//!
//! `build_wire_placement_preview` maps a pane placement preview the same
//! way. The preview's panes travel in the frame's own pane list.

use koshi_core::ids::PaneId;
use koshi_ipc::frame::{
    FrameClient, FrameFloatingPane, FrameFloatingPaneSlot, FrameGraphicsProtocol, FrameHyperlink,
    FrameImageAction, FrameImageDimension, FrameImageDisplay, FrameImagePlacement,
    FrameImageRecordHeader, FrameImageTransfer, FrameLayoutArea, FramePane, FramePeer,
    FrameSelection, FrameSession, FrameSixelBackground, FrameSlot, FrameTab, FrameTabMetadata,
    PaintedFrame, MAX_FRAME_HYPERLINK_BYTE_COUNT, MAX_FRAME_IMAGE_CHUNK_BYTE_COUNT,
};
use koshi_ipc::placement::{
    PanePlacementPreview as WirePlacementPreview, PanePlacementSizing as WirePlacementSizing,
    PanePlacementSnapshot as WirePlacementSnapshot, PanePlacementSource as WirePlacementSource,
    PanePlacementTabSnapshot as WirePlacementTabSnapshot,
};
use koshi_renderer::snapshot::{
    FloatingPane, ImagePlacementSnapshot, LayoutAreaSnapshot, PaneSlot, PaneSnapshot,
    PlacementPreview, PlacementSource, PlacementTabSnapshot, RenderSnapshot, TabMetadata,
    TabSnapshot,
};
use koshi_terminal::graphics::{
    GraphicsProtocol, ImageAction, ImageDimension, ImageDisplay, ImageRecord, SixelBackground,
};

/// Turn one painted frame into the form its JSON part travels in.
///
/// Carries the session's identity, its solved active tab, the tab-bar entries,
/// the floating panes the viewing client shows, the other attached clients,
/// every pane's title, modes, highlight and image placements, and the viewing
/// client's own state.
#[must_use]
pub fn build_wire_frame(render_snapshot: &RenderSnapshot) -> PaintedFrame {
    let mut next_image_content_id = 1u64;
    build_wire_frame_with_content_ids(render_snapshot, |_, _| {
        let image_content_id = next_image_content_id;
        next_image_content_id = next_image_content_id.saturating_add(1);
        Some(image_content_id)
    })
}

/// Turn one painted frame into wire form with connection-selected image ids.
///
/// `assign_image_content_id` gives each image placement its connection-local
/// content id. A placement it gives `None` travels with its own content id,
/// no record header and `is_available` `false`.
#[must_use]
pub(crate) fn build_wire_frame_with_content_ids(
    render_snapshot: &RenderSnapshot,
    mut assign_image_content_id: impl FnMut(PaneId, &ImagePlacementSnapshot) -> Option<u64>,
) -> PaintedFrame {
    let session_snapshot = &render_snapshot.session_snapshot;
    let client_snapshot = &render_snapshot.client_snapshot;
    let mut remaining_hyperlink_byte_count = MAX_FRAME_HYPERLINK_BYTE_COUNT;
    PaintedFrame {
        session_snapshot: FrameSession {
            session_id: session_snapshot.session_id,
            session_name: session_snapshot.session_name.clone(),
            active_tab_snapshot: build_wire_tab(&session_snapshot.active_tab_snapshot),
            tab_snapshots: session_snapshot
                .tabs_metadata
                .iter()
                .map(build_wire_tab_metadata)
                .collect(),
            floating_pane_slots: session_snapshot
                .floating_pane_slots
                .iter()
                .map(|floating_pane_slot| FrameFloatingPaneSlot {
                    floating_pane_id: floating_pane_slot.floating_pane_id,
                    pane_id: floating_pane_slot.pane_id,
                    outer_rect: floating_pane_slot.outer_rect,
                    is_pinned: floating_pane_slot.is_pinned,
                    layout_area: build_wire_layout_area(&floating_pane_slot.layout_area),
                })
                .collect(),
            floating_panes: session_snapshot
                .floating_panes
                .iter()
                .map(|floating_pane| match floating_pane {
                    FloatingPane::Shown {
                        floating_pane_id,
                        pane_id,
                    } => FrameFloatingPane::Shown {
                        floating_pane_id: *floating_pane_id,
                        pane_id: *pane_id,
                    },
                    FloatingPane::Minimized {
                        floating_pane_id,
                        pane_id,
                        pane_name,
                        pane_folder,
                        pane_count,
                        is_waiting,
                    } => FrameFloatingPane::Minimized {
                        floating_pane_id: *floating_pane_id,
                        pane_id: *pane_id,
                        pane_name: pane_name.clone(),
                        pane_folder: pane_folder.clone(),
                        pane_count: *pane_count,
                        is_waiting: *is_waiting,
                    },
                })
                .collect(),
            waiting_pane_count: session_snapshot.waiting_pane_count,
            peers: session_snapshot
                .peers
                .iter()
                .map(|peer_snapshot| FramePeer {
                    client_id: peer_snapshot.client_id,
                    color_index: peer_snapshot.color_index,
                    label: peer_snapshot.label.clone(),
                    origin: peer_snapshot.origin,
                    typed_pane_id: peer_snapshot.typed_pane_id,
                    recent_input_pane_ids: peer_snapshot.recent_input_pane_ids.clone(),
                })
                .collect(),
        },
        pane_snapshots: render_snapshot
            .pane_snapshots
            .iter()
            .map(|pane_snapshot| {
                build_wire_pane(
                    pane_snapshot,
                    &mut assign_image_content_id,
                    &mut remaining_hyperlink_byte_count,
                )
            })
            .collect(),
        client_snapshot: FrameClient {
            client_id: client_snapshot.client_id,
            color_index: client_snapshot.color_index,
            label: client_snapshot.label.clone(),
            viewport_size: client_snapshot.viewport_size,
            active_tab_id: client_snapshot.active_tab_id,
            focused_pane_id: client_snapshot.focused_pane_id,
            active_tab_focused_pane_id: client_snapshot.active_tab_focused_pane_id,
            lock_mode: client_snapshot.lock_mode,
            last_settled_lock_command_id: client_snapshot.last_settled_lock_command_id,
            last_applied_floating_pane_move_command_id: client_snapshot
                .last_applied_floating_pane_move_command_id,
            last_applied_placement_command_id: client_snapshot.last_applied_placement_command_id,
            is_mouse_selection_enabled: client_snapshot.is_mouse_selection_enabled,
            typed_pane_id: client_snapshot.typed_pane_id,
            input_pane_moved_by_others_count: client_snapshot.input_pane_moved_by_others_count,
            dropped_input_request_count: client_snapshot.dropped_input_request_count,
            last_taken_request_id: client_snapshot.last_taken_request_id,
            input_refusal_count: client_snapshot.input_refusal_count,
        },
    }
}

/// Turn a pane placement preview into the form its painted-update part
/// travels in, field for field.
#[must_use]
pub(crate) fn build_wire_placement_preview(
    placement_preview: &PlacementPreview,
) -> WirePlacementPreview {
    match placement_preview {
        PlacementPreview::Available(placement_snapshot) => {
            WirePlacementPreview::Available(Box::new(WirePlacementSnapshot {
                source_pane_id: placement_snapshot.source_pane_id,
                source: match &placement_snapshot.source {
                    PlacementSource::Tiled(source_tab_snapshot) => WirePlacementSource::Tiled(
                        Box::new(build_wire_placement_tab(source_tab_snapshot)),
                    ),
                    PlacementSource::Floating => WirePlacementSource::Floating,
                },
                destination_tab_id: placement_snapshot.destination_tab_id,
                destination_tab_snapshot: placement_snapshot
                    .destination_tab_snapshot
                    .as_ref()
                    .map(build_wire_placement_tab),
                pane_sizing: WirePlacementSizing::from(placement_snapshot.pane_sizing),
                insertion_tab_sizes: placement_snapshot.insertion_tab_sizes,
                swap_tab_sizes: placement_snapshot.swap_tab_sizes.clone(),
            }))
        }
        PlacementPreview::Unavailable {
            source_pane_id,
            destination_tab_id,
        } => WirePlacementPreview::Unavailable {
            source_pane_id: *source_pane_id,
            destination_tab_id: *destination_tab_id,
        },
    }
}

/// One source or destination tab of a placement preview, as it travels.
fn build_wire_placement_tab(
    placement_tab_snapshot: &PlacementTabSnapshot,
) -> WirePlacementTabSnapshot {
    WirePlacementTabSnapshot {
        layout_tree: placement_tab_snapshot.layout_tree.clone(),
        focus_history: placement_tab_snapshot.focus_history.clone(),
        tab_snapshot: build_wire_tab(&placement_tab_snapshot.tab_snapshot),
    }
}

/// Build the metadata sent before one image record's RGBA chunks.
#[must_use]
pub(crate) fn build_wire_image_transfer(
    image_content_id: u64,
    image_record: &ImageRecord,
) -> FrameImageTransfer {
    FrameImageTransfer {
        image_content_id,
        image_record: FrameImageRecordHeader {
            protocol: build_wire_graphics_protocol(image_record.protocol),
            pixel_width: image_record.image.pixel_width,
            pixel_height: image_record.image.pixel_height,
            image_action: build_wire_image_action(image_record.action),
            display: build_wire_image_display(&image_record.display),
            anchor_cell: image_record.anchor,
        },
        image_byte_count: u64::try_from(image_record.image.rgba_bytes.len())
            .expect("an image byte count fits in a frame transfer"),
    }
}

/// Return bounded RGBA chunks for one connection-local image record.
pub(crate) fn build_wire_image_chunk_sources(
    image_record: &ImageRecord,
) -> impl Iterator<Item = (u64, bool, &[u8])> {
    let image_byte_count = image_record.image.rgba_bytes.len();
    image_record
        .image
        .rgba_bytes
        .chunks(MAX_FRAME_IMAGE_CHUNK_BYTE_COUNT)
        .enumerate()
        .map(move |(chunk_index, chunk_bytes)| {
            let chunk_index =
                u64::try_from(chunk_index).expect("an image chunk index fits in a transfer offset");
            let chunk_size = u64::try_from(MAX_FRAME_IMAGE_CHUNK_BYTE_COUNT)
                .expect("the image chunk size fits in a transfer offset");
            let byte_offset = chunk_index * chunk_size;
            let is_last_chunk = byte_offset.checked_add(
                u64::try_from(chunk_bytes.len()).expect("an image chunk length fits in an offset"),
            ) == Some(
                u64::try_from(image_byte_count).expect("an image byte count fits in a transfer"),
            );
            (byte_offset, is_last_chunk, chunk_bytes)
        })
}

/// One solved tab, as it travels.
fn build_wire_tab(tab_snapshot: &TabSnapshot) -> FrameTab {
    FrameTab {
        tab_id: tab_snapshot.tab_id,
        tab_name: tab_snapshot.tab_name.clone(),
        layout_area: build_wire_layout_area(&tab_snapshot.layout_area),
        last_pane_placement: tab_snapshot.last_pane_placement.clone(),
    }
}

/// One solved tree of a tab or of a floating pane, as it travels.
fn build_wire_layout_area(layout_area: &LayoutAreaSnapshot) -> FrameLayoutArea {
    FrameLayoutArea {
        solved_size: layout_area.solved_size,
        pane_slots: layout_area.pane_slots.iter().map(build_wire_slot).collect(),
        stack_headers: layout_area.stack_headers.clone(),
        layout_mode: layout_area.layout_mode,
        is_every_pane_suppressed: layout_area.is_every_pane_suppressed,
        gap_cell_count: layout_area.gap_cell_count,
    }
}

/// One solved pane placement, as it travels.
fn build_wire_slot(pane_slot: &PaneSlot) -> FrameSlot {
    FrameSlot {
        pane_id: pane_slot.pane_id,
        outer_rect: pane_slot.outer_rect,
        content_rect: pane_slot.content_rect,
        is_visible: pane_slot.is_visible,
        is_suppressed: pane_slot.is_suppressed,
    }
}

/// One tab-bar entry, as it travels.
fn build_wire_tab_metadata(tab_metadata: &TabMetadata) -> FrameTabMetadata {
    FrameTabMetadata {
        tab_id: tab_metadata.tab_id,
        tab_name: tab_metadata.tab_name.clone(),
        tab_index: tab_metadata.tab_index,
        is_active: tab_metadata.is_active,
        has_waiting_pane: tab_metadata.has_waiting_pane,
        pane_name: tab_metadata.pane_name.clone(),
        pane_folder: tab_metadata.pane_folder.clone(),
    }
}

/// One pane's title, modes, highlight, image placements and hyperlinks, as
/// they travel. A hyperlink whose URI does not fit `remaining_hyperlink_byte_count`
/// is left out, and the entries after it still travel while they fit.
fn build_wire_pane(
    pane_snapshot: &PaneSnapshot,
    assign_image_content_id: &mut impl FnMut(PaneId, &ImagePlacementSnapshot) -> Option<u64>,
    remaining_hyperlink_byte_count: &mut usize,
) -> FramePane {
    let mut hyperlinks = Vec::new();
    for pane_hyperlink in &pane_snapshot.hyperlinks {
        let uri_byte_count = pane_hyperlink.uri.len();
        if uri_byte_count > *remaining_hyperlink_byte_count {
            continue;
        }
        *remaining_hyperlink_byte_count -= uri_byte_count;
        hyperlinks.push(FrameHyperlink {
            hyperlink_id: pane_hyperlink.hyperlink_id.get_number(),
            link_number: pane_hyperlink.link_number,
            uri: pane_hyperlink.uri.to_string(),
        });
    }
    FramePane {
        pane_id: pane_snapshot.pane_id,
        pane_name: pane_snapshot.pane_name.clone(),
        pane_folder: pane_snapshot.pane_folder.clone(),
        image_placement_snapshots: pane_snapshot
            .image_placement_snapshots
            .iter()
            .map(|image_placement_snapshot| {
                build_wire_image_placement(
                    pane_snapshot.pane_id,
                    image_placement_snapshot,
                    assign_image_content_id,
                )
            })
            .collect(),
        hyperlinks,
        is_reverse_video: pane_snapshot.is_reverse_video,
        mouse_tracking: pane_snapshot.mouse_tracking,
        is_alternate_scroll_enabled: pane_snapshot.is_alternate_scroll_enabled,
        is_on_alt_screen: pane_snapshot.is_on_alternate_screen,
        selection_spans: pane_snapshot
            .selection_spans
            .as_ref()
            .map(|selection_spans| FrameSelection {
                row_spans: selection_spans.row_spans.clone(),
            }),
        has_selection: pane_snapshot.has_selection,
        is_waiting: pane_snapshot.is_waiting,
        taken_input_sequence: pane_snapshot
            .input_sequences
            .and_then(|input_sequences| input_sequences.taken_input_sequence),
        settled_input_sequence: pane_snapshot
            .input_sequences
            .and_then(|input_sequences| input_sequences.settled_input_sequence),
        prompt_input_sequence: pane_snapshot
            .input_sequences
            .and_then(|input_sequences| input_sequences.prompt_input_sequence),
    }
}

/// One validated image placement, as it travels with its pane.
fn build_wire_image_placement(
    pane_id: PaneId,
    image_placement_snapshot: &ImagePlacementSnapshot,
    assign_image_content_id: &mut impl FnMut(PaneId, &ImagePlacementSnapshot) -> Option<u64>,
) -> FrameImagePlacement {
    let (row_count, column_count) = image_placement_snapshot.get_cell_dimensions();
    let assigned_image_content_id = assign_image_content_id(pane_id, image_placement_snapshot);
    let available_image_record =
        assigned_image_content_id.and(image_placement_snapshot.get_image_record());
    FrameImagePlacement {
        placement_id: image_placement_snapshot.get_placement_id(),
        cell_geometry: Some(image_placement_snapshot.get_cell_geometry()),
        image_record: available_image_record
            .map(|image_record| build_wire_image_transfer(1, image_record).image_record),
        image_content_id: assigned_image_content_id
            .unwrap_or_else(|| image_placement_snapshot.get_image_content_id()),
        is_available: available_image_record.is_some(),
        anchor_cell: image_placement_snapshot.get_anchor_cell(),
        column_count,
        row_count,
    }
}

/// The source image protocol in wire form.
fn build_wire_graphics_protocol(protocol: GraphicsProtocol) -> FrameGraphicsProtocol {
    match protocol {
        GraphicsProtocol::Sixel => FrameGraphicsProtocol::Sixel,
        GraphicsProtocol::Kitty => FrameGraphicsProtocol::Kitty,
        GraphicsProtocol::Iterm2 => FrameGraphicsProtocol::Iterm2,
    }
}

/// The image operation in wire form.
fn build_wire_image_action(action: ImageAction) -> FrameImageAction {
    match action {
        ImageAction::Transmit => FrameImageAction::Transmit,
        ImageAction::Display => FrameImageAction::Display,
        ImageAction::TransmitAndDisplay => FrameImageAction::TransmitAndDisplay,
    }
}

/// One protocol dimension in wire form.
fn build_wire_image_dimension(dimension: ImageDimension) -> FrameImageDimension {
    match dimension {
        ImageDimension::Cells(cell_count) => FrameImageDimension::Cells(cell_count),
        ImageDimension::Pixels(pixel_count) => FrameImageDimension::Pixels(pixel_count),
        ImageDimension::Percent(percent) => FrameImageDimension::Percent(percent),
        ImageDimension::Auto => FrameImageDimension::Auto,
    }
}

/// One Sixel background rule in wire form.
fn build_wire_sixel_background(background: SixelBackground) -> FrameSixelBackground {
    match background {
        SixelBackground::Terminal => FrameSixelBackground::Terminal,
        SixelBackground::Preserve => FrameSixelBackground::Preserve,
    }
}

/// Display metadata in wire form.
fn build_wire_image_display(display: &ImageDisplay) -> FrameImageDisplay {
    FrameImageDisplay {
        response_suppression_level: display.response_suppression_level,
        requested_width: display.requested_width.map(build_wire_image_dimension),
        requested_height: display.requested_height.map(build_wire_image_dimension),
        is_aspect_ratio_preserved: display.is_aspect_ratio_preserved,
        sixel_background: display.sixel_background.map(build_wire_sixel_background),
        image_id: display.image_id,
        image_number: display.image_number,
        placement_id: display.placement_id,
        usage_hints: display.usage_hints,
        is_unicode_placeholder: display.is_unicode_placeholder,
        z_index: display.z_index,
        relative_image_id: display.relative_image_id,
        relative_placement_id: display.relative_placement_id,
        relative_column_offset: display.relative_column_offset,
        relative_row_offset: display.relative_row_offset,
        requested_column_count: display.requested_column_count,
        requested_row_count: display.requested_row_count,
        source_pixel_offset_x: display.source_pixel_offset_x,
        source_pixel_offset_y: display.source_pixel_offset_y,
        cell_pixel_offset_x: display.cell_pixel_offset_x,
        cell_pixel_offset_y: display.cell_pixel_offset_y,
        should_move_cursor: display.should_move_cursor,
    }
}

#[cfg(test)]
pub(crate) mod tests;
