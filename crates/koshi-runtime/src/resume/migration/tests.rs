//! Tests for conversion of saved sessions, images, and placement errors.

use std::sync::Arc;

use super::*;
use crate::resume::read_resume_body;
use koshi_core::notification::{NotificationEntry, NotificationSource};
use koshi_core::process::PtySize;
use koshi_terminal::grid::state::Cell;

/// Every path in `migrated_json` whose value `decoded_json` does not hold at the
/// same path. `.name` extends a path into an object field and `[index]` into an
/// array item; a path stops at the first value that differs.
fn list_json_paths_lost_by_decoding(
    migrated_json: &Value,
    decoded_json: &Value,
    json_path: &str,
) -> Vec<String> {
    match (migrated_json, decoded_json) {
        (Value::Object(migrated_fields), Value::Object(decoded_fields)) => migrated_fields
            .iter()
            .flat_map(|(field_name, migrated_field)| {
                let field_path = format!("{json_path}.{field_name}");
                match decoded_fields.get(field_name) {
                    Some(decoded_field) => {
                        list_json_paths_lost_by_decoding(migrated_field, decoded_field, &field_path)
                    }
                    None => vec![field_path],
                }
            })
            .collect(),
        (Value::Array(migrated_items), Value::Array(decoded_items))
            if migrated_items.len() == decoded_items.len() =>
        {
            migrated_items
                .iter()
                .zip(decoded_items)
                .enumerate()
                .flat_map(|(item_index, (migrated_item, decoded_item))| {
                    list_json_paths_lost_by_decoding(
                        migrated_item,
                        decoded_item,
                        &format!("{json_path}[{item_index}]"),
                    )
                })
                .collect()
        }
        _ if migrated_json == decoded_json => Vec::new(),
        _ => vec![json_path.to_string()],
    }
}

/// `decoded_pane_json` with its grids and history written back in the shape
/// resume format 4 stores them: each grid as `rows` of JSON cells beside a
/// `row_metadata` list, the alternate screen as its grid (one with no grid as
/// its blank grid at the primary screen's size), and each history line as a
/// pair of its JSON cells and its metadata. A hard-ended history line leaves
/// out its trailing default blanks.
fn write_stored_rows_as_format_four_cells(decoded_pane_json: &mut Value) {
    use koshi_terminal::grid::row_snapshot::RowSnapshot;
    use koshi_terminal::grid::state::{Cell, Grid, RowEnd};
    use koshi_terminal::style::Style;

    let terminal_state_json = &mut decoded_pane_json["terminal_state"];
    let alternate_json = terminal_state_json["alternate"].take();
    terminal_state_json["alternate"] = match alternate_json.get("Blank") {
        Some(blank_json) => {
            let fill_style: Style = serde_json::from_value(blank_json["fill_style"].clone())
                .expect("read the blank alternate style");
            let primary_grid: Grid = serde_json::from_value(terminal_state_json["primary"].clone())
                .expect("read the primary grid");
            let (row_count, column_count) = primary_grid.get_grid_dimensions();
            serde_json::to_value(Grid::build_blank(row_count, column_count, fill_style))
                .expect("encode the blank alternate grid")
        }
        None => alternate_json["Allocated"].clone(),
    };
    for grid_name in ["primary", "alternate"] {
        let stored_rows: Vec<RowSnapshot> =
            serde_json::from_value(terminal_state_json[grid_name]["rows"].take())
                .expect("read the stored grid rows");
        terminal_state_json[grid_name] = serde_json::json!({
            "rows": stored_rows
                .iter()
                .map(RowSnapshot::decode_row_cells)
                .collect::<Vec<Vec<Cell>>>(),
            "row_metadata": stored_rows
                .iter()
                .map(RowSnapshot::get_row_metadata)
                .collect::<Vec<_>>(),
        });
    }
    let stored_lines: Vec<RowSnapshot> =
        serde_json::from_value(terminal_state_json["scrollback"]["retained_lines"].take())
            .expect("read the stored history lines");
    terminal_state_json["scrollback"]["retained_lines"] = serde_json::to_value(
        stored_lines
            .iter()
            .map(|row_snapshot| {
                let mut line_cells = row_snapshot.decode_row_cells();
                if row_snapshot.get_row_metadata().row_end == RowEnd::Hard {
                    while line_cells.last() == Some(&Cell::build_blank()) {
                        line_cells.pop();
                    }
                }
                (line_cells, row_snapshot.get_row_metadata())
            })
            .collect::<Vec<_>>(),
    )
    .expect("encode the history lines");
}

/// Formats 4 and 5 store `device_query_replies`, `shell_integration_facts`
/// and `scrollback.retained_byte_count` in each carried terminal state, and
/// the decoded pane writes none of them. The
/// format-4 fixture carries 4 panes and the format-5 fixture carries 6.
#[test]
fn every_migrated_field_of_each_released_fixture_survives_decoding() {
    let mut lost_json_paths = Vec::new();
    for (source_resume_format, body_field_name, fixture_text) in [
        (2, "body", include_str!("../fixtures/format_two.json")),
        (3, "body", include_str!("../fixtures/format_three.json")),
        (4, "raw_body", include_str!("../fixtures/format_four.json")),
        (5, "raw_body", include_str!("../fixtures/format_five.json")),
    ] {
        let body_field_names = get_resume_body_field_names(source_resume_format);
        let fixture_fields =
            parse_unique_json_object(fixture_text, "fixture").expect("read the fixture");
        let body_fields = parse_unique_json_object(fixture_fields[body_field_name].get(), "body")
            .expect("read the body");
        let sessions = parse_unique_json_object(
            body_fields[body_field_names.sessions_field_name].get(),
            "sessions",
        )
        .expect("read the sessions");
        for (session_key, raw_session) in sessions {
            let migrated_session_bytes = migrate_previous_session_json(
                source_resume_format,
                &session_key,
                raw_session,
                &mut false,
                &mut HashMap::new(),
            )
            .expect("migrate the session");
            let migrated_session: Value =
                serde_json::from_slice(&migrated_session_bytes).expect("read the migrated session");
            let decoded_session: Session = serde_json::from_slice(&migrated_session_bytes)
                .expect("decode the migrated session");
            lost_json_paths.extend(list_json_paths_lost_by_decoding(
                &migrated_session,
                &serde_json::to_value(&decoded_session).expect("encode the decoded session"),
                &format!("format {source_resume_format} session"),
            ));
        }
        let mut ancillary_pane_fields = BTreeMap::new();
        for &field_name in body_field_names.ancillary_pane_field_names {
            if let Some(raw_fields) = body_fields.get(field_name) {
                ancillary_pane_fields.insert(
                    field_name,
                    parse_unique_json_object(raw_fields.get(), field_name)
                        .expect("read the pane fields"),
                );
            }
        }
        let pane_states = parse_unique_json_object(
            body_fields[body_field_names.pane_states_field_name].get(),
            "panes",
        )
        .expect("read the pane states");
        for (pane_key, raw_pane_state) in pane_states {
            if source_resume_format >= OLDEST_FORMAT_WITH_CURRENT_TERMINAL_STATE {
                let saved_pane: Value =
                    serde_json::from_str(raw_pane_state.get()).expect("read the saved pane");
                let migrated_pane_bytes = add_missing_terminal_state_fields_to_pane_state(
                    raw_pane_state.get(),
                    &pane_key,
                )
                .expect("migrate the pane");
                let decoded_pane =
                    serde_json::from_slice::<ResumeFormat5CarriedPaneState>(&migrated_pane_bytes)
                        .expect("decode the saved pane")
                        .into_carried_pane_state();
                lost_json_paths.extend(list_json_paths_lost_by_decoding(
                    &saved_pane,
                    &serde_json::to_value(&decoded_pane).expect("encode the decoded pane"),
                    &format!("format {source_resume_format} pane"),
                ));
                continue;
            }
            let migrated_pane_bytes =
                if source_resume_format >= OLDEST_FORMAT_WITH_CURRENT_PANE_FIELDS {
                    add_missing_terminal_state_fields_to_pane_state(raw_pane_state.get(), &pane_key)
                        .expect("migrate the pane")
                } else {
                    migrate_previous_pane_json(
                        source_resume_format,
                        &pane_key,
                        raw_pane_state,
                        &ancillary_pane_fields,
                    )
                    .expect("migrate the pane")
                };
            let migrated_pane: Value =
                serde_json::from_slice(&migrated_pane_bytes).expect("read the migrated pane");
            let decoded_pane =
                serde_json::from_slice::<ResumeFormat4CarriedPaneState>(&migrated_pane_bytes)
                    .expect("decode the migrated pane")
                    .into_carried_pane_state();
            let mut decoded_pane_json =
                serde_json::to_value(&decoded_pane).expect("encode the decoded pane");
            write_stored_rows_as_format_four_cells(&mut decoded_pane_json);
            lost_json_paths.extend(list_json_paths_lost_by_decoding(
                &migrated_pane,
                &decoded_pane_json,
                &format!("format {source_resume_format} pane"),
            ));
        }
    }

    let mut expected_lost_json_paths = Vec::new();
    for (source_resume_format, carried_pane_count) in [(4, 4), (5, 6)] {
        for _ in 0..carried_pane_count {
            for field_name in [
                "device_query_replies",
                "shell_integration_facts",
                "scrollback.retained_byte_count",
            ] {
                expected_lost_json_paths.push(format!(
                    "format {source_resume_format} pane.terminal_state.{field_name}"
                ));
            }
        }
    }
    expected_lost_json_paths.sort();
    lost_json_paths.sort();
    assert_eq!(lost_json_paths, expected_lost_json_paths);
}

#[test]
fn migrate_cell_extra_preserves_placeholder_and_native_image_coordinates() {
    let mut released_cell_extra = serde_json::json!({
        "combining": ['\u{0301}'],
        "image_placeholder": {
            "image_id": 7,
            "placement_id": 8,
            "row": 3,
            "column": 4,
            "image_id_msb": 1
        },
        "image_fragments": [
            {"source": 9, "row": 5, "column": 6},
            {"source": 10, "row": 7, "column": 8}
        ]
    });

    migrate_cell_extra(&mut released_cell_extra).expect("migrate released cell metadata");

    assert_eq!(
        released_cell_extra,
        serde_json::json!({
            "combining": ['\u{0301}'],
            "image_placeholder": {
                "image_id": 7,
                "placement_id": 8,
                "source_row": 3,
                "source_column": 4,
                "image_id_msb": 1
            },
            "image_fragments": [
                {"image_source_id": 9, "source_row_index": 5, "source_column_index": 6},
                {"image_source_id": 10, "source_row_index": 7, "source_column_index": 8}
            ]
        })
    );
    let mut migrated_cell = serde_json::to_value(koshi_terminal::grid::state::Cell::build_blank())
        .expect("encode a blank cell");
    migrated_cell["combining"] = released_cell_extra;
    let decoded_cell: koshi_terminal::grid::state::Cell =
        serde_json::from_value(migrated_cell.clone()).expect("decode the migrated cell");
    assert_eq!(
        serde_json::to_value(&decoded_cell).expect("encode the decoded cell"),
        migrated_cell
    );
}

#[test]
fn format_three_terminal_defaults_equal_the_current_terminal_defaults() {
    let current_terminal_fields = serde_json::to_value(
        koshi_terminal::state::TerminalState::from_pty_size(koshi_core::process::PtySize {
            row_count: 1,
            column_count: 1,
        }),
    )
    .expect("encode the current terminal defaults");

    for (field_name, default_value) in build_format_three_terminal_defaults() {
        assert_eq!(
            current_terminal_fields[field_name], default_value,
            "{field_name}"
        );
    }
}

#[test]
fn resume_readers_reject_session_ids_repeated_with_different_letter_case() {
    let fixture_json: Value = serde_json::from_str(include_str!("../fixtures/format_three.json"))
        .expect("parse released resume fixture");
    let previous_sessions = fixture_json["body"]["sessions"]
        .as_object()
        .expect("released sessions");
    assert_eq!(previous_sessions.len(), 1);
    let (session_key, previous_session) = previous_sessions.iter().next().expect("one session");
    let session_id = serde_json::from_value::<SessionId>(Value::String(session_key.clone()))
        .expect("released session id");
    let uppercase_session_key = session_key.to_ascii_uppercase();
    assert_ne!(uppercase_session_key, *session_key);
    let previous_session_json =
        serde_json::to_string(previous_session).expect("encode released session");
    let previous_body_json = format!(
        r#"{{"sessions":{{"{session_key}":{previous_session_json},"{uppercase_session_key}":{previous_session_json}}},"engines":{{}}}}"#
    );

    let previous_error = migrate_resume_body(3, &previous_body_json)
        .expect_err("equivalent released session keys must be refused");
    match previous_error {
        StorageError::Corrupt { detail } => assert_eq!(
            detail,
            format!("resume body has duplicate session id {session_id}")
        ),
        unexpected_storage_error => {
            panic!("expected corrupt resume body, got {unexpected_storage_error:?}")
        }
    }

    let migrated_body = migrate_resume_body(3, &fixture_json["body"].to_string())
        .expect("migrate released session");
    let migrated_session = &migrated_body.session_by_id[&session_id];
    let migrated_session_json =
        serde_json::to_string(migrated_session).expect("encode current session");
    let current_body_prefix = format!(
        r#"{{"session_by_id":{{"{session_key}":{migrated_session_json},"{uppercase_session_key}":"#
    );
    let duplicate_session_end_column = current_body_prefix.len() + migrated_session_json.len() + 1;
    let current_body_json = format!("{current_body_prefix}{migrated_session_json}")
        + r#"},"carried_pane_state_by_pane_id":{},"carried_quit":null}"#;
    let current_raw_body = RawValue::from_string(current_body_json).expect("current body JSON");
    let current_error = read_resume_body(RESUME_FORMAT, &current_raw_body)
        .expect_err("equivalent current session keys must be refused");
    match current_error {
        StorageError::Corrupt { detail } => assert_eq!(
            detail,
            format!(
                "resume body is unreadable: duplicate session id {session_id} at line 1 column {duplicate_session_end_column}"
            )
        ),
        unexpected_storage_error => {
            panic!("expected corrupt resume body, got {unexpected_storage_error:?}")
        }
    }
}

#[test]
fn migrate_resume_body_rejects_duplicate_session_map_fields() {
    let previous_body = r#"{"sessions":{},"sessions":{},"engines":{}}"#;

    let migration_error =
        migrate_resume_body(3, previous_body).expect_err("duplicate sessions field is invalid");

    match migration_error {
        StorageError::Corrupt { detail } => {
            assert_eq!(detail, "resume body has duplicate field body.sessions");
        }
        unexpected_storage_error => {
            panic!("expected corrupt resume body, got {unexpected_storage_error:?}")
        }
    }
}

#[test]
fn migrate_decoded_image_keeps_large_byte_array_opaque_until_serialization() {
    let image_bytes = format!("[{}]", vec!["255"; 1024 * 1024].join(","));
    let previous_image = format!(r#"{{"width":512,"height":512,"rgba":{image_bytes}}}"#);
    let mut opaque_byte_arrays = Vec::new();
    let mut decoded_image = parse_json_fragment(&previous_image, &mut opaque_byte_arrays)
        .expect("parse released decoded image");

    assert_eq!(opaque_byte_arrays.len(), 1);
    assert_eq!(opaque_byte_arrays[0].get(), image_bytes);
    assert_eq!(decoded_image["rgba"], serde_json::json!([0]));
    migrate_decoded_image(&mut decoded_image).expect("migrate decoded image fields");

    let migrated_image = serde_json::to_string(&JsonWithOpaqueByteArrays {
        json_value: &decoded_image,
        opaque_byte_arrays: &opaque_byte_arrays,
    })
    .expect("serialize decoded image with raw bytes");
    assert_eq!(
        migrated_image,
        format!(r#"{{"pixel_height":512,"pixel_width":512,"rgba_bytes":{image_bytes}}}"#)
    );
}

#[test]
fn migrate_nested_graphics_error_keeps_its_protocol_and_placement_reason() {
    let mut previous_error = serde_json::json!({
        "PlacementRejected": {
            "protocol": "Kitty",
            "reason": "NoParent"
        }
    });
    migrate_graphics_error(&mut previous_error).expect("migrate nested graphics error");
    let current_error = serde_json::json!({
        "PlacementRejected": {
            "protocol": "Kitty",
            "placement_error": "ParentNotFound"
        }
    });
    assert_eq!(previous_error, current_error);
    serde_json::from_value::<koshi_terminal::graphics::GraphicsError>(previous_error)
        .expect("current graphics error decodes");
}

#[test]
fn migrate_every_previous_image_placement_error_to_its_current_shape() {
    let error_shapes = [
        (
            serde_json::json!("UnsupportedPlacement"),
            serde_json::json!("UnsupportedPlacement"),
        ),
        (
            serde_json::json!("NoParent"),
            serde_json::json!("ParentNotFound"),
        ),
        (
            serde_json::json!("RelativeCycle"),
            serde_json::json!("RelativeCycle"),
        ),
        (
            serde_json::json!("RelativeDepth"),
            serde_json::json!("RelativeDepth"),
        ),
        (
            serde_json::json!("VirtualRelative"),
            serde_json::json!("VirtualRelative"),
        ),
        (
            serde_json::json!({"RelativeOffsetOutOfBounds": {"row": 3, "column": 4}}),
            serde_json::json!({"RelativeOffsetOutOfBounds": {"resolved_row": 3, "resolved_column": 4}}),
        ),
        (
            serde_json::json!({"AnimationFrameNotFound": {"frame": 5}}),
            serde_json::json!({"AnimationFrameNotFound": {"frame_index": 5}}),
        ),
        (
            serde_json::json!("AnimationDataInvalid"),
            serde_json::json!("InvalidAnimationData"),
        ),
        (
            serde_json::json!({"ImageNotFound": {"id": 6, "number": 7}}),
            serde_json::json!({"ImageNotFound": {"image_id": 6, "image_number": 7}}),
        ),
        (
            serde_json::json!({"MissingCellDimensions": {"width": null, "height": null}}),
            serde_json::json!({"MissingCellDimensions": {"requested_width": null, "requested_height": null}}),
        ),
        (
            serde_json::json!({"UnsupportedCellDimensions": {"width": null, "height": null}}),
            serde_json::json!({"UnsupportedCellDimensions": {"requested_width": null, "requested_height": null}}),
        ),
        (
            serde_json::json!({"ZeroSize": {"columns": 8, "rows": 9}}),
            serde_json::json!({"ZeroSize": {"column_count": 8, "row_count": 9}}),
        ),
        (
            serde_json::json!({"SourceOutOfBounds": {"x": 1, "y": 2, "width": 3, "height": 4, "image_width": 5, "image_height": 6}}),
            serde_json::json!({"SourceOutOfBounds": {"source_x": 1, "source_y": 2, "source_pixel_width": 3, "source_pixel_height": 4, "image_pixel_width": 5, "image_pixel_height": 6}}),
        ),
        (
            serde_json::json!({"DimensionsTooLarge": {"columns": 8, "rows": 9}}),
            serde_json::json!({"DimensionsTooLarge": {"column_count": 8, "row_count": 9}}),
        ),
        (
            serde_json::json!({"OutOfBounds": {"row": 1, "column": 2, "columns": 3, "rows": 4, "grid_rows": 5, "grid_columns": 6}}),
            serde_json::json!({"OutOfBounds": {"anchor_row": 1, "anchor_column": 2, "column_count": 3, "row_count": 4, "grid_rows": 5, "grid_columns": 6}}),
        ),
        (
            serde_json::json!({"HistoryOutOfBounds": {"row": 1, "column": 2, "columns": 3, "rows": 4, "first_row": 5, "retained_end": 6}}),
            serde_json::json!({"HistoryOutOfBounds": {"anchor_row": 1, "anchor_column": 2, "column_count": 3, "row_count": 4, "first_row": 5, "retained_end": 6}}),
        ),
        (
            serde_json::json!({"HistoryWidthOutOfBounds": {"row": 1, "column": 2, "columns": 3, "grid_columns": 4}}),
            serde_json::json!({"HistoryWidthOutOfBounds": {"anchor_row": 1, "anchor_column": 2, "column_count": 3, "grid_columns": 4}}),
        ),
        (
            serde_json::json!({"HistoryRangeOverflow": {"total_pushed": 7, "grid_rows": 8}}),
            serde_json::json!({"HistoryRangeOverflow": {"total_pushed_row_count": 7, "grid_rows": 8}}),
        ),
        (
            serde_json::json!({"HistoryRowsExceedCounter": {"retained_rows": 7, "total_pushed": 8}}),
            serde_json::json!({"HistoryRowsExceedCounter": {"retained_row_count": 7, "total_pushed_row_count": 8}}),
        ),
        (
            serde_json::json!("IdentityExhausted"),
            serde_json::json!("IdentityExhausted"),
        ),
        (
            serde_json::json!({"TooManyPlacements": {"count": 7, "limit": 8}}),
            serde_json::json!({"TooManyPlacements": {"placement_count": 7, "placement_limit": 8}}),
        ),
        (
            serde_json::json!({"StorageLimit": {"used_bytes": 7, "requested_bytes": 8, "limit_bytes": 9}}),
            serde_json::json!({"StorageLimit": {"used_byte_count": 7, "requested_byte_count": 8, "byte_limit": 9}}),
        ),
    ];
    for (mut previous_error, current_error) in error_shapes {
        migrate_image_placement_error(&mut previous_error).expect("migrate placement error");
        assert_eq!(previous_error, current_error);
        serde_json::from_value::<koshi_terminal::graphics::ImagePlacementError>(previous_error)
            .expect("current placement error decodes");
    }
}

#[test]
fn migrate_image_display_adds_the_relative_and_suppression_fields_it_lacks() {
    let mut previous_display = serde_json::json!({"z_index": 2});

    migrate_image_display(&mut previous_display).expect("migrate the image display");

    assert_eq!(
        previous_display,
        serde_json::json!({
            "z_index": 2,
            "relative_image_id": null,
            "relative_placement_id": null,
            "relative_column_offset": 0,
            "relative_row_offset": 0,
            "response_suppression_level": 0
        })
    );
}

#[test]
fn migrate_image_display_keeps_the_relative_and_suppression_values_it_has() {
    let mut previous_display = serde_json::json!({
        "relative_image_id": 7,
        "relative_placement_id": 8,
        "relative_offset_x": -3,
        "relative_offset_y": 4,
        "quiet": 2
    });

    migrate_image_display(&mut previous_display).expect("migrate the image display");

    assert_eq!(
        previous_display,
        serde_json::json!({
            "relative_image_id": 7,
            "relative_placement_id": 8,
            "relative_column_offset": -3,
            "relative_row_offset": 4,
            "response_suppression_level": 2
        })
    );
}

#[test]
fn migrate_animation_marks_a_frame_without_gapless_as_not_gapless() {
    let mut previous_animation = serde_json::json!({
        "frames": [
            {"image": {"width": 1, "height": 1, "rgba": [0, 0, 0, 0]}, "delay": 5},
            {"image": {"width": 1, "height": 1, "rgba": [0, 0, 0, 0]}, "delay": 5, "gapless": true}
        ]
    });

    migrate_animation(&mut previous_animation).expect("migrate the animation");

    assert_eq!(
        previous_animation,
        serde_json::json!({
            "frames": [
                {
                    "decoded_image": {"pixel_width": 1, "pixel_height": 1, "rgba_bytes": [0, 0, 0, 0]},
                    "frame_delay": 5,
                    "is_gapless": false
                },
                {
                    "decoded_image": {"pixel_width": 1, "pixel_height": 1, "rgba_bytes": [0, 0, 0, 0]},
                    "frame_delay": 5,
                    "is_gapless": true
                }
            ]
        })
    );
}

#[test]
fn migrate_resume_body_reads_each_format_by_its_own_field_names() {
    for (source_resume_format, resume_body, expected_detail) in [
        (3, r#"{"engines":{}}"#, "body.sessions is missing"),
        (3, r#"{"sessions":{}}"#, "body.engines is missing"),
        (
            4,
            r#"{"sessions":{},"engines":{}}"#,
            "body.session_by_id is missing",
        ),
        (
            4,
            r#"{"session_by_id":{}}"#,
            "body.carried_pane_state_by_pane_id is missing",
        ),
        (
            4,
            r#"{"session_by_id":{},"session_by_id":{},"carried_pane_state_by_pane_id":{}}"#,
            "resume body has duplicate field body.session_by_id",
        ),
    ] {
        match migrate_resume_body(source_resume_format, resume_body) {
            Err(StorageError::Corrupt { detail }) => {
                assert_eq!(detail, expected_detail, "{resume_body}");
            }
            unexpected_result => {
                panic!("expected a corrupt body for {resume_body}, got {unexpected_result:?}")
            }
        }
    }
}

#[test]
fn migrate_resume_body_refuses_a_session_that_is_not_an_object() {
    for (source_resume_format, resume_body, expected_detail) in [
        (
            3,
            r#"{"sessions":{"S":7},"engines":{}}"#,
            "body.sessions.S must be an object",
        ),
        (
            4,
            r#"{"session_by_id":{"S":7},"carried_pane_state_by_pane_id":{}}"#,
            "body.session_by_id.S must be an object",
        ),
    ] {
        match migrate_resume_body(source_resume_format, resume_body) {
            Err(StorageError::Corrupt { detail }) => {
                assert_eq!(detail, expected_detail, "{resume_body}");
            }
            unexpected_result => {
                panic!("expected a corrupt body for {resume_body}, got {unexpected_result:?}")
            }
        }
    }
}

#[test]
fn migrate_resume_body_reads_a_format_four_carried_quit() {
    let migrated_body = migrate_resume_body(
        4,
        r#"{"session_by_id":{},"carried_pane_state_by_pane_id":{},"carried_quit":"Immediate"}"#,
    )
    .expect("an empty format-4 body migrates");

    assert_eq!(migrated_body.carried_quit, Some(CarriedQuit::Immediate));
    assert!(migrated_body.session_by_id.is_empty());
    assert!(migrated_body.carried_pane_state_by_pane_id.is_empty());
}

#[test]
fn migrate_resume_body_refuses_format_four_session_ids_repeated_with_different_letter_case() {
    let fixture_json: Value = serde_json::from_str(include_str!("../fixtures/format_four.json"))
        .expect("parse released resume fixture");
    let saved_sessions = fixture_json["raw_body"]["session_by_id"]
        .as_object()
        .expect("released sessions");
    assert_eq!(saved_sessions.len(), 1);
    let (session_key, saved_session) = saved_sessions.iter().next().expect("one session");
    let session_id = serde_json::from_value::<SessionId>(Value::String(session_key.clone()))
        .expect("released session id");
    let uppercase_session_key = session_key.to_ascii_uppercase();
    assert_ne!(uppercase_session_key, *session_key);
    let saved_session_json = serde_json::to_string(saved_session).expect("encode released session");
    let saved_body_json = format!(
        r#"{{"session_by_id":{{"{session_key}":{saved_session_json},"{uppercase_session_key}":{saved_session_json}}},"carried_pane_state_by_pane_id":{{}}}}"#
    );

    match migrate_resume_body(4, &saved_body_json) {
        Err(StorageError::Corrupt { detail }) => assert_eq!(
            detail,
            format!("resume body has duplicate session id {session_id}")
        ),
        unexpected_result => panic!("expected a corrupt body, got {unexpected_result:?}"),
    }
}

/// The session id every step-four test session carries.
const STEP_FOUR_SESSION_KEY: &str = "00000000-0000-7000-8000-000000000001";

/// [`STEP_FOUR_SESSION_KEY`] as a session id.
fn parse_step_four_session_id() -> SessionId {
    serde_json::from_value(Value::String(STEP_FOUR_SESSION_KEY.to_string()))
        .expect("the session key is a session id")
}

/// Remove the `notification_queue` step 4 gave session `session_key` of
/// `resume_body`, and check it: an empty queue at revision 0, owned by
/// [`STEP_FOUR_SESSION_KEY`].
fn take_added_notification_queue(resume_body: &mut Value, session_key: &str) {
    let notification_queue_json = resume_body["session_by_id"][session_key]
        .as_object_mut()
        .expect("a session is an object")
        .remove("notification_queue")
        .expect("step 4 adds a notification queue");
    let notification_queue: NotificationQueue =
        serde_json::from_value(notification_queue_json).expect("the added queue decodes");
    let session_id = parse_step_four_session_id();

    assert_eq!(
        notification_queue.get_owner(),
        NotificationQueueOwner::Session(session_id)
    );
    assert_eq!(notification_queue.get_revision(), 0);
    assert_eq!(notification_queue.list_queued_entries().count(), 0);
}

#[test]
fn step_four_adds_every_missing_format_five_field_and_keeps_the_ones_present() {
    let mut resume_body = serde_json::json!({
        "session_by_id": {
            "first": {
                "session_id": STEP_FOUR_SESSION_KEY,
                "session_name": "carried",
                "tabs": {
                    "fresh-tab": {"tab_name": "code"},
                    "kept-tab": {
                        "tab_name": "logs",
                        "solved_tab_size": {"column_count": 80, "row_count": 22}
                    }
                },
                "clients": {"client_by_id": {}},
                "panes": {"pane_record_by_id": {}}
            },
            "second": {
                "floating_set": {"members": ["kept-member"]},
                "starting_tab_id": "kept-starting-tab",
                "notification_queue": "kept-queue",
                "tabs": {},
                "clients": {"client_by_id": {}},
                "panes": {"pane_record_by_id": {}}
            }
        },
        "carried_pane_state_by_pane_id": {}
    });

    migrate_resume_four_to_five(&mut resume_body).expect("step 4 converts the body");

    take_added_notification_queue(&mut resume_body, "first");
    assert_eq!(
        resume_body,
        serde_json::json!({
            "session_by_id": {
                "first": {
                    "session_id": STEP_FOUR_SESSION_KEY,
                    "session_name": "carried",
                    "floating_set": {"members": []},
                    "starting_tab_id": null,
                    "tabs": {
                        "fresh-tab": {
                            "tab_name": "code",
                            "solved_tab_size": {"column_count": 0, "row_count": 0}
                        },
                        "kept-tab": {
                            "tab_name": "logs",
                            "solved_tab_size": {"column_count": 80, "row_count": 22}
                        }
                    },
                    "clients": {"client_by_id": {}},
                    "panes": {"pane_record_by_id": {}}
                },
                "second": {
                    "floating_set": {"members": ["kept-member"]},
                    "starting_tab_id": "kept-starting-tab",
                    "notification_queue": "kept-queue",
                    "tabs": {},
                    "clients": {"client_by_id": {}},
                    "panes": {"pane_record_by_id": {}}
                }
            },
            "carried_pane_state_by_pane_id": {}
        })
    );
}

#[test]
fn step_four_turns_a_shown_recovery_notice_into_one_session_not_restored_error() {
    let build_session = |is_recovery_notice_visible: bool| {
        serde_json::json!({
            "session_id": STEP_FOUR_SESSION_KEY,
            "is_recovery_notice_visible": is_recovery_notice_visible,
            "tabs": {},
            "clients": {"client_by_id": {}},
            "panes": {"pane_record_by_id": {}}
        })
    };
    let mut resume_body = serde_json::json!({
        "session_by_id": {"shown": build_session(true), "cleared": build_session(false)},
        "carried_pane_state_by_pane_id": {}
    });
    let migrated_at = SystemTime::now();

    migrate_resume_four_to_five(&mut resume_body).expect("step 4 converts the body");

    let shown_session = resume_body["session_by_id"]["shown"]
        .as_object_mut()
        .expect("a session is an object");
    assert_eq!(shown_session.get("is_recovery_notice_visible"), None);
    let notification_queue: NotificationQueue = serde_json::from_value(
        shown_session
            .remove("notification_queue")
            .expect("step 4 adds a notification queue"),
    )
    .expect("the added queue decodes");
    let session_id = parse_step_four_session_id();
    let notification_entries: Vec<&NotificationEntry> =
        notification_queue.list_queued_entries().collect();
    assert_eq!(notification_entries.len(), 1);
    let notification_entry = notification_entries[0];
    assert_eq!(
        notification_entry.notification_id.owner,
        NotificationQueueOwner::Session(session_id)
    );
    assert_eq!(notification_entry.notification_id.sequence, 0);
    assert_eq!(notification_entry.source, NotificationSource::Core);
    assert_eq!(notification_entry.severity, NotificationSeverity::Error);
    assert_eq!(
        notification_entry.text,
        "The session could not be restored after the restart. A new shell started."
    );
    assert_eq!(notification_entry.repeat_count, 1);
    assert!(notification_entry.created_at >= migrated_at);
    assert_eq!(notification_queue.get_revision(), 1);

    take_added_notification_queue(&mut resume_body, "cleared");
    assert_eq!(
        resume_body["session_by_id"]["cleared"].get("is_recovery_notice_visible"),
        None
    );
}

#[test]
fn step_four_removes_the_placement_revision_of_each_session() {
    let mut resume_body = serde_json::json!({
        "session_by_id": {
            "first": {
                "session_id": STEP_FOUR_SESSION_KEY,
                "placement_revision": 4,
                "floating_set": {"members": []},
                "tabs": {},
                "clients": {"client_by_id": {}},
                "panes": {"pane_record_by_id": {}}
            }
        },
        "carried_pane_state_by_pane_id": {}
    });

    migrate_resume_four_to_five(&mut resume_body).expect("step 4 converts the body");

    take_added_notification_queue(&mut resume_body, "first");
    assert_eq!(
        resume_body,
        serde_json::json!({
            "session_by_id": {
                "first": {
                    "session_id": STEP_FOUR_SESSION_KEY,
                    "floating_set": {"members": []},
                    "starting_tab_id": null,
                    "tabs": {},
                    "clients": {"client_by_id": {}},
                    "panes": {"pane_record_by_id": {}}
                }
            },
            "carried_pane_state_by_pane_id": {}
        })
    );
}

#[test]
fn step_four_removes_the_lifecycle_and_close_policy_of_each_pane_record() {
    let mut resume_body = serde_json::json!({
        "session_by_id": {
            "first": {
                "session_id": STEP_FOUR_SESSION_KEY,
                "floating_set": {"members": []},
                "tabs": {},
                "clients": {"client_by_id": {}},
                "panes": {"pane_record_by_id": {
                    "running": {
                        "pane_id": "running",
                        "spawn_spec": null,
                        "working_directory": "/home/user/project",
                        "close_policy": {"Graceful": {"timeout_duration": 3}},
                        "lifecycle": "Running"
                    },
                    "plain": {
                        "pane_id": "plain",
                        "spawn_spec": null,
                        "working_directory": null
                    }
                }}
            }
        },
        "carried_pane_state_by_pane_id": {}
    });

    migrate_resume_four_to_five(&mut resume_body).expect("step 4 converts the body");

    assert_eq!(
        resume_body["session_by_id"]["first"]["panes"],
        serde_json::json!({"pane_record_by_id": {
            "running": {
                "pane_id": "running",
                "spawn_spec": null,
                "working_directory": "/home/user/project"
            },
            "plain": {
                "pane_id": "plain",
                "spawn_spec": null,
                "working_directory": null
            }
        }})
    );
}

#[test]
fn step_four_names_the_missing_or_misshapen_field() {
    let invalid_session_id_detail = format!(
        "body.session_by_id.S.session_id: {}",
        serde_json::from_value::<SessionId>(Value::String("not-a-session-id".to_string()))
            .expect_err("the text is not a session id")
    );
    for (resume_body, expected_detail) in [
        (serde_json::json!({}), "body.session_by_id is missing"),
        (
            serde_json::json!({"session_by_id": 7}),
            "body.session_by_id must be an object",
        ),
        (
            serde_json::json!({"session_by_id": {"S": 7}}),
            "body.session_by_id.S must be an object",
        ),
        (
            serde_json::json!({"session_by_id": {"S": {"is_recovery_notice_visible": 7}}}),
            "body.session_by_id.S.is_recovery_notice_visible must be a boolean",
        ),
        (
            serde_json::json!({"session_by_id": {"S": {}}}),
            "body.session_by_id.S.tabs is missing",
        ),
        (
            serde_json::json!({"session_by_id": {"S": {"tabs": 7}}}),
            "session.tabs must be an object",
        ),
        (
            serde_json::json!({"session_by_id": {"S": {"tabs": {"T": 7}}}}),
            "session.tabs.T must be an object",
        ),
        (
            serde_json::json!({"session_by_id": {"S": {"tabs": {}, "clients": {"client_by_id": {}}}}}),
            "body.session_by_id.S.panes is missing",
        ),
        (
            serde_json::json!({"session_by_id": {"S": {
                "tabs": {},
                "clients": {"client_by_id": {}},
                "panes": 7
            }}}),
            "session.panes must be an object",
        ),
        (
            serde_json::json!({"session_by_id": {"S": {
                "tabs": {},
                "clients": {"client_by_id": {}},
                "panes": {}
            }}}),
            "session.panes.pane_record_by_id is missing",
        ),
        (
            serde_json::json!({"session_by_id": {"S": {
                "tabs": {},
                "clients": {"client_by_id": {}},
                "panes": {"pane_record_by_id": 7}
            }}}),
            "session.panes.pane_record_by_id must be an object",
        ),
        (
            serde_json::json!({"session_by_id": {"S": {
                "tabs": {},
                "clients": {"client_by_id": {}},
                "panes": {"pane_record_by_id": {"P": 7}}
            }}}),
            "session.panes.pane_record_by_id.P must be an object",
        ),
        (
            serde_json::json!({"session_by_id": {"S": {
                "tabs": {},
                "clients": {"client_by_id": {}},
                "panes": {"pane_record_by_id": {}}
            }}}),
            "body.session_by_id.S.session_id is missing",
        ),
        (
            serde_json::json!({"session_by_id": {"S": {
                "session_id": "not-a-session-id",
                "tabs": {},
                "clients": {"client_by_id": {}},
                "panes": {"pane_record_by_id": {}}
            }}}),
            invalid_session_id_detail.as_str(),
        ),
    ] {
        let mut resume_body = resume_body;
        match migrate_resume_four_to_five(&mut resume_body) {
            Err(StorageError::Corrupt { detail }) => assert_eq!(detail, expected_detail),
            unexpected_result => panic!("expected a corrupt body, got {unexpected_result:?}"),
        }
    }
}

#[test]
fn step_five_converts_every_session_client_queued_entry_and_saved_view_record_to_format_six() {
    let mut resume_body = serde_json::json!({
        "session_by_id": {
            "S": {
                "floating_set": {"members": [
                    {
                        "pane_id": "P1",
                        "desired_size": {"width": {"Percent": 60}, "height": {"Percent": 60}},
                        "solved_size": {"column_count": 48, "row_count": 13}
                    },
                    {
                        "pane_id": "P2",
                        "desired_size": {"width": {"Cells": 40}, "height": {"Cells": 10}},
                        "solved_size": {"column_count": 0, "row_count": 0}
                    }
                ]},
                "tabs": {"T": {
                    "tab_name": "code",
                    "layout": {"Pane": "P0"},
                    "solved_tab_size": {"column_count": 80, "row_count": 22}
                }},
                "clients": {"client_by_id": {
                    "C": {
                        "color_index": 0,
                        "origin": "Local",
                        "floating_pane_view_by_pane_id": {
                            "P1": {"position": {"Pinned": {"column": 10, "row": 3}}, "is_minimized": false},
                            "P2": {"position": "Default", "is_minimized": true}
                        },
                        "shown_floating_pane_ids": ["P1"],
                        "focused_floating_pane_id": "P1"
                    },
                    "R": {
                        "color_index": 1,
                        "origin": "Remote",
                        "floating_pane_view_by_pane_id": {},
                        "shown_floating_pane_ids": [],
                        "focused_floating_pane_id": null
                    }
                }},
                "panes": {"pane_record_by_id": {
                    "P0": {"pane_id": "P0", "spawn_spec": null, "working_directory": null}
                }},
                "notification_queue": {"queued_entries": [
                    {"severity": "Error", "text": "pane …a1b2 killed by signal 9."},
                    {"severity": "Warning", "text": "koshi.kdl: unknown key `tab-bar`"}
                ]}
            }
        },
        "carried_pane_state_by_pane_id": {},
        "saved_view_store": {
            "connection_token_hash_by_client_id": {"C": "first-hash"},
            "saved_view_records": [{
                "connection_token_hash": "second-hash",
                "expires_at": {"secs_since_epoch": 86500, "nanos_since_epoch": 0},
                "saved_view": {
                    "active_tab_id": "T",
                    "floating_pane_view_by_pane_id": {
                        "P2": {"position": {"Moved": {"column": 2, "row": 1}}, "is_minimized": false}
                    },
                    "shown_floating_pane_ids": ["P2"]
                }
            }]
        }
    });

    migrate_resume_five_to_six(&mut resume_body).expect("step 5 converts the body");

    let migrated_label = resume_body["saved_view_store"]["saved_view_records"][0]["saved_view"]
        .as_object_mut()
        .expect("the migrated saved view is an object")
        .remove("label")
        .expect("step 5 gives the saved view a label");
    let migrated_label = migrated_label.as_str().expect("the label is a string");
    let migrated_label_parts: Vec<&str> = migrated_label.split('-').collect();
    assert_eq!(
        (migrated_label_parts.len(), migrated_label_parts[0]),
        (3, "C"),
        "a generated C-<adjective>-<noun>, got {migrated_label}"
    );
    let migrated_client_id = resume_body["saved_view_store"]["saved_view_records"][0]["saved_view"]
        .as_object_mut()
        .expect("the migrated saved view is an object")
        .remove("client_id")
        .expect("step 5 gives the saved view a client id");
    let migrated_client_id: ClientId =
        serde_json::from_value(migrated_client_id).expect("the client id reads as a ClientId");
    assert_eq!(migrated_client_id.get_uuid().get_version_num(), 7);
    assert_eq!(
        resume_body,
        serde_json::json!({
            "session_by_id": {
                "S": {
                    "floating_set": {"floating_panes": [
                        {
                            "floating_pane_id": "P1",
                            "layout_area": {
                                "layout": {"Pane": "P1"},
                                "solved_size": {"column_count": 48, "row_count": 12}
                            },
                            "desired_size": {"width": {"Percent": 60}, "height": {"Percent": 60}},
                            "solved_size": {"column_count": 48, "row_count": 13}
                        },
                        {
                            "floating_pane_id": "P2",
                            "layout_area": {
                                "layout": {"Pane": "P2"},
                                "solved_size": {"column_count": 0, "row_count": 0}
                            },
                            "desired_size": {"width": {"Cells": 40}, "height": {"Cells": 10}},
                            "solved_size": {"column_count": 0, "row_count": 0}
                        }
                    ]},
                    "tabs": {"T": {
                        "tab_name": "code",
                        "layout_tree": {"Pane": "P0"}
                    }},
                    "clients": {"client_by_id": {
                        "C": {
                            "color_index": 0,
                            "origin": {"Local": {"is_same_user": false}},
                            "floating_pane_view_by_floating_pane_id": {
                                "P1": {
                                    "position": {"Pinned": {"column": 10, "row": 3}},
                                    "is_minimized": false,
                                    "focus_history": ["P1"],
                                    "zoomed_pane_id": null
                                },
                                "P2": {
                                    "position": "Default",
                                    "is_minimized": true,
                                    "focus_history": ["P2"],
                                    "zoomed_pane_id": null
                                }
                            },
                            "shown_floating_pane_ids": ["P1"],
                            "focused_floating_pane_id": "P1",
                            "unannounced_arrival": null
                        },
                        "R": {
                            "color_index": 1,
                            "origin": {"Remote": {"has_whole_machine_grant": false}},
                            "floating_pane_view_by_floating_pane_id": {},
                            "shown_floating_pane_ids": [],
                            "focused_floating_pane_id": null,
                            "unannounced_arrival": null
                        }
                    }},
                    "panes": {"pane_record_by_id": {
                        "P0": {
                            "pane_id": "P0",
                            "spawn_spec": null,
                            "working_directory": null,
                            "attention": null,
                            "program_status_records": [],
                            "notified_attention_kinds": []
                        }
                    }},
                    "notification_queue": {"queued_entries": [
                        {
                            "severity": "Error",
                            "text": "pane …a1b2 killed by signal 9.",
                            "subject": null
                        },
                        {
                            "severity": "Warning",
                            "text": "koshi.kdl: unknown key `tab-bar`",
                            "subject": null
                        }
                    ]}
                }
            },
            "carried_pane_state_by_pane_id": {},
            "saved_view_store": {
                "connection_token_hash_by_client_id": {"C": "first-hash"},
                "presented_token_hash_by_client_id": {},
                "saved_view_records": [{
                    "connection_token_hashes": ["second-hash"],
                    "expires_at": {"secs_since_epoch": 86500, "nanos_since_epoch": 0},
                    "saved_view": {
                        "color_index": 0,
                        "unannounced_arrival": null,
                        "active_tab_id": "T",
                        "floating_pane_view_by_floating_pane_id": {
                            "P2": {
                                "position": {"Moved": {"column": 2, "row": 1}},
                                "is_minimized": false,
                                "focus_history": ["P2"],
                                "zoomed_pane_id": null
                            }
                        },
                        "shown_floating_pane_ids": ["P2"]
                    }
                }]
            }
        })
    );
}

#[test]
fn step_five_moves_each_client_after_the_first_holder_of_an_index_to_the_lowest_free_index() {
    let build_client_record = |color_index: u64| serde_json::json!({"color_index": color_index, "origin": "Remote", "floating_pane_view_by_pane_id": {}});
    let mut resume_body = serde_json::json!({"session_by_id": {
        "S": {
            "floating_set": {"members": []},
            "tabs": {},
            "clients": {"client_by_id": {
                "A": build_client_record(0),
                "B": build_client_record(0),
                "C": build_client_record(1),
                "D": build_client_record(0),
                "E": build_client_record(5)
            }},
            "panes": {"pane_record_by_id": {}},
            "notification_queue": {"queued_entries": []}
        },
        "T": {
            "floating_set": {"members": []},
            "tabs": {},
            "clients": {"client_by_id": {"F": build_client_record(0)}},
            "panes": {"pane_record_by_id": {}},
            "notification_queue": {"queued_entries": []}
        }
    }});

    migrate_resume_five_to_six(&mut resume_body).expect("step 5 converts the body");

    let read_color_index = |session_key: &str, client_key: &str| {
        resume_body["session_by_id"][session_key]["clients"]["client_by_id"][client_key]
            ["color_index"]
            .clone()
    };
    for (client_key, expected_color_index) in [("A", 0), ("B", 2), ("C", 1), ("D", 3), ("E", 5)] {
        assert_eq!(
            read_color_index("S", client_key),
            serde_json::json!(expected_color_index),
            "client {client_key}"
        );
    }
    assert_eq!(
        read_color_index("T", "F"),
        serde_json::json!(0),
        "another session's index 0 is its own"
    );
}

/// A format-5 session holding `session_fields`, with an empty floating set,
/// no tab, no client and no pane record wherever `session_fields` names none
/// of them.
fn build_step_five_session(session_fields: Value) -> Value {
    let mut session = serde_json::json!({
        "floating_set": {"members": []},
        "tabs": {},
        "clients": {"client_by_id": {}},
        "panes": {"pane_record_by_id": {}}
    });
    let Value::Object(session_fields) = session_fields else {
        panic!("the session fields are an object");
    };
    for (field_name, field_value) in session_fields {
        session[field_name] = field_value;
    }
    serde_json::json!({"session_by_id": {"S": session}})
}

#[test]
fn step_five_names_the_missing_or_misshapen_field() {
    let invalid_solved_size_detail = format!(
        "body.session_by_id.S.floating_set.members[0].solved_size: {}",
        Size::deserialize(&serde_json::json!("large")).expect_err("the text is not a size")
    );
    let build_member = |solved_size: Value| {
        serde_json::json!({"floating_set": {"members": [{
            "pane_id": "P",
            "desired_size": {"width": {"Cells": 40}, "height": {"Cells": 10}},
            "solved_size": solved_size
        }]}})
    };
    let build_saved_view_body = |saved_view_store: Value| serde_json::json!({"session_by_id": {}, "saved_view_store": saved_view_store});
    for (resume_body, expected_detail) in [
        (serde_json::json!(7), "body must be an object"),
        (serde_json::json!({}), "body.session_by_id is missing"),
        (
            serde_json::json!({"session_by_id": {"S": 7}}),
            "body.session_by_id.S must be an object",
        ),
        (
            serde_json::json!({"session_by_id": {"S": {}}}),
            "body.session_by_id.S.floating_set is missing",
        ),
        (
            build_step_five_session(serde_json::json!({"floating_set": 7})),
            "body.session_by_id.S.floating_set must be an object",
        ),
        (
            build_step_five_session(serde_json::json!({"floating_set": {}})),
            "body.session_by_id.S.floating_set.members is missing",
        ),
        (
            build_step_five_session(serde_json::json!({"floating_set": {"members": 7}})),
            "body.session_by_id.S.floating_set.members must be an array",
        ),
        (
            build_step_five_session(serde_json::json!({"floating_set": {"members": [7]}})),
            "body.session_by_id.S.floating_set.members[0] must be an object",
        ),
        (
            build_step_five_session(serde_json::json!({"floating_set": {"members": [{}]}})),
            "body.session_by_id.S.floating_set.members[0].pane_id is missing",
        ),
        (
            build_step_five_session(serde_json::json!({"floating_set": {"members": [
                {"pane_id": "P"}
            ]}})),
            "body.session_by_id.S.floating_set.members[0].desired_size is missing",
        ),
        (
            build_step_five_session(serde_json::json!({"floating_set": {"members": [
                {"pane_id": "P", "desired_size": {}}
            ]}})),
            "body.session_by_id.S.floating_set.members[0].solved_size is missing",
        ),
        (
            build_step_five_session(build_member(serde_json::json!("large"))),
            invalid_solved_size_detail.as_str(),
        ),
        (
            serde_json::json!({"session_by_id": {"S": {"floating_set": {"members": []}}}}),
            "body.session_by_id.S.tabs is missing",
        ),
        (
            build_step_five_session(serde_json::json!({"tabs": {"T": 7}})),
            "body.session_by_id.S.tabs.T must be an object",
        ),
        (
            build_step_five_session(serde_json::json!({"tabs": {"T": {}}})),
            "body.session_by_id.S.tabs.T.layout is missing",
        ),
        (
            build_step_five_session(serde_json::json!({"tabs": {"T": {"layout": {"Pane": "P"}}}})),
            "body.session_by_id.S.tabs.T.solved_tab_size is missing",
        ),
        (
            serde_json::json!({"session_by_id": {"S": {
                "floating_set": {"members": []},
                "tabs": {}
            }}}),
            "body.session_by_id.S.clients is missing",
        ),
        (
            build_step_five_session(serde_json::json!({"clients": {}})),
            "body.session_by_id.S.clients.client_by_id is missing",
        ),
        (
            build_step_five_session(serde_json::json!({"clients": {"client_by_id": {"C": 7}}})),
            "body.session_by_id.S.clients.client_by_id.C must be an object",
        ),
        (
            build_step_five_session(serde_json::json!({"clients": {"client_by_id": {"C": {}}}})),
            "body.session_by_id.S.clients.client_by_id.C.floating_pane_view_by_pane_id is missing",
        ),
        (
            build_step_five_session(serde_json::json!({"clients": {"client_by_id": {"C": {
                "floating_pane_view_by_pane_id": 7
            }}}})),
            "body.session_by_id.S.clients.client_by_id.C.floating_pane_view_by_pane_id must be \
             an object",
        ),
        (
            build_step_five_session(serde_json::json!({"clients": {"client_by_id": {"C": {
                "floating_pane_view_by_pane_id": {"P": 7}
            }}}})),
            "body.session_by_id.S.clients.client_by_id.C.floating_pane_view_by_pane_id.P must \
             be an object",
        ),
        (
            build_step_five_session(serde_json::json!({"clients": {"client_by_id": {"C": {
                "floating_pane_view_by_pane_id": {}
            }}}})),
            "body.session_by_id.S.clients.client_by_id.C.origin is missing",
        ),
        (
            build_step_five_session(serde_json::json!({"clients": {"client_by_id": {"C": {
                "origin": "Elsewhere",
                "floating_pane_view_by_pane_id": {}
            }}}})),
            "body.session_by_id.S.clients.client_by_id.C.origin must be \"Local\" or \"Remote\"",
        ),
        (
            build_step_five_session(serde_json::json!({"clients": {"client_by_id": {"C": {
                "origin": {"Local": {"is_same_user": true}},
                "floating_pane_view_by_pane_id": {}
            }}}})),
            "body.session_by_id.S.clients.client_by_id.C.origin must be \"Local\" or \"Remote\"",
        ),
        (
            build_step_five_session(serde_json::json!({"clients": {"client_by_id": {"C": {
                "origin": "Local",
                "floating_pane_view_by_pane_id": {}
            }}}})),
            "body.session_by_id.S.clients.client_by_id.C.color_index is missing",
        ),
        (
            build_step_five_session(serde_json::json!({"clients": {"client_by_id": {"C": {
                "color_index": "two",
                "origin": "Local",
                "floating_pane_view_by_pane_id": {}
            }}}})),
            "body.session_by_id.S.clients.client_by_id.C.color_index must be a whole number",
        ),
        (
            serde_json::json!({"session_by_id": {"S": {
                "floating_set": {"members": []},
                "tabs": {},
                "clients": {"client_by_id": {}}
            }}}),
            "body.session_by_id.S.panes is missing",
        ),
        (
            build_step_five_session(serde_json::json!({"panes": 7})),
            "body.session_by_id.S.panes must be an object",
        ),
        (
            build_step_five_session(serde_json::json!({"panes": {}})),
            "body.session_by_id.S.panes.pane_record_by_id is missing",
        ),
        (
            build_step_five_session(serde_json::json!({"panes": {"pane_record_by_id": 7}})),
            "body.session_by_id.S.panes.pane_record_by_id must be an object",
        ),
        (
            build_step_five_session(serde_json::json!({"panes": {"pane_record_by_id": {"P": 7}}})),
            "body.session_by_id.S.panes.pane_record_by_id.P must be an object",
        ),
        (
            build_step_five_session(serde_json::json!({})),
            "body.session_by_id.S.notification_queue is missing",
        ),
        (
            build_step_five_session(serde_json::json!({"notification_queue": 7})),
            "body.session_by_id.S.notification_queue must be an object",
        ),
        (
            build_step_five_session(serde_json::json!({"notification_queue": {}})),
            "body.session_by_id.S.notification_queue.queued_entries is missing",
        ),
        (
            build_step_five_session(serde_json::json!({"notification_queue": {
                "queued_entries": 7
            }})),
            "body.session_by_id.S.notification_queue.queued_entries must be an array",
        ),
        (
            build_step_five_session(serde_json::json!({"notification_queue": {
                "queued_entries": [7]
            }})),
            "body.session_by_id.S.notification_queue.queued_entries[0] must be an object",
        ),
        (
            build_saved_view_body(serde_json::json!(7)),
            "body.saved_view_store must be an object",
        ),
        (
            build_saved_view_body(serde_json::json!({})),
            "body.saved_view_store.saved_view_records is missing",
        ),
        (
            build_saved_view_body(serde_json::json!({"saved_view_records": 7})),
            "body.saved_view_store.saved_view_records must be an array",
        ),
        (
            build_saved_view_body(serde_json::json!({"saved_view_records": [7]})),
            "body.saved_view_store.saved_view_records[0] must be an object",
        ),
        (
            build_saved_view_body(serde_json::json!({"saved_view_records": [{}]})),
            "body.saved_view_store.saved_view_records[0].connection_token_hash is missing",
        ),
        (
            build_saved_view_body(serde_json::json!({"saved_view_records": [{
                "connection_token_hash": "hash"
            }]})),
            "body.saved_view_store.saved_view_records[0].saved_view is missing",
        ),
        (
            build_saved_view_body(serde_json::json!({"saved_view_records": [{
                "connection_token_hash": "hash",
                "saved_view": {}
            }]})),
            "body.saved_view_store.saved_view_records[0].saved_view.floating_pane_view_by_pane_id \
             is missing",
        ),
    ] {
        let mut resume_body = resume_body;
        match migrate_resume_five_to_six(&mut resume_body) {
            Err(StorageError::Corrupt { detail }) => assert_eq!(detail, expected_detail),
            unexpected_result => panic!("expected a corrupt body, got {unexpected_result:?}"),
        }
    }
}

#[test]
fn rename_cell_resize_offset_keys_renames_every_split_weight_and_no_environment_variable() {
    let mut session_json = serde_json::json!({
        "tabs": {
            "tab": {
                "layout_tree": {
                    "Split": {
                        "direction": "Horizontal",
                        "children": [
                            {"Pane": "a"},
                            {"Split": {
                                "direction": "Vertical",
                                "children": [{"Pane": "b"}, {"Pane": "c"}],
                                "weights": [{"resize_delta": -3}],
                                "active_child_index": 0,
                            }},
                        ],
                        "weights": [
                            {"resize_delta": 5, "preferred_cell_count": 20},
                            {"resize_offset_parts_per_million": 0},
                        ],
                        "active_child_index": 0,
                    }
                }
            }
        },
        "floating_set": {
            "floating_panes": [{
                "layout_area": {
                    "layout": {"Split": {
                        "direction": "Horizontal",
                        "children": [{"Pane": "d"}, {"Pane": "e"}],
                        "weights": [{"resize_delta": 7}],
                        "active_child_index": 0,
                    }}
                }
            }]
        },
        "panes": {
            "pane_record_by_id": {
                "a": {"spawn_spec": {"environment_variables": {"resize_delta": "kept"}}}
            }
        }
    });

    assert!(rename_cell_resize_offset_keys(&mut session_json));
    assert_eq!(
        session_json["tabs"]["tab"]["layout_tree"]["Split"]["weights"],
        serde_json::json!([
            {"resize_offset_parts_per_million": 5, "preferred_cell_count": 20},
            {"resize_offset_parts_per_million": 0}
        ])
    );
    assert_eq!(
        session_json["tabs"]["tab"]["layout_tree"]["Split"]["children"][1]["Split"]["weights"],
        serde_json::json!([{"resize_offset_parts_per_million": -3}])
    );
    assert_eq!(
        session_json["floating_set"]["floating_panes"][0]["layout_area"]["layout"]["Split"]
            ["weights"],
        serde_json::json!([{"resize_offset_parts_per_million": 7}])
    );
    assert_eq!(
        session_json["panes"]["pane_record_by_id"]["a"]["spawn_spec"]["environment_variables"],
        serde_json::json!({"resize_delta": "kept"})
    );
}

#[test]
fn rename_cell_resize_offset_keys_reports_no_change_without_the_old_key() {
    let mut session_json = serde_json::json!({
        "tabs": {
            "tab": {
                "layout_tree": {
                    "Split": {
                        "direction": "Horizontal",
                        "children": [{"Pane": "a"}, {"Pane": "b"}],
                        "weights": [{"resize_offset_parts_per_million": 5}],
                        "active_child_index": 0,
                    }
                }
            }
        },
        "panes": {
            "pane_record_by_id": {
                "a": {"spawn_spec": {"environment_variables": {"resize_delta": "kept"}}}
            }
        }
    });

    assert!(!rename_cell_resize_offset_keys(&mut session_json));
}

/// Remove every hyperlink field from `json_value`: the link table of a pane
/// state and the link id of a cell style. A build without hyperlinks writes
/// neither.
fn remove_hyperlink_fields(json_value: &mut Value) {
    match json_value {
        Value::Object(fields) => {
            fields.remove("hyperlink_table");
            fields.remove("hyperlink_id");
            for field_value in fields.values_mut() {
                remove_hyperlink_fields(field_value);
            }
        }
        Value::Array(items) => {
            for item in items {
                remove_hyperlink_fields(item);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

#[test]
fn a_format_six_pane_state_gains_an_empty_hyperlink_table_and_keeps_its_text() {
    // A format 6 pane state is the state a build without hyperlinks wrote: the
    // same screen, no link on any cell, and no link table.
    let mut terminal_engine = koshi_terminal::engine::TerminalEngine::from_pty_size(PtySize {
        column_count: 80,
        row_count: 2,
    });
    let device_query_replies = terminal_engine.process_pty_output(b"notes.md");
    assert_eq!(device_query_replies, Vec::<u8>::new());
    let carried_pane_state = CarriedPaneState {
        terminal_state: terminal_engine.into_terminal_state(),
        undecoded_bytes: Vec::new(),
        graphics_events: Vec::new(),
        graphics_transport: None,
        synchronized_output: None,
    };
    let mut pane_state_json =
        serde_json::to_value(&carried_pane_state).expect("the pane state encodes");
    remove_hyperlink_fields(&mut pane_state_json);
    let pane_state_text = pane_state_json.to_string();
    assert!(!pane_state_text.contains("hyperlink"));

    let migrated_pane_state_bytes =
        add_missing_terminal_state_fields_to_pane_state(&pane_state_text, "P1")
            .expect("a format 6 pane state migrates");
    let restored_carried_pane_state: CarriedPaneState =
        serde_json::from_slice(&migrated_pane_state_bytes).expect("the migrated pane state reads");
    let restored_terminal_state = &restored_carried_pane_state.terminal_state;

    // The table the migration added is empty, and no cell names a link.
    let row_snapshots: Vec<Arc<koshi_terminal::grid::row_snapshot::RowSnapshot>> =
        restored_terminal_state
            .get_active_grid()
            .list_row_snapshots()
            .collect();
    assert_eq!(
        restored_terminal_state.list_hyperlink_entries_for_rows(&row_snapshots),
        Vec::new()
    );
    for row_cells in restored_terminal_state.get_active_grid().list_row_cells() {
        for cell in row_cells {
            assert_eq!(cell.get_style().get_hyperlink_id(), None);
        }
    }
    // The text survives.
    assert_eq!(
        (0..8u16)
            .map(|column_index| {
                restored_terminal_state
                    .get_active_grid()
                    .get_cell(0, column_index)
                    .map_or(' ', Cell::get_character)
            })
            .collect::<String>(),
        "notes.md"
    );
}

/// Remove the three XTGETTCAP request fields from a terminal state. A build
/// without the carried request writes none.
fn remove_xtgettcap_request_fields(json_value: &mut Value) {
    match json_value {
        Value::Object(fields) => {
            fields.remove("is_xtgettcap_request_open");
            fields.remove("xtgettcap_request_bytes");
            fields.remove("is_xtgettcap_request_overflowed");
            for field_value in fields.values_mut() {
                remove_xtgettcap_request_fields(field_value);
            }
        }
        Value::Array(items) => {
            for item in items {
                remove_xtgettcap_request_fields(item);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

#[test]
fn a_format_six_pane_state_gains_a_closed_xtgettcap_request() {
    let mut terminal_engine = koshi_terminal::engine::TerminalEngine::from_pty_size(PtySize {
        column_count: 80,
        row_count: 2,
    });
    let _ = terminal_engine.process_pty_output(b"notes.md");
    let carried_pane_state = CarriedPaneState {
        terminal_state: terminal_engine.into_terminal_state(),
        undecoded_bytes: Vec::new(),
        graphics_events: Vec::new(),
        graphics_transport: None,
        synchronized_output: None,
    };
    let mut pane_state_json =
        serde_json::to_value(&carried_pane_state).expect("the pane state encodes");
    remove_xtgettcap_request_fields(&mut pane_state_json);
    let pane_state_text = pane_state_json.to_string();
    assert!(!pane_state_text.contains("xtgettcap"));

    let migrated_pane_state_bytes =
        add_missing_terminal_state_fields_to_pane_state(&pane_state_text, "P1")
            .expect("a format 6 pane state migrates");
    let restored_carried_pane_state: CarriedPaneState =
        serde_json::from_slice(&migrated_pane_state_bytes).expect("the migrated pane state reads");
    let restored_state_json = serde_json::to_value(&restored_carried_pane_state.terminal_state)
        .expect("the restored terminal state encodes");

    assert_eq!(restored_state_json["is_xtgettcap_request_open"], false);
    assert_eq!(
        restored_state_json["xtgettcap_request_bytes"],
        serde_json::json!([])
    );
    assert_eq!(
        restored_state_json["is_xtgettcap_request_overflowed"],
        false
    );
}
