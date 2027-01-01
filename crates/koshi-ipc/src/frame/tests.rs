//! Tests for painted-frame wire encoding, image placement and transfer limits,
//! and compatibility defaults. They verify that exact field names stay on the
//! wire, that a frame without its floating pane slots or its peer list, or a
//! peer without its recent input panes, is refused, and that a
//! floating pane slot with no pane slot, or naming a pane outside its layout
//! area, is refused.

use koshi_core::geometry::Point;
use serde_json::json;
use uuid::Uuid;

use super::*;

/// The floating pane id that the UUID `uuid_value` names, decoded as it
/// travels: `9` gives the id `00000000-0000-0000-0000-000000000009`.
fn build_floating_pane_id(uuid_value: u128) -> FloatingPaneId {
    serde_json::from_value(json!(Uuid::from_u128(uuid_value).to_string()))
        .expect("a UUID string decodes as a floating pane id")
}

/// The layout area of a `4x5` floating pane that holds `pane_id` alone: one
/// pane box `(0, 0)` `4x4` with content `(1, 1)` `2x2`, solved over `4x4`.
fn build_floating_layout_area(pane_id: PaneId) -> FrameLayoutArea {
    FrameLayoutArea {
        solved_size: Size {
            column_count: 4,
            row_count: 4,
        },
        pane_slots: vec![FrameSlot {
            pane_id,
            outer_rect: Rect {
                origin: Point { column: 0, row: 0 },
                size: Size {
                    column_count: 4,
                    row_count: 4,
                },
            },
            content_rect: Some(Rect {
                origin: Point { column: 1, row: 1 },
                size: Size {
                    column_count: 2,
                    row_count: 2,
                },
            }),
            is_visible: true,
            is_suppressed: false,
        }],
        stack_headers: Vec::new(),
        layout_mode: LayoutMode::Tiled,
        is_every_pane_suppressed: false,
        gap_cell_count: 0,
    }
}

/// A one-pane frame at fixed ids, so its encoding is byte-stable. The pane
/// reports button-event mouse tracking, which travels as
/// [`MouseTracking::ButtonMotion`]. The client shows one pinned floating pane,
/// `pane-5`, at `(0, 0)` `4x5`, whose layout area holds `pane-5` alone over
/// `4x4`, and minimized `pane-6` with 3 panes and `pane-8` with 1. Two other
/// clients are attached: index `0` typing in `pane-4`, and index `7` whose keys
/// reach no pane.
pub(crate) fn build_painted_frame() -> PaintedFrame {
    let tab_id = TabId::from_uuid(Uuid::from_u128(2));
    let pane_id = PaneId::from_uuid(Uuid::from_u128(4));

    PaintedFrame {
        session_snapshot: FrameSession {
            session_id: SessionId::from_uuid(Uuid::from_u128(1)),
            session_name: "quiet-lake".to_string(),
            active_tab_snapshot: FrameTab {
                tab_id,
                tab_name: "edit".to_string(),
                layout_area: FrameLayoutArea {
                    solved_size: Size {
                        column_count: 4,
                        row_count: 3,
                    },
                    pane_slots: vec![FrameSlot {
                        pane_id,
                        outer_rect: Rect {
                            origin: Point { column: 0, row: 0 },
                            size: Size {
                                column_count: 4,
                                row_count: 3,
                            },
                        },
                        content_rect: Some(Rect {
                            origin: Point { column: 1, row: 1 },
                            size: Size {
                                column_count: 2,
                                row_count: 1,
                            },
                        }),
                        is_visible: true,
                        is_suppressed: false,
                    }],
                    stack_headers: Vec::new(),
                    layout_mode: LayoutMode::Tiled,
                    is_every_pane_suppressed: false,
                    gap_cell_count: 0,
                },
                last_pane_placement: Some(LastPanePlacement {
                    command_id: CommandId::from_uuid(Uuid::from_u128(12)),
                    source_pane_ids: vec![PaneId::from_uuid(Uuid::from_u128(13))],
                }),
            },
            tab_snapshots: vec![FrameTabMetadata {
                tab_id,
                tab_name: "edit".to_string(),
                tab_index: 0,
                is_active: true,
                has_waiting_pane: true,
                pane_name: None,
                pane_folder: None,
            }],
            floating_pane_slots: vec![FrameFloatingPaneSlot {
                floating_pane_id: build_floating_pane_id(9),
                pane_id: PaneId::from_uuid(Uuid::from_u128(5)),
                outer_rect: Rect {
                    origin: Point { column: 0, row: 0 },
                    size: Size {
                        column_count: 4,
                        row_count: 5,
                    },
                },
                is_pinned: true,
                layout_area: build_floating_layout_area(PaneId::from_uuid(Uuid::from_u128(5))),
            }],
            floating_panes: vec![
                FrameFloatingPane::Minimized {
                    floating_pane_id: build_floating_pane_id(10),
                    pane_id: PaneId::from_uuid(Uuid::from_u128(6)),
                    pane_name: Some("htop".to_string()),
                    pane_folder: None,
                    pane_count: NonZeroUsize::new(3).expect("3 is not zero"),
                    is_waiting: true,
                },
                FrameFloatingPane::Shown {
                    floating_pane_id: build_floating_pane_id(9),
                    pane_id: PaneId::from_uuid(Uuid::from_u128(5)),
                },
                FrameFloatingPane::Minimized {
                    floating_pane_id: build_floating_pane_id(11),
                    pane_id: PaneId::from_uuid(Uuid::from_u128(8)),
                    pane_name: None,
                    pane_folder: None,
                    pane_count: NonZeroUsize::MIN,
                    is_waiting: false,
                },
            ],
            peers: vec![
                FramePeer {
                    client_id: ClientId::from_uuid(Uuid::from_u128(12)),
                    color_index: 0,
                    label: "bob".to_string(),
                    origin: ClientOrigin::Remote {
                        has_whole_machine_grant: false,
                    },
                    typed_pane_id: Some(pane_id),
                    recent_input_pane_ids: Vec::new(),
                },
                FramePeer {
                    client_id: ClientId::from_uuid(Uuid::from_u128(13)),
                    color_index: 7,
                    label: "carol".to_string(),
                    origin: ClientOrigin::Local { is_same_user: true },
                    typed_pane_id: None,
                    recent_input_pane_ids: vec![pane_id],
                },
            ],
            waiting_pane_count: 2,
        },
        pane_snapshots: vec![FramePane {
            pane_id,
            pane_name: Some("vim".to_string()),
            pane_folder: None,
            image_placement_snapshots: vec![FrameImagePlacement {
                cell_geometry: None,
                image_record: None,
                placement_id: 7,
                image_content_id: 11,
                is_available: true,
                anchor_cell: (0, 1),
                column_count: 1,
                row_count: 1,
            }],
            hyperlinks: vec![],
            is_reverse_video: false,
            mouse_tracking: MouseTracking::ButtonMotion,
            is_alternate_scroll_enabled: false,
            is_on_alt_screen: false,
            selection_spans: Some(FrameSelection {
                row_spans: vec![(0, 0, 1)],
            }),
            has_selection: true,
            is_waiting: true,
            taken_input_sequence: None,
            settled_input_sequence: None,
            prompt_input_sequence: None,
        }],
        client_snapshot: FrameClient {
            client_id: ClientId::from_uuid(Uuid::from_u128(3)),
            color_index: 4,
            label: "alice".to_string(),
            viewport_size: Size {
                column_count: 4,
                row_count: 3,
            },
            active_tab_id: tab_id,
            focused_pane_id: Some(pane_id),
            active_tab_focused_pane_id: Some(pane_id),
            lock_mode: LockMode::Normal,
            last_settled_lock_command_id: Some(CommandId::from_uuid(Uuid::from_u128(5))),
            last_applied_floating_pane_move_command_id: Some(CommandId::from_uuid(
                Uuid::from_u128(6),
            )),
            last_applied_placement_command_id: Some(CommandId::from_uuid(Uuid::from_u128(7))),
            is_mouse_selection_enabled: false,
            typed_pane_id: Some(pane_id),
            input_pane_moved_by_others_count: 8,
            dropped_input_request_count: 9,
            last_taken_request_id: 10,
            input_refusal_count: 11,
        },
    }
}

#[test]
fn a_frame_survives_a_round_trip_field_for_field() {
    let sent_frame = build_painted_frame();

    let encoded_frame_json = serde_json::to_string(&sent_frame).expect("encodes");
    let received_frame: PaintedFrame = serde_json::from_str(&encoded_frame_json).expect("decodes");

    assert_eq!(received_frame, sent_frame);
    assert_eq!(
        received_frame.pane_snapshots[0].mouse_tracking,
        MouseTracking::ButtonMotion
    );
}

#[test]
fn a_frame_without_its_floating_pane_lists_is_refused() {
    let encoded_json = serde_json::to_value(build_painted_frame()).expect("the frame encodes");
    for field_name in ["floating_pane_slots", "floating_panes"] {
        let mut frame_json_without_field = encoded_json.clone();
        frame_json_without_field["session_snapshot"]
            .as_object_mut()
            .expect("the session snapshot is an object")
            .remove(field_name)
            .expect("the floating pane list is present");

        let decode_error =
            serde_json::from_str::<PaintedFrame>(&frame_json_without_field.to_string())
                .expect_err("a frame without the floating pane list is refused");
        assert_eq!(
            decode_error.to_string(),
            format!(
                "missing field `{field_name}` at line 1 column {}",
                decode_error.column()
            )
        );
    }
}

#[test]
fn a_frame_without_its_peer_list_is_refused() {
    let mut encoded_json = serde_json::to_value(build_painted_frame()).expect("the frame encodes");
    encoded_json["session_snapshot"]
        .as_object_mut()
        .expect("the session snapshot is an object")
        .remove("peers")
        .expect("the peer list is present");

    let decode_error = serde_json::from_value::<PaintedFrame>(encoded_json)
        .expect_err("a frame without its peer list decoded instead of failing");

    assert_eq!(decode_error.to_string(), "missing field `peers`");
}

#[test]
fn a_frame_peer_without_its_recent_input_panes_is_refused() {
    let mut encoded_json = serde_json::to_value(build_painted_frame()).expect("the frame encodes");
    encoded_json["session_snapshot"]["peers"][1]
        .as_object_mut()
        .expect("a frame peer is an object")
        .remove("recent_input_pane_ids")
        .expect("the recent input pane list is present");

    let decode_error = serde_json::from_value::<PaintedFrame>(encoded_json)
        .expect_err("a frame peer without its recent input panes decoded instead of failing");

    assert_eq!(
        decode_error.to_string(),
        "missing field `recent_input_pane_ids`"
    );
}

#[test]
fn a_frame_without_a_waiting_marker_field_is_refused() {
    for (json_pointer, field_name) in [
        ("/session_snapshot", "waiting_pane_count"),
        ("/session_snapshot/tab_snapshots/0", "has_waiting_pane"),
        ("/session_snapshot/floating_panes/0/Minimized", "is_waiting"),
        ("/pane_snapshots/0", "is_waiting"),
    ] {
        let mut encoded_json =
            serde_json::to_value(build_painted_frame()).expect("the frame encodes");
        encoded_json
            .pointer_mut(json_pointer)
            .and_then(|field_owner| field_owner.as_object_mut())
            .expect("the field owner is an object")
            .remove(field_name)
            .expect("the waiting marker field is present");

        let decode_error = serde_json::from_value::<PaintedFrame>(encoded_json)
            .expect_err("a frame without a waiting marker field decoded instead of failing");

        assert_eq!(
            decode_error.to_string(),
            format!("missing field `{field_name}`"),
            "{json_pointer}"
        );
    }
}

#[test]
fn the_active_tab_focus_travels_under_its_own_name_and_null_means_none() {
    let painted_frame = build_painted_frame();
    let mut encoded_json = serde_json::to_value(&painted_frame).expect("the frame encodes");
    assert_eq!(
        encoded_json["client_snapshot"]["active_tab_focused_pane_id"],
        json!(Uuid::from_u128(4).to_string())
    );
    assert_eq!(
        encoded_json["session_snapshot"]["floating_panes"],
        json!([
            {
                "Minimized": {
                    "floating_pane_id": Uuid::from_u128(10).to_string(),
                    "pane_id": Uuid::from_u128(6).to_string(),
                    "pane_name": "htop",
                    "pane_folder": null,
                    "pane_count": 3,
                    "is_waiting": true
                }
            },
            {
                "Shown": {
                    "floating_pane_id": Uuid::from_u128(9).to_string(),
                    "pane_id": Uuid::from_u128(5).to_string()
                }
            },
            {
                "Minimized": {
                    "floating_pane_id": Uuid::from_u128(11).to_string(),
                    "pane_id": Uuid::from_u128(8).to_string(),
                    "pane_name": null,
                    "pane_folder": null,
                    "pane_count": 1,
                    "is_waiting": false
                }
            }
        ])
    );

    encoded_json["client_snapshot"]["active_tab_focused_pane_id"] = serde_json::Value::Null;
    let decoded_frame: PaintedFrame =
        serde_json::from_str(&encoded_json.to_string()).expect("a null active tab focus decodes");
    assert_eq!(
        decoded_frame.client_snapshot.active_tab_focused_pane_id,
        None
    );
}

#[test]
fn an_image_placement_without_availability_is_refused() {
    let mut encoded_json = serde_json::to_value(build_painted_frame()).expect("the frame encodes");
    encoded_json["pane_snapshots"][0]["image_placement_snapshots"][0]
        .as_object_mut()
        .expect("the image placement is an object")
        .remove("is_available")
        .expect("the availability is present");

    let decode_error = serde_json::from_str::<PaintedFrame>(&encoded_json.to_string())
        .expect_err("an image placement without availability is refused");
    assert_eq!(
        decode_error.to_string(),
        format!(
            "missing field `is_available` at line 1 column {}",
            decode_error.column()
        )
    );
}

#[test]
fn an_image_value_this_build_does_not_know_falls_back_without_dropping_the_frame() {
    let frame_image_record_header: FrameImageRecordHeader = serde_json::from_value(json!({
        "protocol": "Vector",
        "pixel_width": 1,
        "pixel_height": 1,
        "image_action": "Replace",
        "display": {
            "requested_width": "AutoSize",
            "sixel_background": "Opaque"
        },
        "anchor_cell": [0, 0]
    }))
    .expect("unknown image values use presentation defaults");

    assert_eq!(
        frame_image_record_header.protocol,
        FrameGraphicsProtocol::Kitty
    );
    assert_eq!(
        frame_image_record_header.image_action,
        FrameImageAction::Display
    );
    assert_eq!(
        frame_image_record_header.display,
        FrameImageDisplay::default()
    );
}

#[test]
fn an_image_placement_cannot_cross_the_cell_coordinate_limit() {
    let image_row_range_error = serde_json::from_value::<FrameImagePlacement>(json!({
        "placement_id": 1,
        "image_content_id": 2,
        "anchor_cell": [65535, 0],
        "column_count": 1,
        "row_count": 2,
        "is_available": true
    }))
    .expect_err("two rows cannot start at the last u16 row");
    assert_eq!(
        image_row_range_error.to_string(),
        "image placement exceeds the cell coordinate range"
    );

    let image_column_range_error = serde_json::from_value::<FrameImagePlacement>(json!({
        "placement_id": 1,
        "image_content_id": 2,
        "anchor_cell": [0, 65535],
        "column_count": 2,
        "row_count": 1,
        "is_available": true
    }))
    .expect_err("two columns cannot start at the last u16 column");
    assert_eq!(
        image_column_range_error.to_string(),
        "image placement exceeds the cell coordinate range"
    );

    let last_cell_placement: FrameImagePlacement = serde_json::from_value(json!({
        "placement_id": 1,
        "image_content_id": 2,
        "anchor_cell": [65535, 65535],
        "column_count": 1,
        "row_count": 1,
        "is_available": true
    }))
    .expect("one cell may occupy the last row and column");
    assert_eq!(last_cell_placement.anchor_cell, (u16::MAX, u16::MAX));
    assert_eq!(
        (
            last_cell_placement.column_count,
            last_cell_placement.row_count
        ),
        (1, 1)
    );
}

#[test]
fn an_image_transfer_with_a_wrong_byte_count_is_refused_exactly() {
    let transfer = FrameImageTransfer {
        image_content_id: 1,
        image_record: FrameImageRecordHeader {
            protocol: FrameGraphicsProtocol::Kitty,
            pixel_width: 2,
            pixel_height: 1,
            image_action: FrameImageAction::Display,
            display: FrameImageDisplay::default(),
            anchor_cell: (0, 0),
        },
        image_byte_count: 8,
    };
    let mut wrong_length = serde_json::to_value(&transfer).expect("the transfer encodes");
    wrong_length["image_byte_count"] = json!(4);
    let deserialize_error = serde_json::from_value::<FrameImageTransfer>(wrong_length)
        .expect_err("a transfer with a wrong byte count is refused");
    assert_eq!(
        deserialize_error.to_string(),
        "image transfer byte length does not match its dimensions"
    );
}

#[test]
fn image_transfer_dimensions_accept_the_limits_and_refuse_the_next_value() {
    let at_pixel_limit: FrameImageTransfer = serde_json::from_value(json!({
        "image_content_id": 1,
        "image_record": {
            "protocol": "Kitty",
            "pixel_width": 16_384,
            "pixel_height": 1_024,
            "image_action": "Display",
            "display": FrameImageDisplay::default(),
            "anchor_cell": [0, 0]
        },
        "image_byte_count": 67_108_864
    }))
    .expect("the exact graphics limits are accepted");
    assert_eq!(at_pixel_limit.image_byte_count, 67_108_864);

    for (width, height, expected_byte_count) in
        [(0, 1, 0), (16_385, 1, 65_540), (16_384, 1_025, 67_174_400)]
    {
        let deserialize_error = serde_json::from_value::<FrameImageTransfer>(json!({
            "image_content_id": 1,
            "image_record": {
                "protocol": "Kitty",
                "pixel_width": width,
                "pixel_height": height,
                "image_action": "Display",
                "display": FrameImageDisplay::default(),
                "anchor_cell": [0, 0]
            },
            "image_byte_count": expected_byte_count
        }))
        .expect_err("dimensions beyond the graphics limits are refused");
        assert_eq!(
            deserialize_error.to_string(),
            "image dimensions exceed graphics limits"
        );
    }
}

#[test]
fn a_frame_encodes_to_the_shape_a_client_decodes() {
    // The exact encoding of a frame at this protocol version.
    assert_eq!(
        serde_json::to_value(build_painted_frame()).expect("frame encodes"),
        json!({
            "session_snapshot": {
                "session_id": "00000000-0000-0000-0000-000000000001",
                "session_name": "quiet-lake",
                "active_tab_snapshot": {
                    "tab_id": "00000000-0000-0000-0000-000000000002",
                    "tab_name": "edit",
                    "layout_area": {
                        "solved_size": { "column_count": 4, "row_count": 3 },
                        "pane_slots": [{
                            "pane_id": "00000000-0000-0000-0000-000000000004",
                            "outer_rect": {
                                "origin": { "column": 0, "row": 0 },
                                "size": { "column_count": 4, "row_count": 3 }
                            },
                            "content_rect": {
                                "origin": { "column": 1, "row": 1 },
                                "size": { "column_count": 2, "row_count": 1 }
                            },
                            "is_visible": true,
                            "is_suppressed": false
                        }],
                        "stack_headers": [],
                        "layout_mode": "Tiled",
                        "is_every_pane_suppressed": false,
                        "gap_cell_count": 0
                    },
                    "last_pane_placement": {
                        "command_id": "00000000-0000-0000-0000-00000000000c",
                        "source_pane_ids": ["00000000-0000-0000-0000-00000000000d"]
                    }
                },
                "tab_snapshots": [{
                    "tab_id": "00000000-0000-0000-0000-000000000002",
                    "tab_name": "edit",
                    "tab_index": 0,
                    "is_active": true,
                    "has_waiting_pane": true,
                    "pane_name": null,
                    "pane_folder": null
                }],
                "floating_pane_slots": [{
                    "floating_pane_id": "00000000-0000-0000-0000-000000000009",
                    "pane_id": "00000000-0000-0000-0000-000000000005",
                    "outer_rect": {
                        "origin": { "column": 0, "row": 0 },
                        "size": { "column_count": 4, "row_count": 5 }
                    },
                    "is_pinned": true,
                    "layout_area": {
                        "solved_size": { "column_count": 4, "row_count": 4 },
                        "pane_slots": [{
                            "pane_id": "00000000-0000-0000-0000-000000000005",
                            "outer_rect": {
                                "origin": { "column": 0, "row": 0 },
                                "size": { "column_count": 4, "row_count": 4 }
                            },
                            "content_rect": {
                                "origin": { "column": 1, "row": 1 },
                                "size": { "column_count": 2, "row_count": 2 }
                            },
                            "is_visible": true,
                            "is_suppressed": false
                        }],
                        "stack_headers": [],
                        "layout_mode": "Tiled",
                        "is_every_pane_suppressed": false,
                        "gap_cell_count": 0
                    }
                }],
                "floating_panes": [
                    {
                        "Minimized": {
                            "floating_pane_id": "00000000-0000-0000-0000-00000000000a",
                            "pane_id": "00000000-0000-0000-0000-000000000006",
                            "pane_name": "htop",
                            "pane_folder": null,
                            "pane_count": 3,
                            "is_waiting": true
                        }
                    },
                    {
                        "Shown": {
                            "floating_pane_id": "00000000-0000-0000-0000-000000000009",
                            "pane_id": "00000000-0000-0000-0000-000000000005"
                        }
                    },
                    {
                        "Minimized": {
                            "floating_pane_id": "00000000-0000-0000-0000-00000000000b",
                            "pane_id": "00000000-0000-0000-0000-000000000008",
                            "pane_name": null,
                            "pane_folder": null,
                            "pane_count": 1,
                            "is_waiting": false
                        }
                    }
                ],
                "peers": [
                    {
                        "client_id": "00000000-0000-0000-0000-00000000000c",
                        "color_index": 0,
                        "label": "bob",
                        "origin": { "Remote": { "has_whole_machine_grant": false } },
                        "typed_pane_id": "00000000-0000-0000-0000-000000000004",
                        "recent_input_pane_ids": []
                    },
                    {
                        "client_id": "00000000-0000-0000-0000-00000000000d",
                        "color_index": 7,
                        "label": "carol",
                        "origin": { "Local": { "is_same_user": true } },
                        "typed_pane_id": null,
                        "recent_input_pane_ids": ["00000000-0000-0000-0000-000000000004"]
                    }
                ],
                "waiting_pane_count": 2
            },
            "pane_snapshots": [{
                "pane_id": "00000000-0000-0000-0000-000000000004",
                "pane_name": "vim",
                "pane_folder": null,
                "image_placement_snapshots": [{
                    "placement_id": 7,
                    "image_content_id": 11,
                    "is_available": true,
                    "anchor_cell": [0, 1],
                    "column_count": 1,
                    "row_count": 1
                }],
                "is_reverse_video": false,
                "mouse_tracking": "ButtonMotion",
                "is_alternate_scroll_enabled": false,
                "is_on_alt_screen": false,
                "selection_spans": { "row_spans": [[0, 0, 1]] },
                "has_selection": true,
                "is_waiting": true
            }],
            "client_snapshot": {
                "client_id": "00000000-0000-0000-0000-000000000003",
                "color_index": 4,
                "label": "alice",
                "viewport_size": { "column_count": 4, "row_count": 3 },
                "active_tab_id": "00000000-0000-0000-0000-000000000002",
                "focused_pane_id": "00000000-0000-0000-0000-000000000004",
                "active_tab_focused_pane_id": "00000000-0000-0000-0000-000000000004",
                "lock_mode": "Normal",
                "last_settled_lock_command_id": "00000000-0000-0000-0000-000000000005",
                "last_applied_floating_pane_move_command_id":
                    "00000000-0000-0000-0000-000000000006",
                "last_applied_placement_command_id": "00000000-0000-0000-0000-000000000007",
                "is_mouse_selection_enabled": false,
                "typed_pane_id": "00000000-0000-0000-0000-000000000004",
                "input_pane_moved_by_others_count": 8,
                "dropped_input_request_count": 9,
                "last_taken_request_id": 10,
                "input_refusal_count": 11
            }
        })
    );
}

#[test]
fn a_frame_carrying_an_unknown_field_ignores_it() {
    let mut encoded_json = serde_json::to_value(build_painted_frame()).expect("frame encodes");
    encoded_json["pane_snapshots"][0]
        .as_object_mut()
        .expect("a pane encodes as an object")
        .insert("zoomed".to_string(), serde_json::Value::Bool(true));

    // Decoded from text, as the transport decodes it.
    let decoded_painted_frame: PaintedFrame = serde_json::from_str(&encoded_json.to_string())
        .expect("a field this build does not know is ignored");

    assert_eq!(
        decoded_painted_frame,
        build_painted_frame(),
        "the extra field left nothing behind in the decoded frame"
    );
}

/// A frame whose active tab carries no `gap_cell_count` is refused, and a
/// frame that carries one reads back the value it was written with.
#[test]
fn a_frame_without_a_gap_is_refused() {
    let mut encoded_json = serde_json::to_value(build_painted_frame()).expect("frame encodes");
    encoded_json["session_snapshot"]["active_tab_snapshot"]["layout_area"]
        .as_object_mut()
        .expect("a layout area encodes as an object")
        .remove("gap_cell_count")
        .expect("the layout area encodes a gap");
    assert_eq!(
        serde_json::from_value::<PaintedFrame>(encoded_json)
            .expect_err("a frame with no gap is refused")
            .to_string(),
        "missing field `gap_cell_count`"
    );

    let mut gapped_painted_frame = build_painted_frame();
    gapped_painted_frame
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .gap_cell_count = 2;
    let encoded_json = serde_json::to_value(&gapped_painted_frame).expect("frame encodes");
    let decoded_painted_frame: PaintedFrame =
        serde_json::from_str(&encoded_json.to_string()).expect("a frame with a gap decodes");
    assert_eq!(decoded_painted_frame, gapped_painted_frame);
}

/// A `gap_cell_count` that is not a cell count is refused with serde's own
/// message for a `u16`.
#[test]
fn a_frame_whose_gap_is_not_a_count_is_refused() {
    for (invalid_gap_value, expected_error_text) in [
        (json!(-1), "invalid value: integer `-1`, expected u16"),
        (json!("2"), "invalid type: string \"2\", expected u16"),
        (json!(null), "invalid type: null, expected u16"),
        (
            json!(70_000),
            "invalid value: integer `70000`, expected u16",
        ),
    ] {
        let mut encoded_json = serde_json::to_value(build_painted_frame()).expect("frame encodes");
        encoded_json["session_snapshot"]["active_tab_snapshot"]["layout_area"]["gap_cell_count"] =
            invalid_gap_value;
        assert_eq!(
            serde_json::from_value::<PaintedFrame>(encoded_json)
                .expect_err("a frame with a bad gap is refused")
                .to_string(),
            expected_error_text
        );
    }
}

/// A floating pane slot whose layout area holds no pane slot is refused, and
/// so is one whose input pane is not among its pane slots.
#[test]
fn a_floating_pane_slot_without_its_input_pane_is_refused() {
    let mut empty_area_json = serde_json::to_value(build_painted_frame()).expect("frame encodes");
    empty_area_json["session_snapshot"]["floating_pane_slots"][0]["layout_area"]["pane_slots"] =
        json!([]);
    assert_eq!(
        serde_json::from_value::<PaintedFrame>(empty_area_json)
            .expect_err("a floating pane slot with no pane slot is refused")
            .to_string(),
        "floating pane slot holds no pane slot"
    );

    let mut foreign_pane_json = serde_json::to_value(build_painted_frame()).expect("frame encodes");
    foreign_pane_json["session_snapshot"]["floating_pane_slots"][0]["pane_id"] =
        json!(Uuid::from_u128(9).to_string());
    assert_eq!(
        serde_json::from_value::<PaintedFrame>(foreign_pane_json)
            .expect_err("a floating pane slot naming a foreign pane is refused")
            .to_string(),
        "floating pane slot names a pane its layout area does not hold"
    );
}

/// A floating pane slot, a shown floating pane and a minimized floating pane
/// that carry no `floating_pane_id` are each refused.
#[test]
fn a_floating_pane_without_its_floating_pane_id_is_refused() {
    let encoded_json = serde_json::to_value(build_painted_frame()).expect("frame encodes");
    let mut slot_json = encoded_json.clone();
    slot_json["session_snapshot"]["floating_pane_slots"][0]
        .as_object_mut()
        .expect("a slot is an object")
        .remove("floating_pane_id");
    let mut minimized_json = encoded_json.clone();
    minimized_json["session_snapshot"]["floating_panes"][0]["Minimized"]
        .as_object_mut()
        .expect("a minimized floating pane is an object")
        .remove("floating_pane_id");
    let mut shown_json = encoded_json;
    shown_json["session_snapshot"]["floating_panes"][1]["Shown"]
        .as_object_mut()
        .expect("a shown floating pane is an object")
        .remove("floating_pane_id");

    for frame_json in [slot_json, minimized_json, shown_json] {
        assert_eq!(
            serde_json::from_value::<PaintedFrame>(frame_json)
                .expect_err("a floating pane with no id is refused")
                .to_string(),
            "missing field `floating_pane_id`"
        );
    }
}

/// An optional value that is `None` travels as `null`, never as an absent
/// key: a pane with no title and no highlight, a slot with no content rect,
/// and a client with no focused pane.
#[test]
fn absent_optional_values_encode_as_null() {
    let mut bare_frame = build_painted_frame();
    bare_frame
        .session_snapshot
        .active_tab_snapshot
        .layout_area
        .pane_slots[0]
        .content_rect = None;
    bare_frame.pane_snapshots[0].pane_name = None;
    bare_frame.pane_snapshots[0].selection_spans = None;
    bare_frame.client_snapshot.focused_pane_id = None;

    let encoded_frame_json = serde_json::to_value(&bare_frame).expect("frame encodes");

    assert_eq!(
        encoded_frame_json["session_snapshot"]["active_tab_snapshot"]["pane_slots"][0]
            ["content_rect"],
        serde_json::Value::Null
    );
    assert_eq!(
        encoded_frame_json["pane_snapshots"][0]["pane_name"],
        serde_json::Value::Null
    );
    assert_eq!(
        encoded_frame_json["pane_snapshots"][0]["selection_spans"],
        serde_json::Value::Null
    );
    assert_eq!(
        encoded_frame_json["client_snapshot"]["focused_pane_id"],
        serde_json::Value::Null
    );
    let decoded_frame: PaintedFrame =
        serde_json::from_str(&encoded_frame_json.to_string()).expect("a bare frame decodes");
    assert_eq!(decoded_frame, bare_frame);
}

#[test]
fn a_frame_pane_without_hyperlinks_decodes_to_an_empty_list() {
    let mut encoded_json = serde_json::to_value(build_painted_frame()).expect("frame encodes");
    encoded_json["pane_snapshots"][0]
        .as_object_mut()
        .expect("a pane encodes as an object")
        .remove("hyperlinks");

    let decoded_painted_frame: PaintedFrame =
        serde_json::from_str(&encoded_json.to_string()).expect("a pane without the field decodes");
    assert_eq!(
        decoded_painted_frame.pane_snapshots[0].hyperlinks,
        Vec::new()
    );

    // A pane that carries links writes them, and reads them back.
    let mut linked_painted_frame = build_painted_frame();
    linked_painted_frame.pane_snapshots[0].hyperlinks = vec![FrameHyperlink {
        hyperlink_id: 3,
        link_number: 17,
        uri: "https://example.com".to_string(),
    }];
    let linked_encoded_json =
        serde_json::to_value(&linked_painted_frame).expect("the linked frame encodes");
    assert_eq!(
        linked_encoded_json["pane_snapshots"][0]["hyperlinks"],
        serde_json::json!([{
            "hyperlink_id": 3,
            "link_number": 17,
            "uri": "https://example.com"
        }])
    );
    assert_eq!(
        serde_json::from_value::<PaintedFrame>(linked_encoded_json)
            .expect("the linked frame decodes"),
        linked_painted_frame
    );
}

#[test]
fn an_unnumbered_client_frame_omits_every_input_sequence_field() {
    let unnumbered_frame = build_painted_frame();
    let unnumbered_json = serde_json::to_value(&unnumbered_frame).expect("frame encodes");
    let pane_fields = unnumbered_json["pane_snapshots"][0]
        .as_object()
        .expect("a pane encodes as an object");
    for field_name in [
        "taken_input_sequence",
        "settled_input_sequence",
        "prompt_input_sequence",
    ] {
        assert!(!pane_fields.contains_key(field_name), "{field_name}");
    }
    let legacy_json = unnumbered_json.to_string();
    let decoded_frame: PaintedFrame =
        serde_json::from_str(&legacy_json).expect("a frame without input sequences decodes");
    assert_eq!(decoded_frame.pane_snapshots[0].taken_input_sequence, None);
    assert_eq!(decoded_frame.pane_snapshots[0].settled_input_sequence, None);
    assert_eq!(decoded_frame.pane_snapshots[0].prompt_input_sequence, None);
}

#[test]
fn each_numbered_client_frame_carries_its_own_input_sequences() {
    let first_client_id = ClientId::from_uuid(Uuid::from_u128(21));
    let second_client_id = ClientId::from_uuid(Uuid::from_u128(22));
    let mut first_frame = build_painted_frame();
    first_frame.client_snapshot.client_id = first_client_id;
    first_frame.pane_snapshots[0].taken_input_sequence = NonZeroU64::new(11);
    first_frame.pane_snapshots[0].settled_input_sequence = NonZeroU64::new(9);
    first_frame.pane_snapshots[0].prompt_input_sequence = NonZeroU64::new(7);
    let mut second_frame = build_painted_frame();
    second_frame.client_snapshot.client_id = second_client_id;
    second_frame.pane_snapshots[0].taken_input_sequence = NonZeroU64::new(40);
    second_frame.pane_snapshots[0].settled_input_sequence = NonZeroU64::new(38);
    second_frame.pane_snapshots[0].prompt_input_sequence = None;

    let first_json = serde_json::to_value(&first_frame).expect("first frame encodes");
    assert_eq!(
        first_json["pane_snapshots"][0]["taken_input_sequence"],
        json!(11)
    );
    assert_eq!(
        first_json["pane_snapshots"][0]["settled_input_sequence"],
        json!(9)
    );
    assert_eq!(
        first_json["pane_snapshots"][0]["prompt_input_sequence"],
        json!(7)
    );
    assert_eq!(
        serde_json::from_value::<PaintedFrame>(first_json).expect("first frame decodes"),
        first_frame
    );
    let second_json = serde_json::to_value(&second_frame).expect("second frame encodes");
    assert_eq!(
        second_json["pane_snapshots"][0]["taken_input_sequence"],
        json!(40)
    );
    assert_eq!(
        second_json["pane_snapshots"][0]["settled_input_sequence"],
        json!(38)
    );
    assert!(!second_json["pane_snapshots"][0]
        .as_object()
        .expect("a pane encodes as an object")
        .contains_key("prompt_input_sequence"));
    assert_eq!(
        serde_json::from_value::<PaintedFrame>(second_json).expect("second frame decodes"),
        second_frame
    );
}
