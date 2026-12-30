//! Tests for the client event stream's wire form: every frame survives an
//! encode/decode round trip with every field intact, the encodings are the ones
//! this protocol version pins, a field this build does not know is ignored,
//! a frame this build has no name for reads as unknown, and a clipboard copy
//! event of [`MAX_CLIPBOARD_COPY_PART_BYTE_COUNT`] bytes fits one frame.

use std::num::NonZeroU32;

use koshi_core::attention::{AttentionReason, HeldPane};
use koshi_core::command::{PanePlacementAnchor, PanePlacementTarget, TiledPlacementTarget};
use koshi_core::geometry::Direction;
use koshi_core::ids::{ClientId, CommandId, PaneId, SessionId, TabId};
use koshi_core::mouse::MouseAnswer;
use serde_json::json;

use crate::error::IpcError;
use crate::frame::{
    FrameGraphicsProtocol, FrameImageAction, FrameImageRecordHeader, FrameImageTransfer,
};
use crate::protocol::tests::{
    build_fixed_notification_entry, build_fixed_notification_entry_json,
    build_fixed_notification_queue_json, build_fixed_session_notification_queue,
    build_fixed_test_uuid,
};
use crate::protocol::MAX_CLIPBOARD_COPY_PART_BYTE_COUNT;

use super::*;

/// One valid image transfer header.
fn build_test_image_transfer() -> FrameImageTransfer {
    FrameImageTransfer {
        image_content_id: 1,
        image_record: FrameImageRecordHeader {
            protocol: FrameGraphicsProtocol::Kitty,
            pixel_width: 2,
            pixel_height: 1,
            image_action: FrameImageAction::Display,
            display: crate::frame::FrameImageDisplay::default(),
            anchor_cell: (0, 0),
        },
        image_byte_count: 8,
    }
}

/// Every small structure frame the stream can carry, at fixed ids, in the
/// order the enum declares them. Frames with larger payloads have their own
/// tests below.
fn list_test_events() -> Vec<SessionEvent> {
    let command_id = CommandId::from_uuid(build_fixed_test_uuid());
    let pane_id = PaneId::from_uuid(build_fixed_test_uuid());
    let tab_id = TabId::from_uuid(build_fixed_test_uuid());
    let client_id = ClientId::from_uuid(build_fixed_test_uuid());

    vec![
        SessionEvent::ImageCacheReset,
        SessionEvent::ImageContentReleased {
            image_content_ids: vec![3, 1, 4],
        },
        SessionEvent::PanePlacementCommitted {
            command_id,
            source_pane_ids: vec![pane_id],
            source_tab_id: Some(tab_id),
            destination_tab_id: Some(tab_id),
            placement_target: PanePlacementTarget::Tiled(TiledPlacementTarget::Split {
                destination_tab_id: tab_id,
                anchor: PanePlacementAnchor::Pane(pane_id),
                direction: Direction::Right,
            }),
        },
        SessionEvent::PaneAttentionRaised {
            pane_id,
            tab_id: Some(tab_id),
            reason: AttentionReason::Bell,
            raised_at: std::time::SystemTime::UNIX_EPOCH,
        },
        SessionEvent::PaneAttentionCleared {
            pane_id,
            tab_id: None,
            client_id: Some(client_id),
        },
        SessionEvent::PaneRemoved { pane_id },
        SessionEvent::Quit,
        SessionEvent::Restarting,
        SessionEvent::Detached,
        SessionEvent::Resync {
            dropped_event_count: 4,
            notification_queue: build_fixed_session_notification_queue(),
            held_panes: vec![HeldPane {
                pane_id,
                is_waiting: true,
            }],
            held_command_rejections: vec![HeldCommandRejection {
                fired_action: Some(
                    ActionReference::from_core_action_name("resize-pane-left")
                        .expect("the action name is valid"),
                ),
                reject_reason: RejectReason::MinimumSize,
                help: None,
                repeat_count: NonZeroU32::new(3).expect("3 is not zero"),
            }],
            dropped_command_rejection_count: 2,
            download_offers: vec![HeldDownloadOffer {
                download_id: TransferId::from_bytes([0x11; 32]),
                offer_summary: build_report_offer_summary(),
            }],
            pane_listening_ports: Some(vec![build_test_pane_listening_port(pane_id)]),
            waiting_viewer_requests: vec![
                ViewerRequest::OpenOnViewer {
                    open_on_viewer_request_id: 7,
                },
                ViewerRequest::ClipboardRead {
                    clipboard_read_request_id: 8,
                },
                ViewerRequest::ForwardStart {
                    forward_start_request_id: 9,
                },
            ],
        },
        SessionEvent::NotificationPosted {
            revision: 1,
            posted_entry: build_fixed_notification_entry(),
        },
        SessionEvent::SwitchTo {
            session_id: SessionId::from_uuid(build_fixed_test_uuid()),
            owner_user_id: Some(1001),
        },
        SessionEvent::CommandRejected {
            command_id,
            fired_action: Some(
                ActionReference::from_core_action_name("resize-pane-left")
                    .expect("the action name is valid"),
            ),
            reject_reason: RejectReason::MinimumSize,
            help: Some("the pane is at its minimum width".to_string()),
        },
        SessionEvent::Pong,
        SessionEvent::RoundTripAnswer {
            request_id: 9,
            session_uptime: Some(MachineUptime::from_millis(5000)),
        },
        SessionEvent::PaneLinkFound {
            request_id: 10,
            pane_link: crate::protocol::PaneLink::Uri {
                uri: "https://example.com".to_string(),
            },
        },
        SessionEvent::ClientActionRequested {
            client_action_request_id: 1,
            action_reference: ActionReference::from_core_action_name("toggle-notification-center")
                .expect("the action name is valid"),
        },
        SessionEvent::OpenOnViewerRequested {
            open_on_viewer_request_id: 2,
            pane_id,
            targets: vec![crate::protocol::ViewerOpenTarget::Url {
                url: "https://example.com".to_string(),
            }],
            options: crate::protocol::ViewerOpenOptions::default(),
        },
        SessionEvent::ClipboardReadRequested {
            clipboard_read_request_id: 3,
            pane_id,
        },
        SessionEvent::DownloadOffered {
            download_id: TransferId::from_bytes([0x11; 32]),
            offer_summary: build_report_offer_summary(),
        },
        SessionEvent::DownloadOfferWithdrawn {
            download_id: TransferId::from_bytes([0x11; 32]),
        },
        SessionEvent::PaneListeningPortsChanged {
            pane_listening_ports: vec![build_test_pane_listening_port(pane_id)],
        },
        SessionEvent::ViewerRequestWithdrawn {
            viewer_request: ViewerRequest::OpenOnViewer {
                open_on_viewer_request_id: 7,
            },
        },
    ]
}

/// One pane listening port: pane `pane_id`, port 5173, connect host
/// `127.0.0.1`, program `vite`.
fn build_test_pane_listening_port(pane_id: PaneId) -> crate::forward_stream::PaneListeningPort {
    crate::forward_stream::PaneListeningPort {
        pane_id,
        port: 5173,
        connect_host: "127.0.0.1".to_string(),
        program_name: "vite".to_string(),
    }
}

/// The summary of an offer of `report.pdf`, 2100000 bytes.
fn build_report_offer_summary() -> DownloadOfferSummary {
    DownloadOfferSummary {
        first_entry_name: "report.pdf".to_string(),
        top_level_entry_count: 1,
        total_byte_count: 2_100_000,
    }
}

#[test]
fn every_event_survives_a_round_trip_field_for_field() {
    for expected_event in list_test_events() {
        let serialized_event_json = serde_json::to_string(&expected_event).expect("event encodes");
        let decoded_event: SessionEvent =
            serde_json::from_str(&serialized_event_json).expect("event decodes");

        assert_eq!(decoded_event, expected_event);
    }
}

#[test]
fn an_image_content_start_survives_a_round_trip() {
    let expected_event = SessionEvent::ImageContentStart {
        image_transfer: build_test_image_transfer(),
    };

    let serialized_event_json =
        serde_json::to_string(&expected_event).expect("the image event encodes");
    let decoded_event: SessionEvent =
        serde_json::from_str(&serialized_event_json).expect("the image event decodes");
    assert_eq!(decoded_event, expected_event);
}

#[test]
fn an_image_content_release_has_the_pinned_wire_shape() {
    assert_eq!(
        serde_json::to_value(SessionEvent::ImageContentReleased {
            image_content_ids: vec![3, 1, 4],
        })
        .expect("the image release encodes"),
        json!({"ImageContentReleased": {"image_content_ids": [3, 1, 4]}})
    );
}

#[test]
fn an_image_content_start_has_the_pinned_wire_shape() {
    assert_eq!(
        serde_json::to_value(SessionEvent::ImageContentStart {
            image_transfer: build_test_image_transfer(),
        })
        .expect("the image start encodes"),
        json!({
            "ImageContentStart": {
                "image_transfer": {
                    "image_content_id": 1,
                    "image_record": {
                        "protocol": "Kitty",
                        "pixel_width": 2,
                        "pixel_height": 1,
                        "image_action": "Display",
                        "display": {
                            "requested_width": null,
                            "requested_height": null,
                            "is_aspect_ratio_preserved": true,
                            "sixel_background": null,
                            "image_id": null,
                            "image_number": null,
                            "placement_id": null,
                            "usage_hints": 0,
                            "is_unicode_placeholder": false,
                            "z_index": 0,
                            "relative_image_id": null,
                            "relative_placement_id": null,
                            "relative_column_offset": 0,
                            "relative_row_offset": 0,
                            "requested_column_count": null,
                            "requested_row_count": null,
                            "source_pixel_offset_x": null,
                            "source_pixel_offset_y": null,
                            "cell_pixel_offset_x": null,
                            "cell_pixel_offset_y": null,
                            "should_move_cursor": true
                        },
                        "anchor_cell": [0, 0]
                    },
                    "image_byte_count": 8
                }
            }
        })
    );
}

#[test]
fn a_mouse_answer_survives_a_round_trip_field_for_field() {
    let pane_id = PaneId::from_uuid(build_fixed_test_uuid());
    let other_pane_id = PaneId::new();
    let expected_events = [
        // The normal case: the round ran and had nothing to report.
        SessionEvent::MouseAnswer {
            request_id: 7,
            mouse_answers: Vec::new(),
        },
        SessionEvent::MouseAnswer {
            request_id: 8,
            mouse_answers: vec![MouseAnswer::Scrolled {
                pane_id,
                top_row_number: None,
            }],
        },
        SessionEvent::MouseAnswer {
            request_id: 9,
            mouse_answers: vec![MouseAnswer::Scrolled {
                pane_id,
                top_row_number: Some(938),
            }],
        },
        SessionEvent::MouseAnswer {
            request_id: 10,
            mouse_answers: vec![MouseAnswer::Resized {
                pane_id,
                border_side: Direction::Up,
                resize_step: -1,
                applied_cell_count: 0,
            }],
        },
        SessionEvent::MouseAnswer {
            request_id: 11,
            mouse_answers: vec![
                MouseAnswer::Scrolled {
                    pane_id,
                    top_row_number: Some(938),
                },
                MouseAnswer::Resized {
                    pane_id,
                    border_side: Direction::Up,
                    resize_step: -1,
                    applied_cell_count: 0,
                },
            ],
        },
        // Two border moves in one round: each entry names its own border and
        // its own direction, so the pair stays told apart across the wire.
        SessionEvent::MouseAnswer {
            request_id: 12,
            mouse_answers: vec![
                MouseAnswer::Resized {
                    pane_id,
                    border_side: Direction::Up,
                    resize_step: -1,
                    applied_cell_count: 8,
                },
                MouseAnswer::Resized {
                    pane_id: other_pane_id,
                    border_side: Direction::Left,
                    resize_step: 1,
                    applied_cell_count: 1,
                },
            ],
        },
    ];

    for expected_event in expected_events {
        let serialized_event_json = serde_json::to_string(&expected_event).expect("event encodes");
        let decoded_event: SessionEvent =
            serde_json::from_str(&serialized_event_json).expect("event decodes");

        assert_eq!(decoded_event, expected_event);
    }
}

#[test]
fn a_host_write_survives_a_round_trip() {
    // A byte over 127 and a control byte: a spelling that mangled either shows
    // up here.
    let expected_event = SessionEvent::HostWrite {
        host_write_bytes: b"\x1b]9;hi\x07\xc3\xa9".to_vec(),
    };

    let serialized_event_json = serde_json::to_string(&expected_event).expect("event encodes");
    let decoded_event: SessionEvent =
        serde_json::from_str(&serialized_event_json).expect("event decodes");

    assert_eq!(
        decoded_event,
        SessionEvent::HostWrite {
            host_write_bytes: vec![0x1b, b']', b'9', b';', b'h', b'i', 0x07, 0xc3, 0xa9],
        }
    );
    assert_eq!(decoded_event, expected_event);
}

#[test]
fn an_absent_optional_field_round_trips_as_absent() {
    let sent_events = [
        SessionEvent::SwitchTo {
            session_id: SessionId::from_uuid(build_fixed_test_uuid()),
            owner_user_id: None,
        },
        SessionEvent::CommandRejected {
            command_id: CommandId::from_uuid(build_fixed_test_uuid()),
            fired_action: None,
            reject_reason: RejectReason::TargetGone,
            help: None,
        },
    ];

    for sent_event in sent_events {
        let encoded_json = serde_json::to_string(&sent_event).expect("event encodes");
        let received_event: SessionEvent =
            serde_json::from_str(&encoded_json).expect("event decodes");

        assert_eq!(received_event, sent_event);
    }
}

#[test]
fn the_event_wire_shape_belongs_to_this_protocol_version() {
    // The exact encoding of every structure frame an attached client reads,
    // at protocol version 7.
    let wire_identifier = "00000000-0000-0000-0000-000000000001";

    assert_eq!(
        list_test_events()
            .iter()
            .map(|event| serde_json::to_value(event).expect("event encodes"))
            .collect::<Vec<serde_json::Value>>(),
        vec![
            json!("ImageCacheReset"),
            json!({ "ImageContentReleased": { "image_content_ids": [3, 1, 4] } }),
            json!({ "PanePlacementCommitted": {
                "command_id": wire_identifier,
                "source_pane_ids": [wire_identifier],
                "source_tab_id": wire_identifier,
                "destination_tab_id": wire_identifier,
                "placement_target": {
                    "Tiled": {
                        "Split": {
                            "destination_tab_id": wire_identifier,
                            "anchor": { "Pane": wire_identifier },
                            "direction": "Right"
                        }
                    }
                }
            } }),
            json!({ "PaneAttentionRaised": {
                "pane_id": wire_identifier,
                "tab_id": wire_identifier,
                "reason": "Bell",
                "raised_at": { "secs_since_epoch": 0, "nanos_since_epoch": 0 }
            } }),
            json!({ "PaneAttentionCleared": {
                "pane_id": wire_identifier,
                "tab_id": null,
                "client_id": wire_identifier
            } }),
            json!({ "PaneRemoved": { "pane_id": wire_identifier } }),
            json!("Quit"),
            json!("Restarting"),
            json!("Detached"),
            json!({ "Resync": {
                "dropped_event_count": 4,
                "notification_queue": build_fixed_notification_queue_json(),
                "held_panes": [{ "pane_id": wire_identifier, "is_waiting": true }],
                "held_command_rejections": [{
                    "fired_action": "core:resize-pane-left",
                    "reject_reason": "MinimumSize",
                    "help": null,
                    "repeat_count": 3
                }],
                "dropped_command_rejection_count": 2,
                "download_offers": [{
                    "download_id": "11".repeat(32),
                    "offer_summary": {
                        "first_entry_name": "report.pdf",
                        "top_level_entry_count": 1,
                        "total_byte_count": 2_100_000
                    }
                }],
                "pane_listening_ports": [{
                    "pane_id": wire_identifier,
                    "port": 5173,
                    "connect_host": "127.0.0.1",
                    "program_name": "vite"
                }],
                "waiting_viewer_requests": [
                    { "OpenOnViewer": { "open_on_viewer_request_id": 7 } },
                    { "ClipboardRead": { "clipboard_read_request_id": 8 } },
                    { "ForwardStart": { "forward_start_request_id": 9 } }
                ]
            } }),
            json!({ "NotificationPosted": {
                "revision": 1,
                "posted_entry": build_fixed_notification_entry_json()
            } }),
            json!({ "SwitchTo": { "session_id": wire_identifier, "owner_user_id": 1001 } }),
            json!({ "CommandRejected": {
                "command_id": wire_identifier,
                "fired_action": "core:resize-pane-left",
                "reject_reason": "MinimumSize",
                "help": "the pane is at its minimum width"
            } }),
            json!("Pong"),
            json!({ "RoundTripAnswer": { "request_id": 9, "session_uptime": 5000 } }),
            json!({ "PaneLinkFound": {
                "request_id": 10,
                "pane_link": { "Uri": { "uri": "https://example.com" } }
            } }),
            json!({ "ClientActionRequested": {
                "client_action_request_id": 1,
                "action_reference": "core:toggle-notification-center"
            } }),
            json!({ "OpenOnViewerRequested": {
                "open_on_viewer_request_id": 2,
                "pane_id": wire_identifier,
                "targets": [{ "Url": { "url": "https://example.com" } }],
                "options": {
                    "is_revealed": false,
                    "is_new_instance": false,
                    "is_in_background": false
                }
            } }),
            json!({ "ClipboardReadRequested": {
                "clipboard_read_request_id": 3,
                "pane_id": wire_identifier
            } }),
            json!({ "DownloadOffered": {
                "download_id": "11".repeat(32),
                "offer_summary": {
                    "first_entry_name": "report.pdf",
                    "top_level_entry_count": 1,
                    "total_byte_count": 2_100_000
                }
            } }),
            json!({ "DownloadOfferWithdrawn": { "download_id": "11".repeat(32) } }),
            json!({ "PaneListeningPortsChanged": { "pane_listening_ports": [{
                "pane_id": wire_identifier,
                "port": 5173,
                "connect_host": "127.0.0.1",
                "program_name": "vite"
            }] } }),
            json!({ "ViewerRequestWithdrawn": {
                "viewer_request": { "OpenOnViewer": { "open_on_viewer_request_id": 7 } }
            } }),
        ]
    );
}

#[test]
fn an_event_carrying_an_unknown_field_ignores_it() {
    let decoded_event_with_unknown_field: SessionEvent = serde_json::from_str(
        r#"{"ImageContentReleased":{"image_content_ids":[3,1,4],"pinned":true}}"#,
    )
    .expect("a field this build does not know is ignored");

    let decoded_event_without_unknown_field: SessionEvent =
        serde_json::from_str(r#"{"ImageContentReleased":{"image_content_ids":[3,1,4]}}"#)
            .expect("the same frame without the extra field decodes");

    let expected_image_content_released_event = SessionEvent::ImageContentReleased {
        image_content_ids: vec![3, 1, 4],
    };

    assert_eq!(
        decoded_event_with_unknown_field, expected_image_content_released_event,
        "the extra field left nothing behind in the decoded event"
    );
    assert_eq!(
        decoded_event_without_unknown_field,
        expected_image_content_released_event
    );
}

/// A whole frame this build has no name for is handed back as
/// [`MaybeKnown::Unknown`], so the client skips it and keeps reading.
#[test]
fn an_event_this_build_has_no_name_for_reads_as_unknown() {
    let decoded_event: IncomingEvent =
        serde_json::from_str(r#"{"Floated":{"pane_id":"00000000-0000-0000-0000-000000000001"}}"#)
            .expect("an unfamiliar frame reads as unknown, it does not fail");

    assert_eq!(
        decoded_event,
        MaybeKnown::Unknown {
            variant_name: "Floated".to_string()
        }
    );
}

#[test]
fn a_switch_without_its_user_id_is_refused() {
    let decoded_event_result: Result<SessionEvent, _> = serde_json::from_str(
        r#"{"SwitchTo":{"session_id":"00000000-0000-0000-0000-000000000001"}}"#,
    );

    let decode_error =
        decoded_event_result.expect_err("a switch without its user id decoded instead of failing");
    assert_eq!(
        decode_error.to_string(),
        "missing field `owner_user_id` at line 1 column 65"
    );
}

#[test]
fn an_event_missing_a_field_this_version_needs_is_refused() {
    let decoded_event_result: Result<SessionEvent, _> =
        serde_json::from_str(r#"{"ImageContentReleased":{}}"#);

    let decode_error = decoded_event_result
        .expect_err("a frame without its image content ids decoded instead of failing");
    assert_eq!(
        decode_error.to_string(),
        "missing field `image_content_ids` at line 1 column 26"
    );
}

#[test]
fn the_payload_frames_wire_shape_belongs_to_this_protocol_version() {
    // Three frames `list_test_events` leaves out, pinned the same way: a
    // change to any name or type below turns this red.
    let wire_identifier = "00000000-0000-0000-0000-000000000001";
    let pane_id = PaneId::from_uuid(build_fixed_test_uuid());

    assert_eq!(
        serde_json::to_value(SessionEvent::MouseAnswer {
            request_id: 9,
            mouse_answers: vec![
                MouseAnswer::Scrolled {
                    pane_id,
                    top_row_number: Some(938),
                },
                MouseAnswer::Resized {
                    pane_id,
                    border_side: Direction::Up,
                    resize_step: -1,
                    applied_cell_count: 0,
                },
            ],
        })
        .expect("event encodes"),
        json!({ "MouseAnswer": {
            "request_id": 9,
            "mouse_answers": [
                { "Scrolled": { "pane_id": wire_identifier, "top_row_number": 938 } },
                { "Resized": { "pane_id": wire_identifier, "border_side": "Up", "resize_step": -1, "applied_cell_count": 0 } }
            ]
        } })
    );
    assert_eq!(
        serde_json::to_value(SessionEvent::HostWrite {
            host_write_bytes: vec![0x1b, b']', 0xc3, 0xa9],
        })
        .expect("event encodes"),
        json!({ "HostWrite": { "host_write_bytes": "G13DqQ==" } })
    );
    assert_eq!(
        serde_json::to_value(SessionEvent::ClipboardCopyPart {
            copied_bytes: vec![0x1b, b']', 0xc3, 0xa9],
        })
        .expect("event encodes"),
        json!({ "ClipboardCopyPart": { "copied_bytes": "G13DqQ==" } })
    );
    assert_eq!(
        serde_json::to_value(SessionEvent::ClipboardCopyRequested {
            pane_id: PaneId::from_uuid(build_fixed_test_uuid()),
            clipboard_targets: "cp".to_string(),
            copied_bytes: b"hi".to_vec(),
            is_program_copy: true,
        })
        .expect("event encodes"),
        json!({ "ClipboardCopyRequested": {
            "pane_id": build_fixed_test_uuid().to_string(),
            "clipboard_targets": "cp",
            "copied_bytes": "aGk=",
            "is_program_copy": true
        } })
    );
}

#[test]
fn a_host_write_travels_as_one_base64_string() {
    let expected_event = SessionEvent::HostWrite {
        host_write_bytes: vec![0x1b, b']', 0xc3, 0xa9],
    };

    let serialized_event_json = serde_json::to_string(&expected_event).expect("event encodes");

    assert_eq!(
        serialized_event_json,
        r#"{"HostWrite":{"host_write_bytes":"G13DqQ=="}}"#
    );
    let decoded_event: SessionEvent =
        serde_json::from_str(&serialized_event_json).expect("event decodes");
    assert_eq!(decoded_event, expected_event);
}

#[test]
fn every_byte_value_survives_a_host_write() {
    let all_host_write_bytes: Vec<u8> = (0..=u8::MAX).collect();
    let expected_event = SessionEvent::HostWrite {
        host_write_bytes: all_host_write_bytes.clone(),
    };

    let serialized_event_json = serde_json::to_value(&expected_event).expect("event encodes");

    assert_eq!(
        serialized_event_json,
        json!({ "HostWrite": { "host_write_bytes": "\
AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8gISIjJCUmJygpKissLS4vMDEyMzQ1Njc4OTo7\
PD0+P0BBQkNERUZHSElKS0xNTk9QUVJTVFVWV1hZWltcXV5fYGFiY2RlZmdoaWprbG1ub3BxcnN0dXZ3\
eHl6e3x9fn+AgYKDhIWGh4iJiouMjY6PkJGSk5SVlpeYmZqbnJ2en6ChoqOkpaanqKmqq6ytrq+wsbKz\
tLW2t7i5uru8vb6/wMHCw8TFxsfIycrLzM3Oz9DR0tPU1dbX2Nna29zd3t/g4eLj5OXm5+jp6uvs7e7v\
8PHy8/T19vf4+fr7/P3+/w==" } })
    );
    let decoded_event: SessionEvent =
        serde_json::from_value(serialized_event_json).expect("event decodes");
    assert_eq!(
        decoded_event,
        SessionEvent::HostWrite {
            host_write_bytes: all_host_write_bytes,
        }
    );
}

#[test]
fn a_host_write_carrying_a_list_of_numbers_is_refused() {
    let decode_error = serde_json::from_str::<SessionEvent>(
        r#"{"HostWrite":{"host_write_bytes":[27,93,195,169]}}"#,
    )
    .expect_err("a number list is not base64 text");

    assert_eq!(
        decode_error.to_string(),
        "invalid type: sequence, expected bytes as a base64 string at line 1 column 33"
    );
}

#[test]
fn an_empty_host_write_reads_as_no_bytes() {
    let decoded_event: SessionEvent =
        serde_json::from_str(r#"{"HostWrite":{"host_write_bytes":""}}"#).expect("event decodes");

    assert_eq!(
        decoded_event,
        SessionEvent::HostWrite {
            host_write_bytes: Vec::new(),
        }
    );
}

#[test]
fn a_host_write_carrying_a_number_is_refused() {
    let decode_error =
        serde_json::from_str::<SessionEvent>(r#"{"HostWrite":{"host_write_bytes":27}}"#)
            .expect_err("a number is not base64 text");

    assert_eq!(
        decode_error.to_string(),
        "invalid type: integer `27`, expected bytes as a base64 string at line 1 column 35"
    );
}

#[test]
fn a_host_write_carrying_text_that_is_not_base64_is_refused() {
    let decode_error =
        serde_json::from_str::<SessionEvent>(r#"{"HostWrite":{"host_write_bytes":"a"}}"#)
            .expect_err("one character is not a base64 group");

    assert!(
        decode_error
            .to_string()
            .contains("the base64 text length is not a multiple of four"),
        "unexpected refusal: {decode_error}"
    );
}

#[test]
fn numeric_fields_round_trip_at_their_extremes() {
    let expected_events = [
        SessionEvent::Resync {
            dropped_event_count: u64::MAX,
            notification_queue: build_fixed_session_notification_queue(),
            held_panes: Vec::new(),
            held_command_rejections: vec![HeldCommandRejection {
                fired_action: None,
                reject_reason: RejectReason::TargetGone,
                help: None,
                repeat_count: NonZeroU32::MAX,
            }],
            dropped_command_rejection_count: u64::MAX,
            download_offers: Vec::new(),
            pane_listening_ports: None,
            waiting_viewer_requests: Vec::new(),
        },
        SessionEvent::MouseAnswer {
            request_id: u64::MAX,
            mouse_answers: Vec::new(),
        },
        SessionEvent::HostWrite {
            host_write_bytes: vec![0, 255],
        },
        SessionEvent::ClipboardCopyPart {
            copied_bytes: vec![0, 255],
        },
        SessionEvent::ClipboardCopyRequested {
            pane_id: PaneId::new(),
            clipboard_targets: String::new(),
            copied_bytes: vec![0, 255],
            is_program_copy: true,
        },
    ];

    for expected_event in expected_events {
        let serialized_event_json = serde_json::to_string(&expected_event).expect("event encodes");
        let decoded_event: SessionEvent =
            serde_json::from_str(&serialized_event_json).expect("event decodes");

        assert_eq!(decoded_event, expected_event);
    }
}

#[test]
fn an_event_whose_unsigned_number_is_negative_is_refused() {
    let dropped_event: Result<SessionEvent, _> =
        serde_json::from_str(r#"{"Resync":{"dropped_event_count":-4}}"#);
    let malformed_image_release_event: Result<SessionEvent, _> =
        serde_json::from_str(r#"{"ImageContentReleased":{"image_content_ids":[-1]}}"#);

    assert_eq!(
        dropped_event
            .expect_err("a negative dropped count decoded instead of failing")
            .to_string(),
        "invalid value: integer `-4`, expected u64 at line 1 column 35"
    );
    assert_eq!(
        malformed_image_release_event
            .expect_err("a negative image content id decoded instead of failing")
            .to_string(),
        "invalid value: integer `-1`, expected u64 at line 1 column 48"
    );
}

#[test]
fn a_held_rejection_that_repeats_zero_times_or_names_no_fired_action_is_refused() {
    let zero_repeat_rejection: Result<HeldCommandRejection, _> = serde_json::from_str(
        r#"{"fired_action":null,"reject_reason":"TargetGone","help":null,"repeat_count":0}"#,
    );
    let rejection_without_fired_action: Result<HeldCommandRejection, _> =
        serde_json::from_str(r#"{"reject_reason":"TargetGone","help":null,"repeat_count":1}"#);

    assert_eq!(
        zero_repeat_rejection
            .expect_err("a run of zero rejections decoded instead of failing")
            .to_string(),
        "invalid value: integer `0`, expected a nonzero u32 at line 1 column 78"
    );
    assert_eq!(
        rejection_without_fired_action
            .expect_err("a run without fired_action decoded instead of failing")
            .to_string(),
        "missing field `fired_action` at line 1 column 59"
    );
}

#[test]
fn an_event_whose_id_is_not_a_uuid_is_refused() {
    let decoded_event: Result<SessionEvent, _> =
        serde_json::from_str(r#"{"SwitchTo":{"session_id":"not-a-uuid","owner_user_id":null}}"#);

    assert_eq!(
        decoded_event
            .expect_err("a session id that is not a UUID decoded instead of failing")
            .to_string(),
        "UUID parsing failed: invalid character: found `n` at 0 at line 1 column 38"
    );
}

/// `Quit` carries no payload on the wire: it serializes as the bare name.
#[test]
fn quit_serializes_as_the_bare_name() {
    assert_eq!(
        serde_json::to_string(&SessionEvent::Quit).expect("serialize"),
        r#""Quit""#
    );
}

/// A frame this build has reads as [`MaybeKnown::Known`] through
/// [`IncomingEvent`], whether it carries fields or is a bare name.
#[test]
fn a_frame_this_build_has_reads_as_known() {
    let bare_event: IncomingEvent = serde_json::from_str(r#""Quit""#).expect("a bare name decodes");
    let event_with_fields: IncomingEvent =
        serde_json::from_str(r#"{"ImageContentReleased":{"image_content_ids":[7]}}"#)
            .expect("a frame decodes");

    assert_eq!(bare_event, MaybeKnown::Known(SessionEvent::Quit));
    assert_eq!(
        event_with_fields,
        MaybeKnown::Known(SessionEvent::ImageContentReleased {
            image_content_ids: vec![7],
        })
    );
}

#[test]
fn a_resync_without_its_notification_queue_is_refused() {
    let decoded_event_result: Result<SessionEvent, _> =
        serde_json::from_str(r#"{"Resync":{"dropped_event_count":4}}"#);

    let decode_error = decoded_event_result
        .expect_err("a resync without the notification queue decoded instead of failing");
    assert_eq!(
        decode_error.to_string(),
        "missing field `notification_queue` at line 1 column 35"
    );
}

#[test]
fn a_command_rejection_without_its_fired_action_or_help_is_refused() {
    let without_fired_action: Result<SessionEvent, _> = serde_json::from_str(
        r#"{"CommandRejected":{"command_id":"00000000-0000-0000-0000-000000000001","reject_reason":"MinimumSize","help":null}}"#,
    );
    let without_help: Result<SessionEvent, _> = serde_json::from_str(
        r#"{"CommandRejected":{"command_id":"00000000-0000-0000-0000-000000000001","fired_action":null,"reject_reason":"MinimumSize"}}"#,
    );

    assert_eq!(
        without_fired_action
            .expect_err("a rejection without the fired action decoded instead of failing")
            .to_string(),
        "missing field `fired_action` at line 1 column 114"
    );
    assert_eq!(
        without_help
            .expect_err("a rejection without the help decoded instead of failing")
            .to_string(),
        "missing field `help` at line 1 column 122"
    );
}

#[test]
fn a_placement_of_a_floating_pane_writes_a_null_source_tab_id_and_reads_it_back() {
    let wire_identifier = "00000000-0000-0000-0000-000000000001";
    let placement_event = SessionEvent::PanePlacementCommitted {
        command_id: CommandId::from_uuid(build_fixed_test_uuid()),
        source_pane_ids: vec![PaneId::from_uuid(build_fixed_test_uuid())],
        source_tab_id: None,
        destination_tab_id: Some(TabId::from_uuid(build_fixed_test_uuid())),
        placement_target: PanePlacementTarget::Tiled(TiledPlacementTarget::Split {
            destination_tab_id: TabId::from_uuid(build_fixed_test_uuid()),
            anchor: PanePlacementAnchor::Tab,
            direction: Direction::Right,
        }),
    };
    let expected_json = json!({ "PanePlacementCommitted": {
        "command_id": wire_identifier,
        "source_pane_ids": [wire_identifier],
        "source_tab_id": null,
        "destination_tab_id": wire_identifier,
        "placement_target": {
            "Tiled": {
                "Split": {
                    "destination_tab_id": wire_identifier,
                    "anchor": "Tab",
                    "direction": "Right"
                }
            }
        }
    } });

    assert_eq!(
        serde_json::to_value(&placement_event).expect("event encodes"),
        expected_json
    );
    assert_eq!(
        serde_json::from_value::<SessionEvent>(expected_json).expect("event decodes"),
        placement_event
    );
}

#[test]
fn an_event_missing_a_tab_id_field_is_refused() {
    let wire_identifier = "00000000-0000-0000-0000-000000000001";
    let incomplete_events = [
        (
            json!({ "PanePlacementCommitted": {
                "command_id": wire_identifier,
                "source_pane_ids": [wire_identifier],
                "destination_tab_id": null,
                "placement_target": { "Tiled": { "Swap": { "target_pane_id": wire_identifier } } }
            } }),
            "source_tab_id",
        ),
        (
            json!({ "PanePlacementCommitted": {
                "command_id": wire_identifier,
                "source_pane_ids": [wire_identifier],
                "source_tab_id": null,
                "placement_target": { "Tiled": { "Swap": { "target_pane_id": wire_identifier } } }
            } }),
            "destination_tab_id",
        ),
    ];

    for (incomplete_event_json, missing_field_name) in incomplete_events {
        assert_eq!(
            serde_json::from_value::<SessionEvent>(incomplete_event_json)
                .expect_err("an event without the field is refused")
                .to_string(),
            format!("missing field `{missing_field_name}`")
        );
    }
}

/// Encode `session_event` as one frame into a new buffer.
fn write_session_event_frame(session_event: &SessionEvent) -> Result<Vec<u8>, IpcError> {
    let mut written_frame_bytes = Vec::new();
    crate::transport::write_message(&mut written_frame_bytes, session_event)?;
    Ok(written_frame_bytes)
}

#[test]
fn clipboard_copy_events_of_the_largest_size_fit_one_frame() {
    let clipboard_copy_part = SessionEvent::ClipboardCopyPart {
        copied_bytes: vec![0xff; MAX_CLIPBOARD_COPY_PART_BYTE_COUNT],
    };
    let clipboard_copy = SessionEvent::ClipboardCopyRequested {
        pane_id: PaneId::new(),
        clipboard_targets: "01234567cpqs".to_string(),
        copied_bytes: vec![0xff; MAX_CLIPBOARD_COPY_PART_BYTE_COUNT],
        is_program_copy: true,
    };

    assert_eq!(
        write_session_event_frame(&clipboard_copy_part)
            .expect("the largest part fits one frame")
            .len(),
        4 + 16_777_037
    );
    assert_eq!(
        write_session_event_frame(&clipboard_copy)
            .expect("the largest copy with every target fits one frame")
            .len(),
        4 + 16_777_149
    );
}
