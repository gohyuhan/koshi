//! Tests for the discovery serde forms: the timestamp epoch pair and lossy
//! path serialization.

use std::time::Duration;

use serde_json::json;
use uuid::Uuid;

use super::*;

/// The fixed UUID every fake id uses.
fn build_fixed_uuid() -> Uuid {
    Uuid::parse_str("00000000-0000-0000-0000-000000000001").expect("literal UUID parses")
}

/// A session created at `created_at`, with fixed everything else.
fn build_session_discovery(created_at: SystemTime) -> SessionDiscovery {
    SessionDiscovery {
        session_id: SessionId::from_uuid(build_fixed_uuid()),
        session_name: "quiet-lake".to_string(),
        created_at,
        attached_client_ids: Vec::new(),
        pane_count: 0,
        started_by: None,
    }
}

/// A pane whose working directory is `working_directory`, with fixed everything else.
fn build_pane_discovery(working_directory: Option<PathBuf>) -> PaneDiscovery {
    PaneDiscovery {
        pane_id: PaneId::from_uuid(build_fixed_uuid()),
        layout_area_id: LayoutAreaId::Tab(TabId::from_uuid(build_fixed_uuid())),
        session_id: SessionId::from_uuid(build_fixed_uuid()),
        pane_name: None,
        pane_folder: None,
        working_directory,
        command_argv: None,
        lifecycle: PaneLifecycle::Running,
        focused_by_client_ids: Vec::new(),
        attention: None,
        program_status: None,
    }
}

/// A path containing bytes that are not valid UTF-8; its lossy form is
/// `/tmp/f\u{FFFD}oo` on every platform.
fn build_non_utf8_path() -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        PathBuf::from(std::ffi::OsString::from_vec(b"/tmp/f\x80oo".to_vec()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        // `/tmp/f` + an unpaired surrogate (invalid UTF-16) + `oo`.
        PathBuf::from(std::ffi::OsString::from_wide(&[
            0x2F, 0x74, 0x6D, 0x70, 0x2F, 0x66, 0xD800, 0x6F, 0x6F,
        ]))
    }
}

#[test]
fn time_serializes_as_its_flat_epoch_pair() {
    // 500 ns is a multiple of 100 ns — the resolution of a Windows `SystemTime`
    // (a `FILETIME`) — so the value survives on every platform.
    let session_discovery =
        build_session_discovery(SystemTime::UNIX_EPOCH + Duration::new(1234, 500));

    let session_discovery_json = serde_json::to_value(&session_discovery).expect("serializes");

    assert_eq!(
        session_discovery_json["created_at"],
        json!({"secs_since_epoch": 1234, "nanos_since_epoch": 500})
    );
}

#[test]
fn times_round_trip_through_json() {
    let session_discovery =
        build_session_discovery(SystemTime::UNIX_EPOCH + Duration::new(1234, 500));

    let session_discovery_json = serde_json::to_value(&session_discovery).expect("serializes");
    let decoded_session_discovery: SessionDiscovery =
        serde_json::from_value(session_discovery_json).expect("deserializes");

    assert_eq!(decoded_session_discovery, session_discovery);
}

#[test]
fn non_utf8_working_directory_serializes_as_its_lossy_string() {
    let pane_discovery = build_pane_discovery(Some(build_non_utf8_path()));

    let pane_discovery_json = serde_json::to_value(&pane_discovery).expect("serializes");

    assert_eq!(
        pane_discovery_json["working_directory"],
        json!("/tmp/f\u{FFFD}oo")
    );
}

#[test]
fn absent_working_directory_serializes_as_null() {
    let pane_discovery = build_pane_discovery(None);

    let pane_discovery_json = serde_json::to_value(&pane_discovery).expect("serializes");

    assert_eq!(
        pane_discovery_json["working_directory"],
        serde_json::Value::Null
    );
}

#[test]
fn valid_utf8_working_directory_serializes_as_its_plain_string() {
    let pane_discovery = build_pane_discovery(Some(PathBuf::from("/home/user/project")));

    let pane_discovery_json = serde_json::to_value(&pane_discovery).expect("serializes");

    assert_eq!(
        pane_discovery_json["working_directory"],
        json!("/home/user/project")
    );
}

#[test]
fn pane_lifecycle_serializes_and_decodes_as_its_variant_name() {
    assert_eq!(
        serde_json::to_value(PaneLifecycle::Running).expect("serializes"),
        json!("Running")
    );
    assert_eq!(
        serde_json::from_value::<PaneLifecycle>(json!("Running")).expect("deserializes"),
        PaneLifecycle::Running
    );
}

/// A client row whose origin is `client_origin`, with fixed everything else.
fn build_client_discovery(client_origin: ClientOrigin) -> ClientDiscovery {
    ClientDiscovery {
        client_id: ClientId::from_uuid(build_fixed_uuid()),
        label: "C-swift-otter".to_string(),
        color_index: 3,
        session_id: SessionId::from_uuid(build_fixed_uuid()),
        attached_at: SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        viewport_size: Size {
            column_count: 80,
            row_count: 24,
        },
        active_tab_id: TabId::from_uuid(build_fixed_uuid()),
        focused_pane_id: None,
        lock_mode: LockMode::Normal,
        origin: client_origin,
        pane_area: None,
        terminal_focus: TerminalFocus::Unreported,
    }
}

#[test]
fn a_client_row_carrying_no_label_color_index_origin_or_terminal_focus_is_refused() {
    for required_field_name in ["label", "color_index", "origin", "terminal_focus"] {
        let mut client_discovery_json =
            serde_json::to_value(build_client_discovery(ClientOrigin::Local {
                is_same_user: true,
            }))
            .expect("serialize");
        client_discovery_json
            .as_object_mut()
            .expect("a client row is a JSON object")
            .remove(required_field_name)
            .expect("the row carries the field to remove");

        let decode_error = serde_json::from_value::<ClientDiscovery>(client_discovery_json)
            .expect_err("a row missing a required field is refused");

        assert_eq!(
            decode_error.to_string(),
            format!("missing field `{required_field_name}`")
        );
    }
}

#[test]
fn client_discovery_json_without_pane_area_decodes_as_none() {
    let client_discovery = ClientDiscovery {
        pane_area: Some(PaneArea::Reported(Size {
            column_count: 80,
            row_count: 22,
        })),
        ..build_client_discovery(ClientOrigin::Local { is_same_user: true })
    };
    let mut client_discovery_json = serde_json::to_value(&client_discovery).expect("serialize");
    client_discovery_json
        .as_object_mut()
        .expect("a client row is a JSON object")
        .remove("pane_area")
        .expect("the row carries a `pane_area` field to remove");

    let decoded_client_discovery: ClientDiscovery =
        serde_json::from_value(client_discovery_json).expect("deserialize");

    assert_eq!(
        decoded_client_discovery,
        build_client_discovery(ClientOrigin::Local { is_same_user: true })
    );
}

#[test]
fn a_client_row_stating_its_origin_keeps_that_answer() {
    for client_origin in [
        ClientOrigin::Local { is_same_user: true },
        ClientOrigin::Local {
            is_same_user: false,
        },
        ClientOrigin::Remote {
            has_whole_machine_grant: false,
        },
    ] {
        let client_discovery_json =
            serde_json::to_value(build_client_discovery(client_origin)).expect("serialize");
        let decoded_client_discovery: ClientDiscovery =
            serde_json::from_value(client_discovery_json).expect("deserialize");
        assert_eq!(
            decoded_client_discovery.origin, client_origin,
            "{client_origin:?}"
        );
    }
}

#[test]
fn a_non_utf8_working_directory_decodes_as_its_lossy_path() {
    let pane_discovery_json =
        serde_json::to_value(build_pane_discovery(Some(build_non_utf8_path())))
            .expect("serializes");

    let decoded_pane_discovery: PaneDiscovery =
        serde_json::from_value(pane_discovery_json).expect("deserializes");

    assert_eq!(
        decoded_pane_discovery.working_directory,
        Some(PathBuf::from("/tmp/f\u{FFFD}oo"))
    );
}

#[test]
fn pane_discovery_round_trips_with_every_optional_field_set() {
    let pane_discovery = PaneDiscovery {
        pane_name: Some("vim".to_string()),
        pane_folder: None,
        command_argv: Some(vec!["htop".to_string(), "-d".to_string()]),
        lifecycle: PaneLifecycle::Running,
        focused_by_client_ids: vec![ClientId::from_uuid(build_fixed_uuid())],
        ..build_pane_discovery(Some(PathBuf::from("/home/user/project")))
    };

    let pane_discovery_json = serde_json::to_string(&pane_discovery).expect("serializes");
    let decoded_pane_discovery: PaneDiscovery =
        serde_json::from_str(&pane_discovery_json).expect("deserializes");

    assert_eq!(decoded_pane_discovery, pane_discovery);
}

#[test]
fn a_floating_pane_row_names_its_floating_pane_and_round_trips() {
    let floating_pane_id: crate::ids::FloatingPaneId =
        serde_json::from_value(json!(build_fixed_uuid())).expect("a bare uuid deserializes");
    let floating_pane_discovery = PaneDiscovery {
        layout_area_id: LayoutAreaId::FloatingPane(floating_pane_id),
        ..build_pane_discovery(None)
    };

    let pane_discovery_json = serde_json::to_value(&floating_pane_discovery).expect("serializes");
    let decoded_pane_discovery: PaneDiscovery =
        serde_json::from_value(pane_discovery_json.clone()).expect("deserializes");

    assert_eq!(
        pane_discovery_json["layout_area_id"],
        json!({"FloatingPane": "00000000-0000-0000-0000-000000000001"})
    );
    assert_eq!(decoded_pane_discovery, floating_pane_discovery);
}

#[test]
fn tab_discovery_round_trips_through_json() {
    let tab_discovery = TabDiscovery {
        tab_id: TabId::from_uuid(build_fixed_uuid()),
        session_id: SessionId::from_uuid(build_fixed_uuid()),
        tab_name: "amber-fox".to_string(),
        tab_index: 2,
        active_pane_id: Some(PaneId::from_uuid(build_fixed_uuid())),
        pane_count: 3,
    };

    let tab_discovery_json = serde_json::to_string(&tab_discovery).expect("serializes");
    let decoded_tab_discovery: TabDiscovery =
        serde_json::from_str(&tab_discovery_json).expect("deserializes");

    assert_eq!(decoded_tab_discovery, tab_discovery);
}

#[test]
fn client_discovery_round_trips_with_every_optional_field_set() {
    let client_discovery = ClientDiscovery {
        focused_pane_id: Some(PaneId::from_uuid(build_fixed_uuid())),
        lock_mode: LockMode::Locked,
        pane_area: Some(PaneArea::Reported(Size {
            column_count: 80,
            row_count: 22,
        })),
        ..build_client_discovery(ClientOrigin::Remote {
            has_whole_machine_grant: false,
        })
    };

    let client_discovery_json = serde_json::to_string(&client_discovery).expect("serializes");
    let decoded_client_discovery: ClientDiscovery =
        serde_json::from_str(&client_discovery_json).expect("deserializes");

    assert_eq!(decoded_client_discovery, client_discovery);
}

#[test]
fn a_starving_pane_area_round_trips_through_json() {
    let client_discovery = ClientDiscovery {
        pane_area: Some(PaneArea::Starving),
        ..build_client_discovery(ClientOrigin::Local { is_same_user: true })
    };

    let client_discovery_json = serde_json::to_string(&client_discovery).expect("serializes");
    let decoded_client_discovery: ClientDiscovery =
        serde_json::from_str(&client_discovery_json).expect("deserializes");

    assert_eq!(decoded_client_discovery.pane_area, Some(PaneArea::Starving));
    assert_eq!(decoded_client_discovery, client_discovery);
}

#[test]
fn session_overview_round_trips_through_json() {
    let session_overview = SessionOverview {
        session: SessionDiscovery {
            attached_client_ids: vec![ClientId::from_uuid(build_fixed_uuid())],
            pane_count: 1,
            ..build_session_discovery(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000))
        },
        tabs: vec![TabDiscovery {
            tab_id: TabId::from_uuid(build_fixed_uuid()),
            session_id: SessionId::from_uuid(build_fixed_uuid()),
            tab_name: "amber-fox".to_string(),
            tab_index: 0,
            active_pane_id: None,
            pane_count: 1,
        }],
        panes: vec![build_pane_discovery(None)],
        clients: vec![build_client_discovery(ClientOrigin::Local {
            is_same_user: false,
        })],
        session_start: None,
    };

    let session_overview_json = serde_json::to_string(&session_overview).expect("serializes");
    let decoded_session_overview: SessionOverview =
        serde_json::from_str(&session_overview_json).expect("deserializes");

    assert_eq!(decoded_session_overview, session_overview);
}

#[test]
fn an_empty_session_overview_round_trips_through_json() {
    let session_overview = SessionOverview {
        session: build_session_discovery(SystemTime::UNIX_EPOCH),
        tabs: Vec::new(),
        panes: Vec::new(),
        clients: Vec::new(),
        session_start: None,
    };

    let session_overview_json = serde_json::to_string(&session_overview).expect("serializes");
    let decoded_session_overview: SessionOverview =
        serde_json::from_str(&session_overview_json).expect("deserializes");

    assert_eq!(decoded_session_overview, session_overview);
}

#[test]
fn an_unknown_pane_lifecycle_variant_is_rejected() {
    let pane_lifecycle_parse_error =
        serde_json::from_value::<PaneLifecycle>(json!("sleeping")).expect_err("rejects");

    assert_eq!(
        pane_lifecycle_parse_error.to_string(),
        "unknown variant `sleeping`, expected `Running`"
    );
}

#[test]
fn a_client_row_missing_its_id_is_rejected() {
    let mut client_discovery_json =
        serde_json::to_value(build_client_discovery(ClientOrigin::Remote {
            has_whole_machine_grant: false,
        }))
        .expect("serialize");
    client_discovery_json
        .as_object_mut()
        .expect("a client row is a JSON object")
        .remove("client_id")
        .expect("the row carries a `client_id` field to remove");

    let client_parse_error =
        serde_json::from_value::<ClientDiscovery>(client_discovery_json).expect_err("rejects");

    assert_eq!(client_parse_error.to_string(), "missing field `client_id`");
}

#[test]
fn a_pane_attention_encodes_its_reason_kind_and_raise_time_and_round_trips() {
    let pane_discovery = PaneDiscovery {
        attention: Some(PaneAttentionDiscovery {
            reason_kind: AttentionReasonKind::CommandFinished,
            raised_at: SystemTime::UNIX_EPOCH + Duration::new(1234, 500),
        }),
        ..build_pane_discovery(None)
    };

    let pane_discovery_json = serde_json::to_value(&pane_discovery).expect("serializes");

    assert_eq!(
        pane_discovery_json["attention"],
        json!({
            "reason_kind": "CommandFinished",
            "raised_at": {"secs_since_epoch": 1234, "nanos_since_epoch": 500}
        })
    );
    let decoded_pane_discovery: PaneDiscovery =
        serde_json::from_value(pane_discovery_json).expect("deserializes");
    assert_eq!(decoded_pane_discovery, pane_discovery);
}

#[test]
fn a_pane_with_a_null_attention_decodes_as_waiting_for_nobody() {
    let pane_discovery_json = serde_json::to_value(build_pane_discovery(None)).expect("serializes");
    assert_eq!(pane_discovery_json["attention"], serde_json::Value::Null);

    let decoded_pane_discovery: PaneDiscovery =
        serde_json::from_value(pane_discovery_json).expect("a null attention decodes");

    assert_eq!(decoded_pane_discovery.attention, None);
}

#[test]
fn a_pane_without_its_attention_field_is_refused() {
    let mut pane_discovery_json =
        serde_json::to_value(build_pane_discovery(None)).expect("serializes");
    pane_discovery_json
        .as_object_mut()
        .expect("a pane encodes as an object")
        .remove("attention")
        .expect("the attention field is present");

    let decode_error = serde_json::from_value::<PaneDiscovery>(pane_discovery_json)
        .expect_err("a pane without its attention field decoded instead of failing");

    assert_eq!(decode_error.to_string(), "missing field `attention`");
}
