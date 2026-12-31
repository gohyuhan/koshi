//! Tests for CLI output rendering — discovery, action and keymap
//! introspection, the `debug` dumps, and the `debug events` listing and its
//! `--since` window: exact JSON schema snapshots (the stable scripting surface)
//! and exact table/field renderings, all over fixed fake data.

use koshi_core::client::{ClientOrigin, TerminalFocus};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use koshi_config::layer::PartialKeybindingsConfig;
use koshi_config::types::{BoundAction, ModeName, SCHEMA_VERSION};
use koshi_core::action::{build_core_action_seeds, ActionReference, ActionScope, TargetKind};
use koshi_core::attention::AttentionReasonKind;
use koshi_core::discovery::{
    ClientDiscovery, PaneAttentionDiscovery, PaneDiscovery, PaneLifecycle,
    PaneProgramStatusDiscovery, SessionDiscovery, TabDiscovery,
};
use koshi_core::event::{Event, InputModeChanged, PaneCreated, PaneFocused, QuitCause, TabCreated};
use koshi_core::geometry::{
    AxisPercent, FloatingPaneDimension, FloatingPanePosition, FloatingPaneSize, PaneArea, Point,
    Rect, Size, SplitDirection,
};
use koshi_core::ids::{ClientId, FloatingPaneId, LayoutAreaId, PaneId, SessionId, TabId};
use koshi_core::key::{BindingModifierFlags, Key, KeyChord, KeySequence};
use koshi_core::lock::LockMode;
use koshi_core::program_status::{BlockedKind, ProgramStatusState};
use koshi_core::recent_event::{self, RecentEvent};
use koshi_ipc::layout::{
    ClientFocus, FloatingPaneClientView, FloatingPaneLayout, FloatingPaneVisibility, SessionLayout,
    SolvedPane, SolvedTab, TabLayout,
};
use koshi_layout::mode::LayoutMode;
use koshi_layout::size::{SizeConstraint, SizeWeight};
use koshi_layout::solver::StackHeader;
use koshi_layout::tree::{LayoutNode, SplitNode};
use koshi_observability::logging::recent_events::MAX_RECENT_EVENT_COUNT;
use uuid::Uuid;

use super::*;
use crate::cli::OutputFormat;
use crate::keymap::tests::build_partial_keybindings_config_with_binding;
use crate::keymap::{build_keymap_view_from_partial, KeymapValidationOutcome, KeymapView};
use koshi_link::discovery::PaneRowLayoutArea;
use koshi_test_support::fixtures::build_test_uuid_with_suffix;

/// The fixed UUID every fake id of the output tests uses:
/// `00000000-0000-0000-0000-000000000001`.
pub(crate) fn build_fixed_test_uuid() -> Uuid {
    Uuid::parse_str("00000000-0000-0000-0000-000000000001").expect("literal UUID parses")
}

/// A fixed timestamp: 1234 seconds after the Unix epoch.
fn build_fixed_test_time() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1234)
}

fn build_test_session_discovery() -> SessionDiscovery {
    SessionDiscovery {
        session_id: SessionId::from_uuid(build_fixed_test_uuid()),
        session_name: "quiet-lake".to_string(),
        created_at: build_fixed_test_time(),
        attached_client_ids: vec![ClientId::from_uuid(build_fixed_test_uuid())],
        pane_count: 3,
        started_by: None,
    }
}

fn build_test_tab_discovery() -> TabDiscovery {
    TabDiscovery {
        tab_id: TabId::from_uuid(build_fixed_test_uuid()),
        session_id: SessionId::from_uuid(build_fixed_test_uuid()),
        tab_name: "amber-fox".to_string(),
        tab_index: 1,
        active_pane_id: Some(PaneId::from_uuid(build_fixed_test_uuid())),
        pane_count: 2,
    }
}

fn build_test_pane_discovery() -> PaneDiscovery {
    PaneDiscovery {
        pane_id: PaneId::from_uuid(build_fixed_test_uuid()),
        layout_area_id: LayoutAreaId::Tab(TabId::from_uuid(build_fixed_test_uuid())),
        session_id: SessionId::from_uuid(build_fixed_test_uuid()),
        pane_name: Some("htop".to_string()),
        pane_folder: Some("~".to_string()),
        working_directory: Some(PathBuf::from("/home/user")),
        command_argv: Some(vec!["htop".to_string(), "--tree".to_string()]),
        lifecycle: PaneLifecycle::Running,
        focused_by_client_ids: vec![ClientId::from_uuid(build_fixed_test_uuid())],
        attention: None,
        program_status: None,
    }
}

fn build_test_session_row() -> SessionRow {
    SessionRow {
        session_id: SessionId::from_uuid(build_fixed_test_uuid()),
        session_name: "quiet-lake".to_string(),
        server_name_or_address: None,
        owner_user_id: None,
        started_by: None,
    }
}

fn build_test_tab_row() -> TabRow {
    TabRow {
        tab_id: TabId::from_uuid(build_fixed_test_uuid()),
        tab_name: "amber-fox".to_string(),
        session_id: SessionId::from_uuid(build_fixed_test_uuid()),
        session_name: "quiet-lake".to_string(),
    }
}

fn build_test_pane_row() -> PaneRow {
    PaneRow {
        pane_id: PaneId::from_uuid(build_fixed_test_uuid()),
        pane_name: Some("htop".to_string()),
        pane_folder: Some("~".to_string()),
        layout_area: PaneRowLayoutArea::Tab {
            tab_id: TabId::from_uuid(build_fixed_test_uuid()),
            tab_name: "amber-fox".to_string(),
        },
        session_id: SessionId::from_uuid(build_fixed_test_uuid()),
        session_name: "quiet-lake".to_string(),
        attention: None,
        program_status: None,
    }
}

/// The floating pane `floating-pane-00000000-0000-0000-0000-0000000000NN`, where
/// `NN` is `suffix_number` in two decimal digits.
fn build_test_floating_pane_id(suffix_number: u8) -> FloatingPaneId {
    serde_json::from_value(serde_json::json!(build_test_uuid_with_suffix(
        suffix_number
    )))
    .expect("a bare uuid deserializes")
}

fn build_test_client_row() -> ClientRow {
    ClientRow {
        client_id: ClientId::from_uuid(build_fixed_test_uuid()),
        label: "C-swift-otter".to_string(),
        color_index: 11,
        session_id: SessionId::from_uuid(build_fixed_test_uuid()),
        session_name: "quiet-lake".to_string(),
    }
}

fn build_test_client_discovery() -> ClientDiscovery {
    ClientDiscovery {
        client_id: ClientId::from_uuid(build_fixed_test_uuid()),
        label: "C-swift-otter".to_string(),
        color_index: 11,
        session_id: SessionId::from_uuid(build_fixed_test_uuid()),
        attached_at: build_fixed_test_time(),
        viewport_size: Size {
            column_count: 120,
            row_count: 40,
        },
        active_tab_id: TabId::from_uuid(build_fixed_test_uuid()),
        focused_pane_id: None,
        lock_mode: LockMode::Normal,
        origin: ClientOrigin::Local { is_same_user: true },
        pane_area: None,
        terminal_focus: TerminalFocus::Unreported,
    }
}

// --- JSON schema snapshots ---

#[test]
fn session_json_schema_is_stable() {
    let expected_text = r#"{
  "session_id": "session-00000000-0000-0000-0000-000000000001",
  "session_name": "quiet-lake",
  "created_at": "1970-01-01T00:20:34Z",
  "attached_client_ids": [
    "client-00000000-0000-0000-0000-000000000001"
  ],
  "pane_count": 3,
  "started_by": null
}
"#;
    assert_eq!(
        render_session(&build_test_session_discovery(), OutputFormat::Json),
        expected_text
    );
}

#[test]
fn session_list_json_is_an_array_of_id_name_server_and_owner() {
    let expected_text = r#"[
  {
    "session_id": "session-00000000-0000-0000-0000-000000000001",
    "session_name": "quiet-lake",
    "server_name_or_address": null,
    "owner_user_id": null,
    "started_by": null
  }
]
"#;
    assert_eq!(
        render_sessions(&[build_test_session_row()], OutputFormat::Json),
        expected_text
    );
}

#[test]
fn session_list_json_names_the_server_of_a_remote_row() {
    let mut remote_session_row = build_test_session_row();
    remote_session_row.server_name_or_address = Some("desk".to_string());
    let expected_text = r#"[
  {
    "session_id": "session-00000000-0000-0000-0000-000000000001",
    "session_name": "quiet-lake",
    "server_name_or_address": "desk",
    "owner_user_id": null,
    "started_by": null
  }
]
"#;
    assert_eq!(
        render_sessions(&[remote_session_row], OutputFormat::Json),
        expected_text
    );
}

#[test]
fn session_list_json_names_the_owner_of_another_users_session() {
    let mut foreign_session_row = build_test_session_row();
    foreign_session_row.owner_user_id = Some(1001);
    let expected_text = r#"[
  {
    "session_id": "session-00000000-0000-0000-0000-000000000001",
    "session_name": "quiet-lake",
    "server_name_or_address": null,
    "owner_user_id": 1001,
    "started_by": null
  }
]
"#;
    assert_eq!(
        render_sessions(&[foreign_session_row], OutputFormat::Json),
        expected_text
    );
}

#[test]
fn tab_list_json_carries_the_owning_session() {
    let expected_text = r#"[
  {
    "tab_id": "tab-00000000-0000-0000-0000-000000000001",
    "tab_name": "amber-fox",
    "session_id": "session-00000000-0000-0000-0000-000000000001",
    "session_name": "quiet-lake"
  }
]
"#;
    assert_eq!(
        render_tabs(&[build_test_tab_row()], OutputFormat::Json),
        expected_text
    );
}

#[test]
fn pane_list_json_carries_the_whole_id_chain() {
    let expected_text = r#"[
  {
    "pane_id": "pane-00000000-0000-0000-0000-000000000001",
    "pane_name": "htop",
    "pane_folder": "~",
    "tab_id": "tab-00000000-0000-0000-0000-000000000001",
    "tab_name": "amber-fox",
    "floating_pane_id": null,
    "session_id": "session-00000000-0000-0000-0000-000000000001",
    "session_name": "quiet-lake",
    "attention": null,
    "program_status": null
  }
]
"#;
    assert_eq!(
        render_panes(&[build_test_pane_row()], OutputFormat::Json),
        expected_text
    );
}

#[test]
fn an_untitled_pane_lists_a_null_name_in_json() {
    let untitled_pane_row = PaneRow {
        pane_name: None,
        ..build_test_pane_row()
    };
    assert_eq!(
        render_panes(&[untitled_pane_row], OutputFormat::Json),
        r#"[
  {
    "pane_id": "pane-00000000-0000-0000-0000-000000000001",
    "pane_name": null,
    "pane_folder": "~",
    "tab_id": "tab-00000000-0000-0000-0000-000000000001",
    "tab_name": "amber-fox",
    "floating_pane_id": null,
    "session_id": "session-00000000-0000-0000-0000-000000000001",
    "session_name": "quiet-lake",
    "attention": null,
    "program_status": null
  }
]
"#
    );
}

#[test]
fn client_list_json_carries_the_owning_session() {
    let expected_text = r#"[
  {
    "client_id": "client-00000000-0000-0000-0000-000000000001",
    "client_number": 12,
    "label": "C-swift-otter",
    "session_id": "session-00000000-0000-0000-0000-000000000001",
    "session_name": "quiet-lake"
  }
]
"#;
    assert_eq!(
        render_clients(&[build_test_client_row()], OutputFormat::Json),
        expected_text
    );
}

#[test]
fn tab_json_schema_is_stable() {
    let expected_text = r#"{
  "tab_id": "tab-00000000-0000-0000-0000-000000000001",
  "session_id": "session-00000000-0000-0000-0000-000000000001",
  "tab_name": "amber-fox",
  "tab_index": 1,
  "active_pane_id": "pane-00000000-0000-0000-0000-000000000001",
  "pane_count": 2
}
"#;
    assert_eq!(
        render_tab(&build_test_tab_discovery(), OutputFormat::Json),
        expected_text
    );
}

#[test]
fn pane_json_schema_is_stable() {
    let expected_text = r#"{
  "pane_id": "pane-00000000-0000-0000-0000-000000000001",
  "tab_id": "tab-00000000-0000-0000-0000-000000000001",
  "floating_pane_id": null,
  "session_id": "session-00000000-0000-0000-0000-000000000001",
  "pane_name": "htop",
  "pane_folder": "~",
  "working_directory": "/home/user",
  "command_argv": [
    "htop",
    "--tree"
  ],
  "lifecycle": "running",
  "focused_by_client_ids": [
    "client-00000000-0000-0000-0000-000000000001"
  ]
}
"#;
    assert_eq!(
        render_pane(&build_test_pane_discovery(), OutputFormat::Json),
        expected_text
    );
}

#[test]
fn a_non_utf8_working_directory_renders_lossily_in_json() {
    let mut pane_discovery = build_test_pane_discovery();
    pane_discovery.working_directory = Some(build_non_utf8_path());
    let expected_text = r#"{
  "pane_id": "pane-00000000-0000-0000-0000-000000000001",
  "tab_id": "tab-00000000-0000-0000-0000-000000000001",
  "floating_pane_id": null,
  "session_id": "session-00000000-0000-0000-0000-000000000001",
  "pane_name": "htop",
  "pane_folder": "~",
  "working_directory": "/tmp/f�oo",
  "command_argv": [
    "htop",
    "--tree"
  ],
  "lifecycle": "running",
  "focused_by_client_ids": [
    "client-00000000-0000-0000-0000-000000000001"
  ]
}
"#;
    assert_eq!(
        render_pane(&pane_discovery, OutputFormat::Json),
        expected_text
    );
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
fn client_json_schema_is_stable() {
    let expected_text = r#"{
  "client_id": "client-00000000-0000-0000-0000-000000000001",
  "client_number": 12,
  "label": "C-swift-otter",
  "session_id": "session-00000000-0000-0000-0000-000000000001",
  "attached_at": "1970-01-01T00:20:34Z",
  "viewport_size": {
    "column_count": 120,
    "row_count": 40
  },
  "active_tab_id": "tab-00000000-0000-0000-0000-000000000001",
  "focused_pane_id": null,
  "lock_mode": "normal",
  "origin": "local",
  "terminal_focus": "unreported",
  "pane_area": null
}
"#;
    assert_eq!(
        render_client(&build_test_client_discovery(), OutputFormat::Json),
        expected_text
    );
}

#[test]
fn a_reported_pane_area_json_is_the_size_object() {
    let reported_client_discovery = ClientDiscovery {
        pane_area: Some(PaneArea::Reported(Size {
            column_count: 100,
            row_count: 30,
        })),
        ..build_test_client_discovery()
    };

    assert_eq!(
        render_client(&reported_client_discovery, OutputFormat::Json),
        r#"{
  "client_id": "client-00000000-0000-0000-0000-000000000001",
  "client_number": 12,
  "label": "C-swift-otter",
  "session_id": "session-00000000-0000-0000-0000-000000000001",
  "attached_at": "1970-01-01T00:20:34Z",
  "viewport_size": {
    "column_count": 120,
    "row_count": 40
  },
  "active_tab_id": "tab-00000000-0000-0000-0000-000000000001",
  "focused_pane_id": null,
  "lock_mode": "normal",
  "origin": "local",
  "terminal_focus": "unreported",
  "pane_area": {
    "column_count": 100,
    "row_count": 30
  }
}
"#
    );
}

#[test]
fn a_starving_pane_area_json_is_the_word_starving() {
    let starving_client_discovery = ClientDiscovery {
        pane_area: Some(PaneArea::Starving),
        ..build_test_client_discovery()
    };
    let parsed_json: serde_json::Value = serde_json::from_str(&render_client(
        &starving_client_discovery,
        OutputFormat::Json,
    ))
    .expect("the record is JSON");

    assert_eq!(parsed_json["pane_area"], serde_json::json!("starving"));
}

#[test]
fn every_client_json_names_its_origin_and_never_its_account() {
    for (client_origin, expected_origin_word) in [
        (ClientOrigin::Local { is_same_user: true }, "local"),
        (
            ClientOrigin::Local {
                is_same_user: false,
            },
            "local",
        ),
        (
            ClientOrigin::Remote {
                has_whole_machine_grant: false,
            },
            "remote",
        ),
    ] {
        let client_discovery = ClientDiscovery {
            origin: client_origin,
            ..build_test_client_discovery()
        };
        let client_json: serde_json::Value =
            serde_json::from_str(&render_client(&client_discovery, OutputFormat::Json))
                .expect("the record is JSON");

        assert_eq!(
            client_json["origin"],
            serde_json::json!(expected_origin_word),
            "{client_origin:?}"
        );
    }
}

#[test]
fn every_lock_mode_prints_its_keymap_name_in_the_table_and_in_json() {
    let expected_mode_words = [
        (LockMode::Normal, "normal"),
        (LockMode::Locked, "locked"),
        (LockMode::PanePlacement, "pane-placement"),
        (LockMode::PaneMoveChoice, "pane-move-choice"),
        (LockMode::FloatingPaneMove, "floating-pane-move"),
        (LockMode::FloatingPaneTray, "floating-pane-tray"),
        (LockMode::NotificationCenter, "notification-center"),
        (LockMode::SessionList, "session-list"),
        (LockMode::KeybindingHintPopup, "keybinding-hint-popup"),
        (LockMode::FileUploadQuestion, "file-upload-question"),
        (LockMode::FileUploadProgress, "file-upload-progress"),
        (LockMode::SendEnterQuestion, "send-enter-question"),
    ];
    assert_eq!(expected_mode_words.len(), LockMode::ALL.len());

    for (lock_mode, expected_mode_word) in expected_mode_words {
        let client_discovery = ClientDiscovery {
            lock_mode,
            ..build_test_client_discovery()
        };
        let rendered_table = render_client(&client_discovery, OutputFormat::Table);
        let parsed_json: serde_json::Value =
            serde_json::from_str(&render_client(&client_discovery, OutputFormat::Json))
                .expect("the record is JSON");

        assert_eq!(
            rendered_table
                .lines()
                .find(|rendered_line| rendered_line.starts_with("lock: ")),
            Some(format!("lock: {expected_mode_word}").as_str())
        );
        assert_eq!(
            parsed_json["lock_mode"],
            serde_json::json!(expected_mode_word)
        );
    }
}

// --- Table renderings ---

#[test]
fn session_table_marks_where_each_session_runs_and_whose_it_is() {
    let mut remote_session_row = build_test_session_row();
    remote_session_row.server_name_or_address = Some("desk".to_string());
    let mut foreign_session_row = build_test_session_row();
    foreign_session_row.owner_user_id = Some(1001);
    let expected_text = "\
id                                            name        server  owner  started_by
session-00000000-0000-0000-0000-000000000001  quiet-lake  local   -      -
session-00000000-0000-0000-0000-000000000001  quiet-lake  desk    -      -
session-00000000-0000-0000-0000-000000000001  quiet-lake  local   1001   -
";
    assert_eq!(
        render_sessions(
            &[
                build_test_session_row(),
                remote_session_row,
                foreign_session_row
            ],
            OutputFormat::Table,
        ),
        expected_text
    );
}

#[test]
fn empty_list_table_is_just_the_header() {
    assert_eq!(
        render_sessions(&[], OutputFormat::Table),
        "id  name  server  owner  started_by\n"
    );
}

#[test]
fn tab_table_names_the_owning_session() {
    let expected_text = "\
id                                        name       session                                       session_name
tab-00000000-0000-0000-0000-000000000001  amber-fox  session-00000000-0000-0000-0000-000000000001  quiet-lake
";
    assert_eq!(
        render_tabs(&[build_test_tab_row()], OutputFormat::Table),
        expected_text
    );
}

#[test]
fn pane_table_names_the_owning_tab_and_session() {
    let expected_text = "\
id                                         name  folder  tab                                       tab_name   floating_pane  session                                       session_name  attention  program_status
pane-00000000-0000-0000-0000-000000000001  htop  ~       tab-00000000-0000-0000-0000-000000000001  amber-fox  -              session-00000000-0000-0000-0000-000000000001  quiet-lake    -          -
";
    assert_eq!(
        render_panes(&[build_test_pane_row()], OutputFormat::Table),
        expected_text
    );
}

#[test]
fn an_untitled_pane_lists_a_dash_for_its_name() {
    let untitled_pane_row = PaneRow {
        pane_name: None,
        ..build_test_pane_row()
    };
    let rendered_text = render_panes(&[untitled_pane_row], OutputFormat::Table);
    let rendered_row = rendered_text.lines().nth(1).expect("one data row");
    let rendered_cells: Vec<&str> = rendered_row.split_whitespace().collect();
    assert_eq!(
        rendered_cells,
        vec![
            "pane-00000000-0000-0000-0000-000000000001",
            "-",
            "~",
            "tab-00000000-0000-0000-0000-000000000001",
            "amber-fox",
            "-",
            "session-00000000-0000-0000-0000-000000000001",
            "quiet-lake",
            "-",
            "-",
        ]
    );
}

#[test]
fn a_waiting_pane_lists_the_kind_of_its_attention_before_its_program_status() {
    for (reason_kind, expected_cell) in [
        (AttentionReasonKind::Bell, "bell"),
        (AttentionReasonKind::Notify, "notify"),
        (AttentionReasonKind::CommandFinished, "command-finished"),
        (AttentionReasonKind::ProgramBlocked, "program-blocked"),
        (AttentionReasonKind::ProgramDone, "program-done"),
        (AttentionReasonKind::ProgramFailed, "program-failed"),
    ] {
        let waiting_pane_row = PaneRow {
            attention: Some(PaneAttentionDiscovery {
                reason_kind,
                raised_at: build_fixed_test_time(),
            }),
            ..build_test_pane_row()
        };
        let rendered_text = render_panes(&[waiting_pane_row], OutputFormat::Table);
        let rendered_row = rendered_text.lines().nth(1).expect("one data row");
        assert_eq!(
            rendered_row
                .split_whitespace()
                .rev()
                .take(2)
                .collect::<Vec<_>>(),
            ["-", expected_cell],
            "{reason_kind:?}"
        );
    }
}

#[test]
fn a_waiting_pane_lists_its_attention_kind_and_raise_time_in_json() {
    let waiting_pane_row = PaneRow {
        attention: Some(PaneAttentionDiscovery {
            reason_kind: AttentionReasonKind::Notify,
            raised_at: build_fixed_test_time(),
        }),
        ..build_test_pane_row()
    };
    assert_eq!(
        render_panes(&[waiting_pane_row], OutputFormat::Json),
        r#"[
  {
    "pane_id": "pane-00000000-0000-0000-0000-000000000001",
    "pane_name": "htop",
    "pane_folder": "~",
    "tab_id": "tab-00000000-0000-0000-0000-000000000001",
    "tab_name": "amber-fox",
    "floating_pane_id": null,
    "session_id": "session-00000000-0000-0000-0000-000000000001",
    "session_name": "quiet-lake",
    "attention": {
      "reason_kind": "notify",
      "raised_at": "1970-01-01T00:20:34Z"
    },
    "program_status": null
  }
]
"#
    );
}

#[test]
fn a_floating_pane_lists_its_floating_pane_id_and_a_null_tab_in_json() {
    let floating_pane_row = PaneRow {
        layout_area: PaneRowLayoutArea::FloatingPane {
            floating_pane_id: build_test_floating_pane_id(11),
        },
        ..build_test_pane_row()
    };
    assert_eq!(
        render_panes(&[floating_pane_row], OutputFormat::Json),
        r#"[
  {
    "pane_id": "pane-00000000-0000-0000-0000-000000000001",
    "pane_name": "htop",
    "pane_folder": "~",
    "tab_id": null,
    "tab_name": null,
    "floating_pane_id": "floating-pane-00000000-0000-0000-0000-000000000011",
    "session_id": "session-00000000-0000-0000-0000-000000000001",
    "session_name": "quiet-lake",
    "attention": null,
    "program_status": null
  }
]
"#
    );
}

#[test]
fn panes_of_one_floating_pane_list_the_same_floating_pane_id_and_dashes_for_their_tab() {
    let pane_rows = [11, 11, 12].map(|floating_pane_suffix_number| PaneRow {
        layout_area: PaneRowLayoutArea::FloatingPane {
            floating_pane_id: build_test_floating_pane_id(floating_pane_suffix_number),
        },
        ..build_test_pane_row()
    });
    let expected_text = "\
id                                         name  folder  tab  tab_name  floating_pane                                       session                                       session_name  attention  program_status
pane-00000000-0000-0000-0000-000000000001  htop  ~       -    -         floating-pane-00000000-0000-0000-0000-000000000011  session-00000000-0000-0000-0000-000000000001  quiet-lake    -          -
pane-00000000-0000-0000-0000-000000000001  htop  ~       -    -         floating-pane-00000000-0000-0000-0000-000000000011  session-00000000-0000-0000-0000-000000000001  quiet-lake    -          -
pane-00000000-0000-0000-0000-000000000001  htop  ~       -    -         floating-pane-00000000-0000-0000-0000-000000000012  session-00000000-0000-0000-0000-000000000001  quiet-lake    -          -
";
    assert_eq!(render_panes(&pane_rows, OutputFormat::Table), expected_text);
}

#[test]
fn a_floating_pane_inspect_prints_its_floating_pane_and_a_dash_for_its_tab() {
    let pane_discovery = PaneDiscovery {
        layout_area_id: LayoutAreaId::FloatingPane(build_test_floating_pane_id(11)),
        ..build_test_pane_discovery()
    };
    let rendered_text = render_pane(&pane_discovery, OutputFormat::Table);
    assert_eq!(
        rendered_text,
        "\
id: pane-00000000-0000-0000-0000-000000000001
tab: -
floating_pane: floating-pane-00000000-0000-0000-0000-000000000011
session: session-00000000-0000-0000-0000-000000000001
name: htop
folder: ~
cwd: /home/user
command: htop --tree
state: running
focused_by: 1
"
    );
}

#[test]
fn absent_pane_fields_render_as_dashes() {
    let mut pane_discovery = build_test_pane_discovery();
    pane_discovery.pane_name = None;
    pane_discovery.pane_folder = None;
    pane_discovery.working_directory = None;
    pane_discovery.command_argv = None;
    let rendered_text = render_pane(&pane_discovery, OutputFormat::Table);
    assert_eq!(
        rendered_text,
        "\
id: pane-00000000-0000-0000-0000-000000000001
tab: tab-00000000-0000-0000-0000-000000000001
floating_pane: -
session: session-00000000-0000-0000-0000-000000000001
name: -
folder: -
cwd: -
command: -
state: running
focused_by: 1
"
    );
}

#[test]
fn client_fields_render_as_lines() {
    let expected_text = "\
id: client-00000000-0000-0000-0000-000000000001
number: 12
label: C-swift-otter
session: session-00000000-0000-0000-0000-000000000001
attached_at: 1970-01-01T00:20:34Z
viewport: 120x40
pane_area: -
active_tab: tab-00000000-0000-0000-0000-000000000001
focused_pane: -
lock: normal
origin: local
terminal_focus: unreported
";
    assert_eq!(
        render_client(&build_test_client_discovery(), OutputFormat::Table),
        expected_text
    );
}

#[test]
fn inspect_client_prints_the_terminal_focus_after_the_origin() {
    let rendered_text = render_client(&build_test_client_discovery(), OutputFormat::Table);
    let rendered_rows: Vec<&str> = rendered_text.lines().collect();
    assert_eq!(
        &rendered_rows[rendered_rows.len() - 2..],
        &["origin: local", "terminal_focus: unreported"]
    );

    let focused_client_discovery = ClientDiscovery {
        terminal_focus: TerminalFocus::Focused,
        ..build_test_client_discovery()
    };
    let focused_client_json: serde_json::Value = serde_json::from_str(&render_client(
        &focused_client_discovery,
        OutputFormat::Json,
    ))
    .expect("the record is JSON");
    assert_eq!(
        focused_client_json["terminal_focus"],
        serde_json::json!("focused")
    );
}

#[test]
fn a_starving_client_prints_starving_in_the_pane_area_column() {
    let starving_client_discovery = ClientDiscovery {
        pane_area: Some(PaneArea::Starving),
        ..build_test_client_discovery()
    };

    assert_eq!(
        render_client(&starving_client_discovery, OutputFormat::Table),
        r#"id: client-00000000-0000-0000-0000-000000000001
number: 12
label: C-swift-otter
session: session-00000000-0000-0000-0000-000000000001
attached_at: 1970-01-01T00:20:34Z
viewport: 120x40
pane_area: starving
active_tab: tab-00000000-0000-0000-0000-000000000001
focused_pane: -
lock: normal
origin: local
terminal_focus: unreported
"#
    );
}

#[test]
fn a_reported_pane_area_prints_as_columns_by_rows() {
    let reported_client_discovery = ClientDiscovery {
        pane_area: Some(PaneArea::Reported(Size {
            column_count: 100,
            row_count: 30,
        })),
        ..build_test_client_discovery()
    };

    assert_eq!(
        render_client(&reported_client_discovery, OutputFormat::Table),
        r#"id: client-00000000-0000-0000-0000-000000000001
number: 12
label: C-swift-otter
session: session-00000000-0000-0000-0000-000000000001
attached_at: 1970-01-01T00:20:34Z
viewport: 120x40
pane_area: 100x30
active_tab: tab-00000000-0000-0000-0000-000000000001
focused_pane: -
lock: normal
origin: local
terminal_focus: unreported
"#
    );
}

// --- Action introspection ---

#[test]
fn actions_list_table_shows_every_seeded_action() {
    let rendered_text = render_actions_list(OutputFormat::Table);
    let rendered_lines: Vec<&str> = rendered_text.lines().collect();
    assert_eq!(rendered_lines.len(), build_core_action_seeds().len() + 1);
    assert_eq!(
        rendered_lines[0].split_whitespace().collect::<Vec<_>>(),
        vec!["action", "command", "scope", "cli_invocation"]
    );
    // The first seeded action is new-pane.
    assert_eq!(
        rendered_lines[1].split_whitespace().collect::<Vec<_>>(),
        vec![
            "core:new-pane",
            "NewPane",
            "pane-session",
            "koshi",
            "actions",
            "run",
            "core:new-pane"
        ]
    );
}

#[test]
fn actions_list_json_is_an_array_of_every_seeded_summary() {
    let rendered_text = render_actions_list(OutputFormat::Json);
    assert!(
        rendered_text.starts_with("[\n"),
        "not an array: {rendered_text}"
    );
    let json_document: serde_json::Value =
        serde_json::from_str(&rendered_text).expect("valid JSON");
    let action_records = json_document.as_array().expect("a JSON array");
    assert_eq!(action_records.len(), build_core_action_seeds().len());
    assert_eq!(action_records[0]["action"], "core:new-pane");
    assert_eq!(action_records[0]["command"], "NewPane");
    assert_eq!(action_records[0]["scope"], "pane-session");
    assert_eq!(
        action_records[0]["cli_invocation"],
        "koshi actions run core:new-pane"
    );
}

#[test]
fn actions_list_names_the_verb_of_an_action_that_takes_arguments() {
    let rendered_text = render_actions_list(OutputFormat::Json);
    let json_document: serde_json::Value =
        serde_json::from_str(&rendered_text).expect("valid JSON");
    let cli_invocation_by_action: BTreeMap<&str, &str> = json_document
        .as_array()
        .expect("a JSON array")
        .iter()
        .map(|action_record| {
            (
                action_record["action"].as_str().expect("an action"),
                action_record["cli_invocation"]
                    .as_str()
                    .expect("a CLI invocation"),
            )
        })
        .collect();
    assert_eq!(
        cli_invocation_by_action["core:focus-tab"],
        "koshi focus-tab"
    );
    assert_eq!(
        cli_invocation_by_action["core:write-to-pane"],
        "koshi input"
    );
    assert_eq!(
        cli_invocation_by_action["core:toggle-notification-center"],
        "koshi actions run core:toggle-notification-center"
    );
}

#[test]
fn explain_new_pane_fields_are_exact() {
    let expected_text = "\
action: core:new-pane
display_name: New Pane
description: Split the focused pane and start a shell in the new one
scope: pane-session
targets: pane
command: NewPane
examples: core:new-pane, koshi actions run core:new-pane, koshi new-pane
";
    assert_eq!(
        render_action_explain("new-pane", OutputFormat::Table),
        Some(expected_text.to_string())
    );
}

#[test]
fn explain_new_pane_json_is_exact() {
    let expected_text = r#"{
  "action": "core:new-pane",
  "display_name": "New Pane",
  "description": "Split the focused pane and start a shell in the new one",
  "scope": "pane-session",
  "targets": [
    "pane"
  ],
  "command": "NewPane",
  "examples": [
    "core:new-pane",
    "koshi actions run core:new-pane",
    "koshi new-pane"
  ]
}
"#;
    assert_eq!(
        render_action_explain("new-pane", OutputFormat::Json),
        Some(expected_text.to_string())
    );
}

#[test]
fn explain_accepts_a_full_core_action_reference() {
    assert_eq!(
        render_action_explain("core:new-pane", OutputFormat::Json),
        render_action_explain("new-pane", OutputFormat::Json),
    );
}

#[test]
fn explain_run_names_its_verb() {
    // `core:run` takes a program, so its CLI invocation is its own verb.
    let expected_text = r#"{
  "action": "core:run",
  "display_name": "Run Command",
  "description": "Spawn a command in a new pane",
  "scope": "pane-session",
  "targets": [
    "pane"
  ],
  "command": "NewPane",
  "examples": [
    "core:run",
    "koshi run"
  ]
}
"#;
    assert_eq!(
        render_action_explain("run", OutputFormat::Json),
        Some(expected_text.to_string())
    );
}

#[test]
fn explain_of_an_unknown_action_is_none() {
    assert_eq!(
        render_action_explain("does-not-exist", OutputFormat::Json),
        None
    );
}

#[test]
fn explain_renders_multiple_targets_joined() {
    // `focus-pane` targets a pane and a client, joined into one cell. It
    // takes a pane, so its CLI invocation is its own verb.
    let expected_text = "\
action: core:focus-pane
display_name: Focus Pane
description: Move the issuing client's focus to a pane
scope: client
targets: pane, client
command: FocusPane
examples: core:focus-pane, koshi focus-pane
";
    assert_eq!(
        render_action_explain("focus-pane", OutputFormat::Table),
        Some(expected_text.to_string())
    );
}

#[test]
fn a_joined_cell_renders_an_empty_list_as_a_dash_and_joins_the_rest_with_commas() {
    assert_eq!(render_joined_text_cell(&[]), "-");
    assert_eq!(
        render_joined_text_cell(&["pane".to_string(), "client".to_string()]),
        "pane, client"
    );
}

// --- Cell helpers ---

#[test]
fn format_scope_label_renders_tab() {
    assert_eq!(format_scope_label(ActionScope::Tab), "tab");
}

#[test]
fn format_target_label_renders_session_and_tab() {
    assert_eq!(format_target_label(TargetKind::Session), "session");
    assert_eq!(format_target_label(TargetKind::Tab), "tab");
}

#[test]
fn table_column_width_counts_terminal_columns() {
    // `文字文字` is 4 characters and 8 terminal columns wide. The `name`
    // column widens to 8, and `kind` starts in column 10 on both lines.
    assert_eq!(
        render_table(
            &["name", "kind"],
            vec![vec!["文字文字".to_string(), "tab".to_string()]]
        ),
        "name      kind\n文字文字  tab\n"
    );
}

#[test]
fn table_column_width_counts_one_column_for_each_halfwidth_katakana_sound_mark() {
    // `ｶﾞﾊﾟﾊﾟ` is 6 terminal columns wide. The `name` column widens to 6, and
    // `kind` starts in column 8 on both lines.
    assert_eq!(
        render_table(
            &["name", "kind"],
            vec![vec![
                "\u{FF76}\u{FF9E}\u{FF8A}\u{FF9F}\u{FF8A}\u{FF9F}".to_string(),
                "tab".to_string()
            ]]
        ),
        "name    kind\n\u{FF76}\u{FF9E}\u{FF8A}\u{FF9F}\u{FF8A}\u{FF9F}  tab\n"
    );
}

#[test]
fn explain_new_tab_reports_tab_scope_and_target() {
    let expected_text = "\
action: core:new-tab
display_name: New Tab
description: Create a new tab
scope: tab
targets: tab
command: NewTab
examples: core:new-tab, koshi actions run core:new-tab, koshi new-tab
";
    assert_eq!(
        render_action_explain("new-tab", OutputFormat::Table),
        Some(expected_text.to_string())
    );
}

#[test]
fn explain_quit_reports_its_client_scope_and_both_target_kinds() {
    let expected_text = "\
action: core:quit
display_name: Quit
description: Leave the session, ending it when auto-close-session is on and no other client stays
scope: client
targets: client, session
command: Quit
examples: core:quit, koshi actions run core:quit
";
    assert_eq!(
        render_action_explain("quit", OutputFormat::Table),
        Some(expected_text.to_string())
    );
}

// --- Keys rendering ---

/// The offline view for one `normal`-mode user binding of `key_sequence_text`
/// to `action_reference_text`.
fn build_test_keymap_view_with_binding(
    key_sequence_text: &str,
    action_reference_text: &str,
) -> KeymapView {
    build_keymap_view_from_partial(
        Some(build_partial_keybindings_config_with_binding(
            key_sequence_text,
            action_reference_text,
        )),
        None,
        None,
    )
}

#[test]
fn keys_list_shows_a_steal_and_its_unbound_default() {
    let keymap_view = build_test_keymap_view_with_binding("<A-f>", "core:close-pane");
    let rendered_text = render_keys_list(&keymap_view, Some("normal"), None, OutputFormat::Json);
    let json_document: serde_json::Value =
        serde_json::from_str(&rendered_text).expect("valid JSON");
    let stolen_key_records: Vec<&serde_json::Value> = json_document["key_bindings"]
        .as_array()
        .expect("array")
        .iter()
        .filter(|binding| binding["key_sequence"] == serde_json::json!("<A-f>"))
        .collect();
    assert_eq!(
        stolen_key_records,
        [
            &serde_json::json!({
                "input_mode": "normal",
                "key_sequence": "<A-f>",
                "action_reference": "core:close-pane",
                "binding_source": "user",
            }),
            &serde_json::json!({
                "input_mode": "normal",
                "key_sequence": "<A-f>",
                "action_reference": "core:toggle-pane-fullscreen",
                "binding_source": "defaults (unbound)",
            }),
        ]
    );
}

#[test]
fn keys_list_scope_filter_keeps_only_the_named_layer() {
    let keymap_view = build_test_keymap_view_with_binding("<C-y>", "core:new-tab");
    let rendered_text = render_keys_list(
        &keymap_view,
        None,
        Some(KeymapScope::User),
        OutputFormat::Table,
    );
    let rendered_lines: Vec<&str> = rendered_text.lines().collect();
    assert_eq!(
        rendered_lines.len(),
        2,
        "header plus the one user row: {rendered_text}"
    );
    assert_eq!(rendered_lines[1], "normal  <C-y>  core:new-tab  user");
}

#[test]
fn keys_list_mode_filter_keeps_only_the_named_mode() {
    let keymap_view = build_keymap_view_from_partial(None, None, None);
    let rendered_text = render_keys_list(&keymap_view, Some("locked"), None, OutputFormat::Json);
    let json_document: serde_json::Value =
        serde_json::from_str(&rendered_text).expect("valid JSON");
    assert_eq!(json_document["is_reverted"], serde_json::json!(false));
    let unfiltered_json_document: serde_json::Value = serde_json::from_str(&render_keys_list(
        &keymap_view,
        None,
        None,
        OutputFormat::Json,
    ))
    .expect("valid JSON");
    let locked_binding_records: Vec<serde_json::Value> = unfiltered_json_document["key_bindings"]
        .as_array()
        .expect("array")
        .iter()
        .filter(|binding| binding["input_mode"] == serde_json::json!("locked"))
        .cloned()
        .collect();
    assert_ne!(locked_binding_records, Vec::<serde_json::Value>::new());
    assert_eq!(
        json_document["key_bindings"],
        serde_json::Value::Array(locked_binding_records)
    );
}

#[test]
fn keys_describe_renders_the_binding_and_source() {
    let keymap_view = build_keymap_view_from_partial(None, None, None);
    let rendered_text = render_keys_describe(&keymap_view, "<C-p> x", OutputFormat::Table)
        .expect("sequence parses")
        .expect("bound in normal mode");
    let expected_text = "\
key: <C-p> x
mode: normal
action: core:close-pane-tree
display_name: Close Pane Tree
description: Close the focused pane and kill every process it started
scope: pane-session
source: defaults
displaced_by: -
continuous: false
";
    assert_eq!(rendered_text, expected_text);
}

#[test]
fn keys_describe_json_carries_exactly_its_fields() {
    let keymap_view = build_keymap_view_from_partial(None, None, None);
    let rendered_text = render_keys_describe(&keymap_view, "<A-f>", OutputFormat::Json)
        .expect("sequence parses")
        .expect("bound in normal mode");
    let json_document: serde_json::Value =
        serde_json::from_str(&rendered_text).expect("valid JSON");
    let field_names: Vec<&str> = json_document[0]
        .as_object()
        .expect("each entry is an object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        field_names,
        [
            "action_reference",
            "binding_source",
            "description",
            "displaced_by",
            "display_name",
            "input_mode",
            "is_continuous",
            "key_sequence",
            "scope",
        ]
    );
    assert_eq!(
        json_document[0]["action_reference"],
        serde_json::json!("core:toggle-pane-fullscreen")
    );
}

#[test]
fn keys_describe_reports_unbound_and_malformed_sequences() {
    let keymap_view = build_keymap_view_from_partial(None, None, None);
    assert_eq!(
        render_keys_describe(&keymap_view, "<C-z>", OutputFormat::Table),
        Ok(None)
    );
    assert_eq!(
        render_keys_describe(&keymap_view, "Ctrl-g", OutputFormat::Table),
        Err(
            "invalid key `Ctrl-g`: a multi-character key must be bracketed, as in `<Tab>`"
                .to_string()
        )
    );
}

#[test]
fn keys_describe_reports_the_user_entry_then_the_default_its_bind_displaced() {
    let keymap_view = build_test_keymap_view_with_binding("<A-f>", "core:close-pane");
    let rendered_text = render_keys_describe(&keymap_view, "<A-f>", OutputFormat::Json)
        .expect("sequence parses")
        .expect("bound in normal mode");
    let json_document: serde_json::Value =
        serde_json::from_str(&rendered_text).expect("valid JSON");
    assert_eq!(
        json_document,
        serde_json::json!([
            {
                "key_sequence": "<A-f>",
                "input_mode": "normal",
                "action_reference": "core:close-pane",
                "display_name": "Close Pane",
                "description": "Close the focused pane",
                "scope": "pane-session",
                "binding_source": "user",
                "displaced_by": null,
                "is_continuous": false,
            },
            {
                "key_sequence": "<A-f>",
                "input_mode": "normal",
                "action_reference": "core:toggle-pane-fullscreen",
                "display_name": "Toggle Pane Fullscreen",
                "description": "Toggle fullscreen for the focused pane",
                "scope": "pane-session",
                "binding_source": "defaults (unbound)",
                "displaced_by": "user bind",
                "is_continuous": false,
            },
        ])
    );
}

/// The offline view for a `keybinding.kdl` holding `keybinding_source_text`.
fn build_test_keymap_view_from_keybinding_text(keybinding_source_text: &str) -> KeymapView {
    let partial_keybindings_config = koshi_config::keybinding::parse_keybindings(
        std::path::Path::new("keybinding.kdl"),
        keybinding_source_text,
    )
    .expect("the test keybinding file parses");
    build_keymap_view_from_partial(Some(partial_keybindings_config), None, None)
}

#[test]
fn keys_describe_reports_a_removed_default_and_the_remove_that_cleared_it() {
    // A removed key binds nothing, and describing it still answers: the
    // default it held, marked unbound, and the `remove` that cleared it.
    let keymap_view = build_test_keymap_view_from_keybinding_text(&format!(
        "version {SCHEMA_VERSION}\nmode \"normal\" {{\n    remove \"<A-f>\"\n}}\n"
    ));
    let rendered_text = render_keys_describe(&keymap_view, "<A-f>", OutputFormat::Table)
        .expect("sequence parses")
        .expect("the removed default is described");
    let expected_text = "\
key: <A-f>
mode: normal
action: core:toggle-pane-fullscreen
display_name: Toggle Pane Fullscreen
description: Toggle fullscreen for the focused pane
scope: pane-session
source: defaults (unbound)
displaced_by: user remove
continuous: false
";
    assert_eq!(rendered_text, expected_text);
}

#[test]
fn keys_describe_of_a_prefix_includes_a_continuation_the_user_removed() {
    let keymap_view = build_test_keymap_view_from_keybinding_text(&format!(
        "version {SCHEMA_VERSION}\nmode \"normal\" {{\n    remove \"<C-t> x\"\n}}\n"
    ));
    let rendered_text = render_keys_describe(&keymap_view, "<C-t>", OutputFormat::Json)
        .expect("sequence parses")
        .expect("the prefix opens one binding and held another");
    let json_document: serde_json::Value =
        serde_json::from_str(&rendered_text).expect("valid JSON");
    let described_bindings: Vec<(&str, &str, &str, &serde_json::Value)> = json_document
        .as_array()
        .expect("a JSON array")
        .iter()
        .map(|key_binding_detail| {
            (
                key_binding_detail["key_sequence"].as_str().expect("text"),
                key_binding_detail["action_reference"]
                    .as_str()
                    .expect("text"),
                key_binding_detail["binding_source"].as_str().expect("text"),
                &key_binding_detail["displaced_by"],
            )
        })
        .collect();
    assert_eq!(
        described_bindings,
        [
            (
                "<C-t> n",
                "core:new-tab",
                "defaults",
                &serde_json::Value::Null
            ),
            (
                "<C-t> x",
                "core:close-tab",
                "defaults (unbound)",
                &serde_json::json!("user remove")
            ),
        ]
    );
}

#[test]
fn keys_conflicts_renders_the_verdict_and_findings() {
    // Binding an unregistered action is an orphan warning; the verdict
    // still applies.
    let keymap_view = build_test_keymap_view_with_binding("<C-y>", "core:not-a-real-action");
    let rendered_text = render_keys_conflicts(&keymap_view, OutputFormat::Json);
    let json_document: serde_json::Value =
        serde_json::from_str(&rendered_text).expect("valid JSON");
    assert_eq!(json_document["verdict"], serde_json::json!("apply"));
    assert_eq!(json_document["file_error"], serde_json::Value::Null);
    let conflict_findings = json_document["conflict_findings"]
        .as_array()
        .expect("array");
    assert_eq!(conflict_findings.len(), 1);
    assert_eq!(
        conflict_findings[0]["severity"],
        serde_json::json!("warning")
    );
}

#[test]
fn keys_conflicts_rejects_an_ignored_file_on_both_formats() {
    // A file that did not parse leaves the defaults running. Both formats
    // name the ignored file's error and the verdict `reject`.
    let keymap_view = build_keymap_view_from_partial(
        None,
        Some(PathBuf::from("/home/user/.config/koshi/keybinding.kdl")),
        Some("boom".to_string()),
    );
    assert_eq!(
        render_keys_conflicts(&keymap_view, OutputFormat::Table),
        "file: ignored (boom)\nverdict: reject\n"
    );
    assert_eq!(
        render_keys_conflicts(&keymap_view, OutputFormat::Json),
        r#"{
  "verdict": "reject",
  "file_error": "boom",
  "conflict_findings": []
}
"#
    );
}

#[test]
fn keys_validate_renders_both_outcome_shapes() {
    let parse_failed_outcome = KeymapValidationOutcome::ParseFailed(vec!["bad node".to_string()]);
    assert_eq!(
        render_keys_validate(&parse_failed_outcome, OutputFormat::Table),
        "invalid: the file does not parse\nerror: bad node\n"
    );
    let parse_failed_json_document: serde_json::Value = serde_json::from_str(
        &render_keys_validate(&parse_failed_outcome, OutputFormat::Json),
    )
    .expect("valid JSON");
    assert_eq!(
        parse_failed_json_document,
        serde_json::json!({
            "is_valid": false,
            "is_applicable": false,
            "parse_errors": ["bad node"],
            "conflict_findings": [],
        })
    );

    let clean_keymap_view = build_keymap_view_from_partial(None, None, None);
    let checked_outcome = KeymapValidationOutcome::Checked(clean_keymap_view.conflict_report);
    assert_eq!(
        render_keys_validate(&checked_outcome, OutputFormat::Table),
        "valid: koshi would apply this file as keybinding.kdl\n"
    );
    assert!(is_validation_applicable(&checked_outcome));
    assert!(!is_validation_applicable(&parse_failed_outcome));
}

/// The offline view for a user file whose `unlock-alternative` sits on a chord
/// plain typing produces, which detection rejects as fatal.
fn build_keymap_view_with_typeable_unlock_alternative() -> KeymapView {
    build_keymap_view_from_partial(
        Some(PartialKeybindingsConfig {
            unlock_alternative: Some(Some(KeyChord::from_parts(
                BindingModifierFlags::NONE,
                Key::Char('u'),
            ))),
            ..Default::default()
        }),
        None,
        None,
    )
}

#[test]
fn keys_conflicts_reports_a_reject_verdict_and_a_fatal_finding() {
    // A typeable unlock alternative is a fatal finding. The verdict rejects
    // the file.
    let keymap_view = build_keymap_view_with_typeable_unlock_alternative();
    assert_eq!(
        render_keys_conflicts(&keymap_view, OutputFormat::Json),
        r#"{
  "verdict": "reject",
  "file_error": null,
  "conflict_findings": [
    {
      "severity": "fatal",
      "finding_message": "`unlock-alternative` `u` is a key plain typing produces; hold Ctrl, Alt, or Super"
    },
    {
      "severity": "fatal",
      "finding_message": "locked mode has no binding from `u` to `core:unlock`; the unlock escape would be unreachable"
    }
  ]
}
"#
    );
}

#[test]
fn keys_validate_refuses_a_file_with_a_fatal_finding() {
    // Removing the locked-mode `<C-l>` leaves no unlock key: a fatal finding,
    // so koshi refuses the file and the answer is not applicable.
    let partial_keybindings_config = koshi_config::keybinding::parse_keybindings(
        std::path::Path::new("keybinding.kdl"),
        "version 2\nmode \"locked\" {\n    remove \"<C-l>\"\n}\n",
    )
    .expect("the file parses");
    let keymap_view = build_keymap_view_from_partial(Some(partial_keybindings_config), None, None);
    let checked_outcome = KeymapValidationOutcome::Checked(keymap_view.conflict_report);
    assert!(!is_validation_applicable(&checked_outcome));
    assert_eq!(
        render_keys_validate(&checked_outcome, OutputFormat::Table),
        "invalid: koshi would refuse this file as keybinding.kdl
severity  finding
fatal     locked mode has no binding from `<C-l>` to `core:unlock`; the unlock escape would be unreachable
"
    );
    assert_eq!(
        render_keys_validate(&checked_outcome, OutputFormat::Json),
        r#"{
  "is_valid": true,
  "is_applicable": false,
  "parse_errors": [],
  "conflict_findings": [
    {
      "severity": "fatal",
      "finding_message": "locked mode has no binding from `<C-l>` to `core:unlock`; the unlock escape would be unreachable"
    }
  ]
}
"#
    );
}

#[test]
fn keys_list_marks_a_rejected_user_file_as_reverted() {
    // The rejected file drops the view back to the defaults. Every listed
    // binding is a shipped one, and none is sourced to the user layer.
    let keymap_view = build_keymap_view_with_typeable_unlock_alternative();
    let rendered_text = render_keys_list(&keymap_view, None, None, OutputFormat::Json);
    let json_document: serde_json::Value =
        serde_json::from_str(&rendered_text).expect("valid JSON");
    assert_eq!(json_document["is_reverted"], serde_json::json!(true));
    let defaults_json_document: serde_json::Value = serde_json::from_str(&render_keys_list(
        &build_keymap_view_from_partial(None, None, None),
        None,
        None,
        OutputFormat::Json,
    ))
    .expect("valid JSON");
    assert_eq!(
        json_document["key_bindings"],
        defaults_json_document["key_bindings"]
    );
}

#[test]
fn keys_describe_renders_one_field_block_per_mode_the_key_is_bound_in() {
    // The same key bound in two modes prints two field blocks, separated by a
    // blank line, in mode-name order (`locked` before `normal`).
    let mut keymap_view = build_keymap_view_from_partial(None, None, None);
    let key_sequence = KeySequence::from(KeyChord::from_parts(
        BindingModifierFlags::ALT,
        Key::Char('y'),
    ));
    for mode_name in ["locked", "normal"] {
        keymap_view
            .merged_keymap
            .mode_keymap_by_name
            .get_mut(&ModeName::from_text(mode_name))
            .expect("built-in mode is merged")
            .default_bindings_by_key_sequence
            .insert(
                key_sequence.clone(),
                BoundAction {
                    action_reference: ActionReference::from_core_action_name("new-tab")
                        .expect("valid name"),
                },
            );
    }
    let rendered_text = render_keys_describe(&keymap_view, "<A-y>", OutputFormat::Table)
        .expect("sequence parses")
        .expect("bound in two modes");
    let expected_text = "\
key: <A-y>
mode: locked
action: core:new-tab
display_name: New Tab
description: Create a new tab
scope: tab
source: defaults
displaced_by: -
continuous: false

key: <A-y>
mode: normal
action: core:new-tab
display_name: New Tab
description: Create a new tab
scope: tab
source: defaults
displaced_by: -
continuous: false
";
    assert_eq!(rendered_text, expected_text);
}

#[test]
fn keys_list_scope_filter_for_defaults_keeps_only_shipped_bindings() {
    let keymap_view = build_keymap_view_from_partial(None, None, None);
    let rendered_text = render_keys_list(
        &keymap_view,
        None,
        Some(KeymapScope::Default),
        OutputFormat::Json,
    );
    let json_document: serde_json::Value =
        serde_json::from_str(&rendered_text).expect("valid JSON");
    let unfiltered_json_document: serde_json::Value = serde_json::from_str(&render_keys_list(
        &keymap_view,
        None,
        None,
        OutputFormat::Json,
    ))
    .expect("valid JSON");
    let default_binding_records: Vec<serde_json::Value> = unfiltered_json_document["key_bindings"]
        .as_array()
        .expect("array")
        .iter()
        .filter(|binding| binding["binding_source"] == serde_json::json!("defaults"))
        .cloned()
        .collect();
    assert_eq!(
        default_binding_records.len(),
        unfiltered_json_document["key_bindings"]
            .as_array()
            .expect("array")
            .len(),
        "with no user file, every listed binding is a default"
    );
    assert_ne!(default_binding_records, Vec::<serde_json::Value>::new());
    assert_eq!(
        json_document["key_bindings"],
        serde_json::Value::Array(default_binding_records)
    );
}

#[test]
fn keys_list_scope_filters_split_the_listing_by_authoring_layer() {
    // The user binding on `<A-f>` displaces the default there. The default
    // scope keeps that displaced default with every other default, the user
    // scope keeps the user binding, and together they are the whole listing.
    let keymap_view = build_test_keymap_view_with_binding("<A-f>", "core:close-pane");
    let list_binding_records = |scope_filter: Option<KeymapScope>| -> Vec<serde_json::Value> {
        let json_document: serde_json::Value = serde_json::from_str(&render_keys_list(
            &keymap_view,
            None,
            scope_filter,
            OutputFormat::Json,
        ))
        .expect("valid JSON");
        json_document["key_bindings"]
            .as_array()
            .expect("array")
            .clone()
    };
    let unfiltered_binding_records = list_binding_records(None);
    let (user_binding_records, default_binding_records): (Vec<_>, Vec<_>) =
        unfiltered_binding_records
            .into_iter()
            .partition(|binding| binding["binding_source"] == serde_json::json!("user"));

    assert_eq!(
        user_binding_records,
        [serde_json::json!({
            "input_mode": "normal",
            "key_sequence": "<A-f>",
            "action_reference": "core:close-pane",
            "binding_source": "user",
        })]
    );
    assert!(default_binding_records.contains(&serde_json::json!({
        "input_mode": "normal",
        "key_sequence": "<A-f>",
        "action_reference": "core:toggle-pane-fullscreen",
        "binding_source": "defaults (unbound)",
    })));
    assert_eq!(
        list_binding_records(Some(KeymapScope::User)),
        user_binding_records
    );
    assert_eq!(
        list_binding_records(Some(KeymapScope::Default)),
        default_binding_records
    );
}

#[test]
fn keys_describe_lists_every_binding_a_prefix_opens() {
    // `<C-t>` binds nothing itself. It opens `<C-t> n` and `<C-t> x`, and
    // describing it describes both.
    let keymap_view = build_keymap_view_from_partial(None, None, None);
    let rendered_text = render_keys_describe(&keymap_view, "<C-t>", OutputFormat::Table)
        .expect("sequence parses")
        .expect("the prefix opens two bindings");
    let expected_text = "\
key: <C-t> n
mode: normal
action: core:new-tab
display_name: New Tab
description: Create a new tab
scope: tab
source: defaults
displaced_by: -
continuous: false

key: <C-t> x
mode: normal
action: core:close-tab
display_name: Close Tab
description: Close the focused tab
scope: tab
source: defaults
displaced_by: -
continuous: false
";
    assert_eq!(rendered_text, expected_text);
}

#[test]
fn keys_describe_of_the_floating_pane_keys_shows_their_actions_and_descriptions() {
    let keymap_view = build_keymap_view_from_partial(None, None, None);
    for (key_sequence_text, expected_text) in [
        (
            "<C-p> f",
            "\
key: <C-p> f
mode: normal
action: core:new-pane-floating
display_name: New Floating Pane
description: Open a new floating pane above the tiled panes and focus it on the issuing client's screen
scope: pane-session
source: defaults
displaced_by: -
continuous: false
",
        ),
        (
            "<C-p> i",
            "\
key: <C-p> i
mode: normal
action: core:toggle-pane-pinned
display_name: Toggle Pane Pinned
description: Pin the focused floating pane at its top-left cell on the issuing client's screen, or unpin it when it is pinned there
scope: client
source: defaults
displaced_by: -
continuous: false
",
        ),
    ] {
        let rendered_text =
            render_keys_describe(&keymap_view, key_sequence_text, OutputFormat::Table)
                .expect("sequence parses")
                .expect("a default binds the key");
        assert_eq!(rendered_text, expected_text, "{key_sequence_text}");
    }
}

#[test]
fn keys_describe_lists_a_bound_prefix_first_and_each_mode_on_its_own() {
    // In `normal`, the user binds `<C-t>` itself, ahead of the two defaults
    // it opens. In `locked`, `<C-t>` binds `core:new-tab` and opens nothing.
    // Each mode answers from its own bindings, `locked` first.
    let mut keymap_view = build_test_keymap_view_with_binding("<C-t>", "core:quit");
    keymap_view
        .merged_keymap
        .mode_keymap_by_name
        .get_mut(&ModeName::from_text("locked"))
        .expect("built-in mode is merged")
        .default_bindings_by_key_sequence
        .insert(
            KeySequence::from(KeyChord::from_parts(
                BindingModifierFlags::CTRL,
                Key::Char('t'),
            )),
            BoundAction {
                action_reference: ActionReference::from_core_action_name("new-tab")
                    .expect("valid name"),
            },
        );
    let rendered_text = render_keys_describe(&keymap_view, "<C-t>", OutputFormat::Json)
        .expect("sequence parses")
        .expect("bound in two modes");
    let json_document: serde_json::Value =
        serde_json::from_str(&rendered_text).expect("valid JSON");
    let described_bindings: Vec<(&str, &str, &str, &str)> = json_document
        .as_array()
        .expect("a JSON array")
        .iter()
        .map(|key_binding_detail| {
            (
                key_binding_detail["input_mode"].as_str().expect("text"),
                key_binding_detail["key_sequence"].as_str().expect("text"),
                key_binding_detail["action_reference"]
                    .as_str()
                    .expect("text"),
                key_binding_detail["binding_source"].as_str().expect("text"),
            )
        })
        .collect();
    assert_eq!(
        described_bindings,
        [
            ("locked", "<C-t>", "core:new-tab", "defaults"),
            ("normal", "<C-t>", "core:quit", "user"),
            ("normal", "<C-t> n", "core:new-tab", "defaults"),
            ("normal", "<C-t> x", "core:close-tab", "defaults"),
        ]
    );
}

#[test]
fn keys_describe_answers_nothing_for_a_sequence_past_a_bound_key() {
    // `<A-f>` fires the moment it is pressed, so `<A-f> x` is not a binding
    // and starts none.
    let keymap_view = build_keymap_view_from_partial(None, None, None);
    assert_eq!(
        render_keys_describe(&keymap_view, "<A-f> x", OutputFormat::Table),
        Ok(None)
    );
}

#[test]
fn keys_validate_checked_carries_the_conflict_findings() {
    // A binding on an unregistered action is an orphan warning; the file still
    // applies, and the answer carries the finding on both formats.
    let keymap_view = build_test_keymap_view_with_binding("<C-y>", "core:not-a-real-action");
    let checked_outcome = KeymapValidationOutcome::Checked(keymap_view.conflict_report);
    let json_document: serde_json::Value =
        serde_json::from_str(&render_keys_validate(&checked_outcome, OutputFormat::Json))
            .expect("valid JSON");
    assert_eq!(json_document["is_valid"], serde_json::json!(true));
    assert_eq!(json_document["is_applicable"], serde_json::json!(true));
    assert_eq!(json_document["parse_errors"], serde_json::json!([]));
    let conflict_findings = json_document["conflict_findings"]
        .as_array()
        .expect("array");
    assert_eq!(conflict_findings.len(), 1);
    assert_eq!(
        conflict_findings[0]["severity"],
        serde_json::json!("warning")
    );

    assert_eq!(
        render_keys_validate(&checked_outcome, OutputFormat::Table),
        r#"valid: koshi would apply this file as keybinding.kdl
severity  finding
warning   `<C-y>` in mode `normal` (user) names unknown action `core:not-a-real-action`; the binding is inactive until the action is registered
"#
    );
}

// --- Entity inspect (single-item) renderings ---

#[test]
fn session_inspect_renders_as_field_lines() {
    let expected_text = "\
id: session-00000000-0000-0000-0000-000000000001
name: quiet-lake
created_at: 1970-01-01T00:20:34Z
clients: 1
panes: 3
started_by: -
";
    assert_eq!(
        render_session(&build_test_session_discovery(), OutputFormat::Table),
        expected_text
    );
}

#[test]
fn tab_inspect_renders_as_field_lines() {
    let expected_text = "\
id: tab-00000000-0000-0000-0000-000000000001
session: session-00000000-0000-0000-0000-000000000001
name: amber-fox
index: 1
active_pane: pane-00000000-0000-0000-0000-000000000001
panes: 2
";
    assert_eq!(
        render_tab(&build_test_tab_discovery(), OutputFormat::Table),
        expected_text
    );
}

#[test]
fn pane_inspect_renders_as_field_lines() {
    let expected_text = "\
id: pane-00000000-0000-0000-0000-000000000001
tab: tab-00000000-0000-0000-0000-000000000001
floating_pane: -
session: session-00000000-0000-0000-0000-000000000001
name: htop
folder: ~
cwd: /home/user
command: htop --tree
state: running
focused_by: 1
";
    assert_eq!(
        render_pane(&build_test_pane_discovery(), OutputFormat::Table),
        expected_text
    );
}

#[test]
fn client_list_table_widens_columns_to_the_widest_row() {
    // Two clients in differently named sessions. The `session_name` column
    // widens to the longer name.
    let longer_session_name_client_row = ClientRow {
        session_name: "wandering-heron".to_string(),
        ..build_test_client_row()
    };
    let expected_text = "\
id                                           number  label          session                                       session_name
client-00000000-0000-0000-0000-000000000001  12      C-swift-otter  session-00000000-0000-0000-0000-000000000001  quiet-lake
client-00000000-0000-0000-0000-000000000001  12      C-swift-otter  session-00000000-0000-0000-0000-000000000001  wandering-heron
";
    assert_eq!(
        render_clients(
            &[build_test_client_row(), longer_session_name_client_row],
            OutputFormat::Table
        ),
        expected_text
    );
}

#[test]
fn empty_client_list_table_is_just_the_header() {
    assert_eq!(
        render_clients(&[], OutputFormat::Table),
        "id  number  label  session  session_name\n"
    );
}

#[test]
fn explain_of_an_empty_or_blank_action_name_is_none() {
    assert_eq!(render_action_explain("", OutputFormat::Json), None);
    assert_eq!(render_action_explain("   ", OutputFormat::Json), None);
}

// --- Debug dumps ---

/// One session's whole record: itself, one tab, one pane, and one client.
fn build_test_session_overview() -> SessionOverview {
    SessionOverview {
        session: build_test_session_discovery(),
        tabs: vec![build_test_tab_discovery()],
        panes: vec![build_test_pane_discovery()],
        clients: vec![build_test_client_discovery()],
        session_start: None,
    }
}

/// The session id every layout fixture below carries.
fn build_test_layout_session_id() -> SessionId {
    SessionId::from_uuid(build_test_uuid_with_suffix(1))
}

/// The tab id every layout fixture below carries.
fn build_test_layout_tab_id() -> TabId {
    TabId::from_uuid(build_test_uuid_with_suffix(2))
}

/// The client id every layout fixture below carries.
fn build_test_layout_client_id() -> ClientId {
    ClientId::from_uuid(build_test_uuid_with_suffix(3))
}

/// The first pane of every layout fixture below.
fn build_test_first_pane_id() -> PaneId {
    PaneId::from_uuid(build_test_uuid_with_suffix(4))
}

/// The second pane of every layout fixture below.
fn build_test_second_pane_id() -> PaneId {
    PaneId::from_uuid(build_test_uuid_with_suffix(5))
}

/// A layout of one session holding one tab with `layout_tree`, solved as
/// `solved_tabs`, viewed by one client focused on `focused_pane_id`.
fn build_test_session_layout(
    layout_tree: LayoutNode,
    solved_tabs: Vec<SolvedTab>,
    focused_pane_id: Option<PaneId>,
) -> SessionLayout {
    SessionLayout {
        session_id: build_test_layout_session_id(),
        session_name: "quiet-lake".to_string(),
        tabs: vec![TabLayout {
            tab_id: build_test_layout_tab_id(),
            tab_name: "editor".to_string(),
            tab_index: 0,
            layout_tree,
            solved_tabs,
        }],
        floating_panes: Vec::new(),
        clients: vec![ClientFocus {
            client_id: build_test_layout_client_id(),
            active_tab_id: build_test_layout_tab_id(),
            focused_pane_id,
        }],
    }
}

/// A left-right split of the two fixture panes.
fn build_test_horizontal_split() -> LayoutNode {
    LayoutNode::Split(SplitNode::with_equal_weights(
        SplitDirection::Horizontal,
        vec![
            LayoutNode::Pane(build_test_first_pane_id()),
            LayoutNode::Pane(build_test_second_pane_id()),
        ],
    ))
}

/// One client's tiled solve of [`build_test_horizontal_split`] over an 80x22 tab.
fn build_test_tiled_solve() -> SolvedTab {
    SolvedTab {
        client_id: build_test_layout_client_id(),
        viewport_size: Size {
            column_count: 80,
            row_count: 22,
        },
        layout_mode: LayoutMode::Tiled,
        pane_rects: vec![
            SolvedPane {
                pane_id: build_test_first_pane_id(),
                outer_rect: Rect::from_size_at_origin(Size {
                    column_count: 40,
                    row_count: 22,
                }),
            },
            SolvedPane {
                pane_id: build_test_second_pane_id(),
                outer_rect: Rect::from_origin_and_size(
                    Point { column: 40, row: 0 },
                    Size {
                        column_count: 40,
                        row_count: 22,
                    },
                ),
            },
        ],
        suppressed_pane_ids: Vec::new(),
        is_every_pane_suppressed: false,
        stack_headers: Vec::new(),
    }
}

#[test]
fn dump_state_table_prints_one_named_table_per_record_kind() {
    // Each section is its own table, and a blank line closes it.
    let expected_text = "\
sessions
id                                            name        created_at            clients  panes  started_by
session-00000000-0000-0000-0000-000000000001  quiet-lake  1970-01-01T00:20:34Z  1        3      -

tabs
id                                        session                                       name       index  active_pane                                panes
tab-00000000-0000-0000-0000-000000000001  session-00000000-0000-0000-0000-000000000001  amber-fox  1      pane-00000000-0000-0000-0000-000000000001  2

panes
id                                         tab                                       floating_pane  session                                       name  folder  cwd         command      state    focused_by
pane-00000000-0000-0000-0000-000000000001  tab-00000000-0000-0000-0000-000000000001  -              session-00000000-0000-0000-0000-000000000001  htop  ~       /home/user  htop --tree  running  1

clients
id                                           number  label          session                                       attached_at           viewport  pane_area  active_tab                                focused_pane  lock    origin  terminal_focus
client-00000000-0000-0000-0000-000000000001  12      C-swift-otter  session-00000000-0000-0000-0000-000000000001  1970-01-01T00:20:34Z  120x40    -          tab-00000000-0000-0000-0000-000000000001  -             normal  local   unreported

";
    assert_eq!(
        render_dump_state(&[build_test_session_overview()], OutputFormat::Table),
        expected_text
    );
}

#[test]
fn dump_state_table_with_no_sessions_prints_four_empty_tables() {
    let expected_text = "\
sessions
id  name  created_at  clients  panes  started_by

tabs
id  session  name  index  active_pane  panes

panes
id  tab  floating_pane  session  name  folder  cwd  command  state  focused_by

clients
id  number  label  session  attached_at  viewport  pane_area  active_tab  focused_pane  lock  origin  terminal_focus

";
    assert_eq!(render_dump_state(&[], OutputFormat::Table), expected_text);
}

#[test]
fn dump_state_table_prints_a_hidden_argument_as_it_was_given() {
    let hidden_session_overview = SessionOverview {
        panes: vec![PaneDiscovery {
            command_argv: Some(vec!["mysql".to_string(), "***".to_string()]),
            ..build_test_pane_discovery()
        }],
        ..build_test_session_overview()
    };

    assert_eq!(
        render_dump_state(&[hidden_session_overview], OutputFormat::Table),
        r#"sessions
id                                            name        created_at            clients  panes  started_by
session-00000000-0000-0000-0000-000000000001  quiet-lake  1970-01-01T00:20:34Z  1        3      -

tabs
id                                        session                                       name       index  active_pane                                panes
tab-00000000-0000-0000-0000-000000000001  session-00000000-0000-0000-0000-000000000001  amber-fox  1      pane-00000000-0000-0000-0000-000000000001  2

panes
id                                         tab                                       floating_pane  session                                       name  folder  cwd         command    state    focused_by
pane-00000000-0000-0000-0000-000000000001  tab-00000000-0000-0000-0000-000000000001  -              session-00000000-0000-0000-0000-000000000001  htop  ~       /home/user  mysql ***  running  1

clients
id                                           number  label          session                                       attached_at           viewport  pane_area  active_tab                                focused_pane  lock    origin  terminal_focus
client-00000000-0000-0000-0000-000000000001  12      C-swift-otter  session-00000000-0000-0000-0000-000000000001  1970-01-01T00:20:34Z  120x40    -          tab-00000000-0000-0000-0000-000000000001  -             normal  local   unreported

"#
    );
}

#[test]
fn dump_state_table_spans_every_session_given() {
    let second_session_overview = SessionOverview {
        session: SessionDiscovery {
            session_name: "wandering-heron".to_string(),
            ..build_test_session_discovery()
        },
        ..build_test_session_overview()
    };

    assert_eq!(
        render_dump_state(
            &[build_test_session_overview(), second_session_overview],
            OutputFormat::Table,
        ),
        r#"sessions
id                                            name             created_at            clients  panes  started_by
session-00000000-0000-0000-0000-000000000001  quiet-lake       1970-01-01T00:20:34Z  1        3      -
session-00000000-0000-0000-0000-000000000001  wandering-heron  1970-01-01T00:20:34Z  1        3      -

tabs
id                                        session                                       name       index  active_pane                                panes
tab-00000000-0000-0000-0000-000000000001  session-00000000-0000-0000-0000-000000000001  amber-fox  1      pane-00000000-0000-0000-0000-000000000001  2
tab-00000000-0000-0000-0000-000000000001  session-00000000-0000-0000-0000-000000000001  amber-fox  1      pane-00000000-0000-0000-0000-000000000001  2

panes
id                                         tab                                       floating_pane  session                                       name  folder  cwd         command      state    focused_by
pane-00000000-0000-0000-0000-000000000001  tab-00000000-0000-0000-0000-000000000001  -              session-00000000-0000-0000-0000-000000000001  htop  ~       /home/user  htop --tree  running  1
pane-00000000-0000-0000-0000-000000000001  tab-00000000-0000-0000-0000-000000000001  -              session-00000000-0000-0000-0000-000000000001  htop  ~       /home/user  htop --tree  running  1

clients
id                                           number  label          session                                       attached_at           viewport  pane_area  active_tab                                focused_pane  lock    origin  terminal_focus
client-00000000-0000-0000-0000-000000000001  12      C-swift-otter  session-00000000-0000-0000-0000-000000000001  1970-01-01T00:20:34Z  120x40    -          tab-00000000-0000-0000-0000-000000000001  -             normal  local   unreported
client-00000000-0000-0000-0000-000000000001  12      C-swift-otter  session-00000000-0000-0000-0000-000000000001  1970-01-01T00:20:34Z  120x40    -          tab-00000000-0000-0000-0000-000000000001  -             normal  local   unreported

"#
    );
}

#[test]
fn dump_state_json_is_an_array_of_whole_overviews() {
    let rendered_text = render_dump_state(&[build_test_session_overview()], OutputFormat::Json);
    let parsed_json: serde_json::Value =
        serde_json::from_str(&rendered_text).expect("the dump is JSON");

    assert_eq!(
        parsed_json,
        serde_json::json!([{
            "session": {
                "session_id": "session-00000000-0000-0000-0000-000000000001",
                "session_name": "quiet-lake",
                "created_at": "1970-01-01T00:20:34Z",
                "attached_client_ids": ["client-00000000-0000-0000-0000-000000000001"],
                "pane_count": 3,
              "started_by": null
            },
            "tabs": [{
                "tab_id": "tab-00000000-0000-0000-0000-000000000001",
                "session_id": "session-00000000-0000-0000-0000-000000000001",
                "tab_name": "amber-fox",
                "tab_index": 1,
                "active_pane_id": "pane-00000000-0000-0000-0000-000000000001",
                "pane_count": 2
            }],
            "panes": [{
                "pane_id": "pane-00000000-0000-0000-0000-000000000001",
                "tab_id": "tab-00000000-0000-0000-0000-000000000001",
                "floating_pane_id": null,
                "session_id": "session-00000000-0000-0000-0000-000000000001",
                "pane_name": "htop",
                "pane_folder": "~",
                "working_directory": "/home/user",
                "command_argv": ["htop", "--tree"],
                "lifecycle": "running",
                "focused_by_client_ids": ["client-00000000-0000-0000-0000-000000000001"]
            }],
            "clients": [{
                "client_id": "client-00000000-0000-0000-0000-000000000001",
                "client_number": 12,
                "label": "C-swift-otter",
                "session_id": "session-00000000-0000-0000-0000-000000000001",
                "attached_at": "1970-01-01T00:20:34Z",
                "viewport_size": { "column_count": 120, "row_count": 40 },
                "active_tab_id": "tab-00000000-0000-0000-0000-000000000001",
                "focused_pane_id": null,
                "lock_mode": "normal",
                "origin": "local",
                "terminal_focus": "unreported",
                "pane_area": null
            }]
        }])
    );
}

#[test]
fn dump_state_json_with_no_sessions_is_an_empty_array() {
    assert_eq!(render_dump_state(&[], OutputFormat::Json), "[]\n");
}

#[test]
fn dump_layout_table_shows_the_tree_the_solve_and_the_focus() {
    let expected_text = "\
session session-00000000-0000-0000-0000-000000000001 quiet-lake
  tab tab-00000000-0000-0000-0000-000000000002 editor index 0
    tree
      horizontal split
        pane pane-00000000-0000-0000-0000-000000000004, weight 1
        pane pane-00000000-0000-0000-0000-000000000005, weight 1
    client client-00000000-0000-0000-0000-000000000003 tiled viewport 80x22
      pane pane-00000000-0000-0000-0000-000000000004 rect 0,0 40x22
      pane pane-00000000-0000-0000-0000-000000000005 rect 40,0 40x22
  clients
    client-00000000-0000-0000-0000-000000000003 tab tab-00000000-0000-0000-0000-000000000002 focus pane-00000000-0000-0000-0000-000000000004
";
    let session_layout = build_test_session_layout(
        build_test_horizontal_split(),
        vec![build_test_tiled_solve()],
        Some(build_test_first_pane_id()),
    );

    assert_eq!(
        render_layouts(&[session_layout], OutputFormat::Table),
        expected_text
    );
}

#[test]
fn dump_layout_table_marks_a_tab_no_client_views() {
    let expected_text = "\
session session-00000000-0000-0000-0000-000000000001 quiet-lake
  tab tab-00000000-0000-0000-0000-000000000002 editor index 0
    tree
      pane pane-00000000-0000-0000-0000-000000000004
    no client views this tab
  clients
";
    let session_layout = SessionLayout {
        clients: Vec::new(),
        ..build_test_session_layout(
            LayoutNode::Pane(build_test_first_pane_id()),
            Vec::new(),
            None,
        )
    };

    assert_eq!(
        render_layouts(&[session_layout], OutputFormat::Table),
        expected_text
    );
}

#[test]
fn dump_layout_table_lists_the_panes_with_no_room() {
    let solved_tab = SolvedTab {
        pane_rects: vec![
            SolvedPane {
                pane_id: build_test_first_pane_id(),
                outer_rect: Rect::from_size_at_origin(Size {
                    column_count: 6,
                    row_count: 4,
                }),
            },
            SolvedPane {
                pane_id: build_test_second_pane_id(),
                outer_rect: Rect::build_empty_at_origin(),
            },
        ],
        suppressed_pane_ids: vec![build_test_second_pane_id()],
        viewport_size: Size {
            column_count: 6,
            row_count: 4,
        },
        ..build_test_tiled_solve()
    };
    let session_layout = build_test_session_layout(
        build_test_horizontal_split(),
        vec![solved_tab],
        Some(build_test_first_pane_id()),
    );

    let rendered_text = render_layouts(&[session_layout], OutputFormat::Table);

    assert_eq!(
        rendered_text,
        r#"session session-00000000-0000-0000-0000-000000000001 quiet-lake
  tab tab-00000000-0000-0000-0000-000000000002 editor index 0
    tree
      horizontal split
        pane pane-00000000-0000-0000-0000-000000000004, weight 1
        pane pane-00000000-0000-0000-0000-000000000005, weight 1
    client client-00000000-0000-0000-0000-000000000003 tiled viewport 6x4
      pane pane-00000000-0000-0000-0000-000000000004 rect 0,0 6x4
      pane pane-00000000-0000-0000-0000-000000000005 rect 0,0 0x0
      no room: pane-00000000-0000-0000-0000-000000000005
  clients
    client-00000000-0000-0000-0000-000000000003 tab tab-00000000-0000-0000-0000-000000000002 focus pane-00000000-0000-0000-0000-000000000004
"#
    );
}

#[test]
fn dump_layout_table_says_when_no_pane_has_room() {
    let solved_tab = SolvedTab {
        pane_rects: vec![SolvedPane {
            pane_id: build_test_first_pane_id(),
            outer_rect: Rect::build_empty_at_origin(),
        }],
        suppressed_pane_ids: vec![build_test_first_pane_id()],
        is_every_pane_suppressed: true,
        viewport_size: Size {
            column_count: 3,
            row_count: 3,
        },
        ..build_test_tiled_solve()
    };
    let session_layout = build_test_session_layout(
        LayoutNode::Pane(build_test_first_pane_id()),
        vec![solved_tab],
        Some(build_test_first_pane_id()),
    );

    let rendered_text = render_layouts(&[session_layout], OutputFormat::Table);

    assert_eq!(
        rendered_text,
        r#"session session-00000000-0000-0000-0000-000000000001 quiet-lake
  tab tab-00000000-0000-0000-0000-000000000002 editor index 0
    tree
      pane pane-00000000-0000-0000-0000-000000000004
    client client-00000000-0000-0000-0000-000000000003 tiled viewport 3x3
      pane pane-00000000-0000-0000-0000-000000000004 rect 0,0 0x0
      no room: pane-00000000-0000-0000-0000-000000000004
      no room for any pane
  clients
    client-00000000-0000-0000-0000-000000000003 tab tab-00000000-0000-0000-0000-000000000002 focus pane-00000000-0000-0000-0000-000000000004
"#
    );
}

#[test]
fn dump_layout_table_shows_a_stack_with_its_collapsed_member_and_header() {
    let expected_text = "\
session session-00000000-0000-0000-0000-000000000001 quiet-lake
  tab tab-00000000-0000-0000-0000-000000000002 editor index 0
    tree
      stacked split, active member 0
        pane pane-00000000-0000-0000-0000-000000000004, weight 1
        pane pane-00000000-0000-0000-0000-000000000005, weight 1 (collapsed)
    client client-00000000-0000-0000-0000-000000000003 tiled viewport 80x22
      pane pane-00000000-0000-0000-0000-000000000004 rect 0,0 80x21
      pane pane-00000000-0000-0000-0000-000000000005 rect 0,21 80x1
      stack header pane-00000000-0000-0000-0000-000000000005 rect 0,21 80x1 [2/2]
  clients
    client-00000000-0000-0000-0000-000000000003 tab tab-00000000-0000-0000-0000-000000000002 focus pane-00000000-0000-0000-0000-000000000004
";
    let solved_tab = SolvedTab {
        pane_rects: vec![
            SolvedPane {
                pane_id: build_test_first_pane_id(),
                outer_rect: Rect::from_size_at_origin(Size {
                    column_count: 80,
                    row_count: 21,
                }),
            },
            SolvedPane {
                pane_id: build_test_second_pane_id(),
                outer_rect: Rect::from_origin_and_size(
                    Point { column: 0, row: 21 },
                    Size {
                        column_count: 80,
                        row_count: 1,
                    },
                ),
            },
        ],
        stack_headers: vec![StackHeader {
            pane_id: build_test_second_pane_id(),
            header_rect: Rect::from_origin_and_size(
                Point { column: 0, row: 21 },
                Size {
                    column_count: 80,
                    row_count: 1,
                },
            ),
            member_index: 1,
            member_count: 2,
        }],
        ..build_test_tiled_solve()
    };
    let stacked_split = LayoutNode::Split(SplitNode::from_stacked_pane_ids(
        vec![build_test_first_pane_id(), build_test_second_pane_id()],
        0,
    ));
    let session_layout = build_test_session_layout(
        stacked_split,
        vec![solved_tab],
        Some(build_test_first_pane_id()),
    );

    assert_eq!(
        render_layouts(&[session_layout], OutputFormat::Table),
        expected_text
    );
}

#[test]
fn dump_layout_table_marks_every_member_but_the_active_one() {
    // `active_child_index` alone decides the mark. An index past the last
    // child names the last child active, and member 0 is the collapsed one.
    let stacked_split = LayoutNode::Split(SplitNode {
        direction: SplitDirection::Stacked,
        children: vec![
            LayoutNode::Pane(build_test_first_pane_id()),
            LayoutNode::Pane(build_test_second_pane_id()),
        ],
        weights: vec![SizeWeight::default(), SizeWeight::default()],
        active_child_index: 9,
    });
    let session_layout = build_test_session_layout(stacked_split, Vec::new(), None);

    let rendered_text = render_layouts(&[session_layout], OutputFormat::Table);

    assert_eq!(
        rendered_text,
        r#"session session-00000000-0000-0000-0000-000000000001 quiet-lake
  tab tab-00000000-0000-0000-0000-000000000002 editor index 0
    tree
      stacked split, active member 9
        pane pane-00000000-0000-0000-0000-000000000004, weight 1 (collapsed)
        pane pane-00000000-0000-0000-0000-000000000005, weight 1
    no client views this tab
  clients
    client-00000000-0000-0000-0000-000000000003 tab tab-00000000-0000-0000-0000-000000000002 focus -
"#
    );
}

#[test]
fn dump_layout_table_shows_a_vertical_split_by_name() {
    let vertical_split = LayoutNode::Split(SplitNode::with_equal_weights(
        SplitDirection::Vertical,
        vec![
            LayoutNode::Pane(build_test_first_pane_id()),
            LayoutNode::Pane(build_test_second_pane_id()),
        ],
    ));
    let session_layout = build_test_session_layout(vertical_split, Vec::new(), None);

    let rendered_text = render_layouts(&[session_layout], OutputFormat::Table);

    assert_eq!(
        rendered_text,
        r#"session session-00000000-0000-0000-0000-000000000001 quiet-lake
  tab tab-00000000-0000-0000-0000-000000000002 editor index 0
    tree
      vertical split
        pane pane-00000000-0000-0000-0000-000000000004, weight 1
        pane pane-00000000-0000-0000-0000-000000000005, weight 1
    no client views this tab
  clients
    client-00000000-0000-0000-0000-000000000003 tab tab-00000000-0000-0000-0000-000000000002 focus -
"#
    );
}

#[test]
fn dump_layout_table_shows_a_fullscreen_client_and_its_pane() {
    let solved_tab = SolvedTab {
        layout_mode: LayoutMode::Fullscreen {
            focused_pane_id: build_test_second_pane_id(),
        },
        ..build_test_tiled_solve()
    };
    let session_layout = build_test_session_layout(
        build_test_horizontal_split(),
        vec![solved_tab],
        Some(build_test_second_pane_id()),
    );

    let rendered_text = render_layouts(&[session_layout], OutputFormat::Table);

    assert_eq!(
        rendered_text,
        r#"session session-00000000-0000-0000-0000-000000000001 quiet-lake
  tab tab-00000000-0000-0000-0000-000000000002 editor index 0
    tree
      horizontal split
        pane pane-00000000-0000-0000-0000-000000000004, weight 1
        pane pane-00000000-0000-0000-0000-000000000005, weight 1
    client client-00000000-0000-0000-0000-000000000003 fullscreen pane-00000000-0000-0000-0000-000000000005 viewport 80x22
      pane pane-00000000-0000-0000-0000-000000000004 rect 0,0 40x22
      pane pane-00000000-0000-0000-0000-000000000005 rect 40,0 40x22
  clients
    client-00000000-0000-0000-0000-000000000003 tab tab-00000000-0000-0000-0000-000000000002 focus pane-00000000-0000-0000-0000-000000000005
"#
    );
}

#[test]
fn dump_layout_table_shows_a_dash_for_a_client_that_has_focused_nothing() {
    let session_layout = build_test_session_layout(
        LayoutNode::Pane(build_test_first_pane_id()),
        Vec::new(),
        None,
    );

    let rendered_text = render_layouts(&[session_layout], OutputFormat::Table);

    assert_eq!(
        rendered_text,
        r#"session session-00000000-0000-0000-0000-000000000001 quiet-lake
  tab tab-00000000-0000-0000-0000-000000000002 editor index 0
    tree
      pane pane-00000000-0000-0000-0000-000000000004
    no client views this tab
  clients
    client-00000000-0000-0000-0000-000000000003 tab tab-00000000-0000-0000-0000-000000000002 focus -
"#
    );
}

#[test]
fn dump_layout_table_renders_a_split_with_no_children_as_the_split_alone() {
    let expected_text = "\
session session-00000000-0000-0000-0000-000000000001 quiet-lake
  tab tab-00000000-0000-0000-0000-000000000002 editor index 0
    tree
      horizontal split
    no client views this tab
  clients
";
    let empty_split = LayoutNode::Split(SplitNode {
        direction: SplitDirection::Horizontal,
        children: Vec::new(),
        weights: Vec::new(),
        active_child_index: 0,
    });
    let session_layout = SessionLayout {
        clients: Vec::new(),
        ..build_test_session_layout(empty_split, Vec::new(), None)
    };

    assert_eq!(
        render_layouts(&[session_layout], OutputFormat::Table),
        expected_text
    );
}

#[test]
fn dump_layout_table_renders_a_session_with_no_tabs_as_its_name_and_no_clients() {
    let expected_text = "\
session session-00000000-0000-0000-0000-000000000001 quiet-lake
  clients
";
    let session_layout = SessionLayout {
        session_id: build_test_layout_session_id(),
        session_name: "quiet-lake".to_string(),
        tabs: Vec::new(),
        floating_panes: Vec::new(),
        clients: Vec::new(),
    };

    assert_eq!(
        render_layouts(&[session_layout], OutputFormat::Table),
        expected_text
    );
}

#[test]
fn dump_layout_table_of_no_sessions_is_empty() {
    assert_eq!(render_layouts(&[], OutputFormat::Table), "");
}

#[test]
fn dump_layout_table_renders_every_session_given() {
    let first_session_layout = build_test_session_layout(
        LayoutNode::Pane(build_test_first_pane_id()),
        Vec::new(),
        None,
    );
    let second_session_layout = SessionLayout {
        session_name: "amber-fox".to_string(),
        ..build_test_session_layout(
            LayoutNode::Pane(build_test_second_pane_id()),
            Vec::new(),
            None,
        )
    };

    assert_eq!(
        render_layouts(
            &[first_session_layout, second_session_layout],
            OutputFormat::Table,
        ),
        r#"session session-00000000-0000-0000-0000-000000000001 quiet-lake
  tab tab-00000000-0000-0000-0000-000000000002 editor index 0
    tree
      pane pane-00000000-0000-0000-0000-000000000004
    no client views this tab
  clients
    client-00000000-0000-0000-0000-000000000003 tab tab-00000000-0000-0000-0000-000000000002 focus -
session session-00000000-0000-0000-0000-000000000001 amber-fox
  tab tab-00000000-0000-0000-0000-000000000002 editor index 0
    tree
      pane pane-00000000-0000-0000-0000-000000000005
    no client views this tab
  clients
    client-00000000-0000-0000-0000-000000000003 tab tab-00000000-0000-0000-0000-000000000002 focus -
"#
    );
}

#[test]
fn dump_layout_json_is_an_array_of_whole_layouts() {
    let session_layout = build_test_session_layout(
        LayoutNode::Pane(build_test_first_pane_id()),
        vec![SolvedTab {
            pane_rects: vec![SolvedPane {
                pane_id: build_test_first_pane_id(),
                outer_rect: Rect::from_size_at_origin(Size {
                    column_count: 80,
                    row_count: 22,
                }),
            }],
            ..build_test_tiled_solve()
        }],
        Some(build_test_first_pane_id()),
    );

    let rendered_text = render_layouts(&[session_layout], OutputFormat::Json);
    let parsed_json: serde_json::Value =
        serde_json::from_str(&rendered_text).expect("the dump is JSON");

    assert_eq!(
        parsed_json,
        serde_json::json!([{
            "session_id": "session-00000000-0000-0000-0000-000000000001",
            "session_name": "quiet-lake",
            "tabs": [{
                "tab_id": "tab-00000000-0000-0000-0000-000000000002",
                "tab_name": "editor",
                "tab_index": 0,
                "layout_tree": {
                    "node": "pane",
                    "pane_id": "pane-00000000-0000-0000-0000-000000000004",
                    "is_collapsed": false
                },
                "solved_tabs": [{
                    "client_id": "client-00000000-0000-0000-0000-000000000003",
                    "viewport_size": { "column_count": 80, "row_count": 22 },
                    "layout_mode": "tiled",
                    "pane_rects": [{
                        "pane_id": "pane-00000000-0000-0000-0000-000000000004",
                        "outer_rect": {
                            "origin": { "column": 0, "row": 0 },
                            "size": { "column_count": 80, "row_count": 22 }
                        }
                    }],
                    "suppressed_pane_ids": [],
                    "is_every_pane_suppressed": false,
                    "stack_headers": []
                }]
            }],
            "floating_panes": [],
            "clients": [{
                "client_id": "client-00000000-0000-0000-0000-000000000003",
                "active_tab_id": "tab-00000000-0000-0000-0000-000000000002",
                "focused_pane_id": "pane-00000000-0000-0000-0000-000000000004"
            }]
        }])
    );
}

/// The pane of the floating pane of the layout fixtures below that asks for
/// `60%` by `60%`.
fn build_test_percent_pane_id() -> PaneId {
    PaneId::from_uuid(build_test_uuid_with_suffix(6))
}

/// The second client of the floating pane fixtures below.
fn build_test_second_layout_client_id() -> ClientId {
    ClientId::from_uuid(build_test_uuid_with_suffix(7))
}

/// The first pane of the floating pane of the layout fixtures below that asks
/// for `30` columns by `50%`.
fn build_test_cells_first_pane_id() -> PaneId {
    PaneId::from_uuid(build_test_uuid_with_suffix(8))
}

/// The second pane of the floating pane of the layout fixtures below that asks
/// for `30` columns by `50%`.
fn build_test_cells_second_pane_id() -> PaneId {
    PaneId::from_uuid(build_test_uuid_with_suffix(10))
}

/// Two floating panes whose views carry every visibility and every position:
/// the `60%` floating pane, holding one pane, drawn at the back by the fixture
/// client at the default placement and minimized by the second client, which
/// pinned it; the `30`-column floating pane, holding two panes, drawn on top by
/// the fixture client, moved, and minimized by the second client at the
/// default placement.
fn build_test_floating_pane_layouts() -> Vec<FloatingPaneLayout> {
    let sixty_percent =
        FloatingPaneDimension::Percent(AxisPercent::try_from(60).expect("1 to 100"));
    vec![
        FloatingPaneLayout {
            floating_pane_id: build_test_floating_pane_id(11),
            layout_tree: LayoutNode::Pane(build_test_percent_pane_id()),
            desired_size: FloatingPaneSize {
                width: sixty_percent,
                height: sixty_percent,
            },
            solved_size: Size {
                column_count: 48,
                row_count: 13,
            },
            client_views: vec![
                FloatingPaneClientView {
                    client_id: build_test_layout_client_id(),
                    position: FloatingPanePosition::Default,
                    visibility: FloatingPaneVisibility::Drawn {
                        top_left_cell: Point { column: 16, row: 4 },
                        layer_index: 0,
                    },
                },
                FloatingPaneClientView {
                    client_id: build_test_second_layout_client_id(),
                    position: FloatingPanePosition::Pinned(Point { column: 20, row: 5 }),
                    visibility: FloatingPaneVisibility::Minimized,
                },
            ],
        },
        FloatingPaneLayout {
            floating_pane_id: build_test_floating_pane_id(12),
            layout_tree: LayoutNode::Split(SplitNode::with_equal_weights(
                SplitDirection::Vertical,
                vec![
                    LayoutNode::Pane(build_test_cells_first_pane_id()),
                    LayoutNode::Pane(build_test_cells_second_pane_id()),
                ],
            )),
            desired_size: FloatingPaneSize {
                width: FloatingPaneDimension::Cells(
                    std::num::NonZeroU16::new(30).expect("not zero"),
                ),
                height: FloatingPaneDimension::Percent(
                    AxisPercent::try_from(50).expect("1 to 100"),
                ),
            },
            solved_size: Size {
                column_count: 30,
                row_count: 11,
            },
            client_views: vec![
                FloatingPaneClientView {
                    client_id: build_test_layout_client_id(),
                    position: FloatingPanePosition::Moved(Point { column: 2, row: 1 }),
                    visibility: FloatingPaneVisibility::Drawn {
                        top_left_cell: Point { column: 2, row: 1 },
                        layer_index: 1,
                    },
                },
                FloatingPaneClientView {
                    client_id: build_test_second_layout_client_id(),
                    position: FloatingPanePosition::Default,
                    visibility: FloatingPaneVisibility::Minimized,
                },
            ],
        },
    ]
}

/// One session with one tab no client views, the floating panes of
/// [`build_test_floating_pane_layouts`], and the fixture client focused on
/// the first pane of the `30`-column floating pane.
fn build_test_floating_session_layout() -> SessionLayout {
    SessionLayout {
        floating_panes: build_test_floating_pane_layouts(),
        ..build_test_session_layout(
            LayoutNode::Pane(build_test_first_pane_id()),
            Vec::new(),
            Some(build_test_cells_first_pane_id()),
        )
    }
}

#[test]
fn dump_layout_table_lists_each_floating_pane_and_each_client_view_after_the_tabs() {
    let expected_text = "\
session session-00000000-0000-0000-0000-000000000001 quiet-lake
  tab tab-00000000-0000-0000-0000-000000000002 editor index 0
    tree
      pane pane-00000000-0000-0000-0000-000000000004
    no client views this tab
  floating panes
    floating-pane-00000000-0000-0000-0000-000000000011 pane pane-00000000-0000-0000-0000-000000000006 asks 60%x60% size 48x13
      tree
        pane pane-00000000-0000-0000-0000-000000000006
      client client-00000000-0000-0000-0000-000000000003 rect 16,4 48x13 layer 0 position default
      client client-00000000-0000-0000-0000-000000000007 minimized position pinned 20,5
    floating-pane-00000000-0000-0000-0000-000000000012 panes pane-00000000-0000-0000-0000-000000000008, pane-00000000-0000-0000-0000-000000000010 asks 30x50% size 30x11
      tree
        vertical split
          pane pane-00000000-0000-0000-0000-000000000008, weight 1
          pane pane-00000000-0000-0000-0000-000000000010, weight 1
      client client-00000000-0000-0000-0000-000000000003 rect 2,1 30x11 layer 1 position moved 2,1
      client client-00000000-0000-0000-0000-000000000007 minimized position default
  clients
    client-00000000-0000-0000-0000-000000000003 tab tab-00000000-0000-0000-0000-000000000002 focus pane-00000000-0000-0000-0000-000000000008
";

    assert_eq!(
        render_layouts(&[build_test_floating_session_layout()], OutputFormat::Table),
        expected_text
    );
}

#[test]
fn dump_layout_table_prints_a_floating_pane_no_client_views_as_its_pane_line_alone() {
    let expected_text = "\
session session-00000000-0000-0000-0000-000000000001 quiet-lake
  tab tab-00000000-0000-0000-0000-000000000002 editor index 0
    tree
      pane pane-00000000-0000-0000-0000-000000000004
    no client views this tab
  floating panes
    floating-pane-00000000-0000-0000-0000-000000000011 pane pane-00000000-0000-0000-0000-000000000006 asks 60%x60% size 48x13
      tree
        pane pane-00000000-0000-0000-0000-000000000006
  clients
";
    let mut floating_pane_layouts = build_test_floating_pane_layouts();
    floating_pane_layouts.truncate(1);
    floating_pane_layouts[0].client_views.clear();
    let session_layout = SessionLayout {
        floating_panes: floating_pane_layouts,
        clients: Vec::new(),
        ..build_test_floating_session_layout()
    };

    assert_eq!(
        render_layouts(&[session_layout], OutputFormat::Table),
        expected_text
    );
}

#[test]
fn dump_layout_json_carries_each_floating_pane_its_split_tree_and_each_client_view() {
    let rendered_text = render_layouts(&[build_test_floating_session_layout()], OutputFormat::Json);
    let parsed_json: serde_json::Value =
        serde_json::from_str(&rendered_text).expect("the dump is JSON");

    assert_eq!(
        parsed_json,
        serde_json::json!([{
            "session_id": "session-00000000-0000-0000-0000-000000000001",
            "session_name": "quiet-lake",
            "tabs": [{
                "tab_id": "tab-00000000-0000-0000-0000-000000000002",
                "tab_name": "editor",
                "tab_index": 0,
                "layout_tree": {
                    "node": "pane",
                    "pane_id": "pane-00000000-0000-0000-0000-000000000004",
                    "is_collapsed": false
                },
                "solved_tabs": []
            }],
            "floating_panes": [
                {
                    "floating_pane_id": "floating-pane-00000000-0000-0000-0000-000000000011",
                    "pane_ids": ["pane-00000000-0000-0000-0000-000000000006"],
                    "layout_tree": {
                        "node": "pane",
                        "pane_id": "pane-00000000-0000-0000-0000-000000000006",
                        "is_collapsed": false
                    },
                    "desired_size": { "width": "60%", "height": "60%" },
                    "solved_size": { "column_count": 48, "row_count": 13 },
                    "client_views": [
                        {
                            "client_id": "client-00000000-0000-0000-0000-000000000003",
                            "position": "default",
                            "visibility": "drawn",
                            "top_left_cell": { "column": 16, "row": 4 },
                            "layer_index": 0
                        },
                        {
                            "client_id": "client-00000000-0000-0000-0000-000000000007",
                            "position": "pinned",
                            "stored_cell": { "column": 20, "row": 5 },
                            "visibility": "minimized"
                        }
                    ]
                },
                {
                    "floating_pane_id": "floating-pane-00000000-0000-0000-0000-000000000012",
                    "pane_ids": [
                        "pane-00000000-0000-0000-0000-000000000008",
                        "pane-00000000-0000-0000-0000-000000000010"
                    ],
                    "layout_tree": {
                        "node": "split",
                        "split_direction": "vertical",
                        "active_child_index": null,
                        "weights": ["weight 1", "weight 1"],
                        "is_collapsed": false,
                        "children": [
                            {
                                "node": "pane",
                                "pane_id": "pane-00000000-0000-0000-0000-000000000008",
                                "is_collapsed": false
                            },
                            {
                                "node": "pane",
                                "pane_id": "pane-00000000-0000-0000-0000-000000000010",
                                "is_collapsed": false
                            }
                        ]
                    },
                    "desired_size": { "width": "30", "height": "50%" },
                    "solved_size": { "column_count": 30, "row_count": 11 },
                    "client_views": [
                        {
                            "client_id": "client-00000000-0000-0000-0000-000000000003",
                            "position": "moved",
                            "stored_cell": { "column": 2, "row": 1 },
                            "visibility": "drawn",
                            "top_left_cell": { "column": 2, "row": 1 },
                            "layer_index": 1
                        },
                        {
                            "client_id": "client-00000000-0000-0000-0000-000000000007",
                            "position": "default",
                            "visibility": "minimized"
                        }
                    ]
                }
            ],
            "clients": [{
                "client_id": "client-00000000-0000-0000-0000-000000000003",
                "active_tab_id": "tab-00000000-0000-0000-0000-000000000002",
                "focused_pane_id": "pane-00000000-0000-0000-0000-000000000008"
            }]
        }])
    );
}

#[test]
fn dump_layout_json_names_each_split_and_marks_a_collapsed_stack_member() {
    let nested_layout_tree = LayoutNode::Split(SplitNode::with_equal_weights(
        SplitDirection::Horizontal,
        vec![
            LayoutNode::Pane(build_test_first_pane_id()),
            LayoutNode::Split(SplitNode::from_stacked_pane_ids(
                vec![
                    build_test_second_pane_id(),
                    PaneId::from_uuid(build_test_uuid_with_suffix(6)),
                ],
                0,
            )),
        ],
    ));
    let solved_tab = SolvedTab {
        stack_headers: vec![StackHeader {
            pane_id: PaneId::from_uuid(build_test_uuid_with_suffix(6)),
            header_rect: Rect::from_origin_and_size(
                Point {
                    column: 40,
                    row: 21,
                },
                Size {
                    column_count: 40,
                    row_count: 1,
                },
            ),
            member_index: 1,
            member_count: 2,
        }],
        ..build_test_tiled_solve()
    };
    let session_layout = build_test_session_layout(nested_layout_tree, vec![solved_tab], None);

    let parsed_json: serde_json::Value =
        serde_json::from_str(&render_layouts(&[session_layout], OutputFormat::Json))
            .expect("the dump is JSON");

    assert_eq!(
        parsed_json[0]["tabs"][0]["layout_tree"],
        serde_json::json!({
            "node": "split",
            "split_direction": "horizontal",
            "active_child_index": null,
            "weights": ["weight 1", "weight 1"],
            "is_collapsed": false,
            "children": [
                {
                    "node": "pane",
                    "pane_id": "pane-00000000-0000-0000-0000-000000000004",
                    "is_collapsed": false
                },
                {
                    "node": "split",
                    "split_direction": "stacked",
                    "active_child_index": 0,
                    "weights": ["weight 1", "weight 1"],
                    "is_collapsed": false,
                    "children": [
                        {
                            "node": "pane",
                            "pane_id": "pane-00000000-0000-0000-0000-000000000005",
                            "is_collapsed": false
                        },
                        {
                            "node": "pane",
                            "pane_id": "pane-00000000-0000-0000-0000-000000000006",
                            "is_collapsed": true
                        }
                    ]
                }
            ]
        })
    );
    assert_eq!(
        parsed_json[0]["tabs"][0]["solved_tabs"][0]["stack_headers"],
        serde_json::json!([{
            "pane_id": "pane-00000000-0000-0000-0000-000000000006",
            "header_rect": {
                "origin": { "column": 40, "row": 21 },
                "size": { "column_count": 40, "row_count": 1 }
            },
            "member_index": 1,
            "member_count": 2
        }])
    );
}

/// A horizontal split of the panes `pane_ids`, each sized by the weight at
/// the same index of `weights`.
fn build_test_weighted_split(pane_ids: Vec<PaneId>, weights: Vec<SizeWeight>) -> LayoutNode {
    LayoutNode::Split(SplitNode {
        direction: SplitDirection::Horizontal,
        children: pane_ids.into_iter().map(LayoutNode::Pane).collect(),
        weights,
        active_child_index: 0,
    })
}

#[test]
fn dump_layout_prints_each_child_weight_in_layout_file_words_in_the_table_and_json() {
    let weighted_split = build_test_weighted_split(
        vec![
            build_test_first_pane_id(),
            build_test_second_pane_id(),
            PaneId::from_uuid(build_test_uuid_with_suffix(6)),
        ],
        vec![
            SizeWeight {
                primary_constraint: SizeConstraint::Flex(2),
                minimum_cell_count: Some(10),
                preferred_cell_count: None,
                resize_offset_parts_per_million: 62_500,
            },
            SizeWeight::from_primary_constraint(SizeConstraint::Fixed(30)),
            SizeWeight {
                primary_constraint: SizeConstraint::Percent(60),
                minimum_cell_count: None,
                preferred_cell_count: Some(20),
                resize_offset_parts_per_million: -31_250,
            },
        ],
    );
    let session_layout = SessionLayout {
        clients: Vec::new(),
        ..build_test_session_layout(weighted_split, Vec::new(), None)
    };

    let rendered_table = render_layouts(std::slice::from_ref(&session_layout), OutputFormat::Table);
    let parsed_json: serde_json::Value =
        serde_json::from_str(&render_layouts(&[session_layout], OutputFormat::Json))
            .expect("the dump is JSON");

    assert_eq!(
        rendered_table,
        "\
session session-00000000-0000-0000-0000-000000000001 quiet-lake
  tab tab-00000000-0000-0000-0000-000000000002 editor index 0
    tree
      horizontal split
        pane pane-00000000-0000-0000-0000-000000000004, weight 2 min 10 resize +6.25%
        pane pane-00000000-0000-0000-0000-000000000005, size 30
        pane pane-00000000-0000-0000-0000-000000000006, size 60% preferred 20 resize -3.125%
    no client views this tab
  clients
"
    );
    assert_eq!(
        parsed_json[0]["tabs"][0]["layout_tree"]["weights"],
        serde_json::json!([
            "weight 2 min 10 resize +6.25%",
            "size 30",
            "size 60% preferred 20 resize -3.125%"
        ])
    );
}

#[test]
fn dump_layout_prints_a_floor_or_target_that_is_the_whole_constraint_alone() {
    let weighted_split = build_test_weighted_split(
        vec![build_test_first_pane_id(), build_test_second_pane_id()],
        vec![
            SizeWeight::from_primary_constraint(SizeConstraint::Minimum(10)),
            SizeWeight {
                primary_constraint: SizeConstraint::Preferred(20),
                minimum_cell_count: Some(5),
                preferred_cell_count: None,
                resize_offset_parts_per_million: 0,
            },
        ],
    );
    let session_layout = build_test_session_layout(weighted_split, Vec::new(), None);

    let parsed_json: serde_json::Value =
        serde_json::from_str(&render_layouts(&[session_layout], OutputFormat::Json))
            .expect("the dump is JSON");

    assert_eq!(
        parsed_json[0]["tabs"][0]["layout_tree"]["weights"],
        serde_json::json!(["min 10", "preferred 20 min 5"])
    );
}

#[test]
fn dump_layout_names_a_split_whose_weights_do_not_number_one_per_child() {
    let extra_weight_split = build_test_weighted_split(
        vec![build_test_first_pane_id(), build_test_second_pane_id()],
        vec![
            SizeWeight::from_primary_constraint(SizeConstraint::Flex(2)),
            SizeWeight::default(),
            SizeWeight::from_primary_constraint(SizeConstraint::Fixed(7)),
        ],
    );
    let missing_weight_split = build_test_weighted_split(
        vec![build_test_first_pane_id(), build_test_second_pane_id()],
        vec![SizeWeight::from_primary_constraint(SizeConstraint::Flex(2))],
    );

    let extra_weight_layout = SessionLayout {
        clients: Vec::new(),
        ..build_test_session_layout(extra_weight_split, Vec::new(), None)
    };
    let missing_weight_layout = SessionLayout {
        clients: Vec::new(),
        ..build_test_session_layout(missing_weight_split, Vec::new(), None)
    };
    let extra_weight_json: serde_json::Value = serde_json::from_str(&render_layouts(
        std::slice::from_ref(&extra_weight_layout),
        OutputFormat::Json,
    ))
    .expect("the dump is JSON");

    assert_eq!(
        render_layouts(&[extra_weight_layout], OutputFormat::Table),
        "\
session session-00000000-0000-0000-0000-000000000001 quiet-lake
  tab tab-00000000-0000-0000-0000-000000000002 editor index 0
    tree
      horizontal split, 3 weights for 2 children
        pane pane-00000000-0000-0000-0000-000000000004, weight 2
        pane pane-00000000-0000-0000-0000-000000000005, weight 1
    no client views this tab
  clients
"
    );
    assert_eq!(
        extra_weight_json[0]["tabs"][0]["layout_tree"]["weights"],
        serde_json::json!(["weight 2", "weight 1", "size 7"])
    );
    assert_eq!(
        render_layouts(&[missing_weight_layout], OutputFormat::Table),
        "\
session session-00000000-0000-0000-0000-000000000001 quiet-lake
  tab tab-00000000-0000-0000-0000-000000000002 editor index 0
    tree
      horizontal split, 1 weight for 2 children
        pane pane-00000000-0000-0000-0000-000000000004, weight 2
        pane pane-00000000-0000-0000-0000-000000000005
    no client views this tab
  clients
"
    );
}

#[test]
fn dump_layout_json_names_a_fullscreen_client_its_pane_and_the_panes_with_no_room() {
    let solved_tab = SolvedTab {
        layout_mode: LayoutMode::Fullscreen {
            focused_pane_id: build_test_second_pane_id(),
        },
        suppressed_pane_ids: vec![build_test_first_pane_id()],
        is_every_pane_suppressed: true,
        ..build_test_tiled_solve()
    };
    let session_layout = build_test_session_layout(
        build_test_horizontal_split(),
        vec![solved_tab],
        Some(build_test_second_pane_id()),
    );

    let parsed_json: serde_json::Value =
        serde_json::from_str(&render_layouts(&[session_layout], OutputFormat::Json))
            .expect("the dump is JSON");
    let solved_tab_json = &parsed_json[0]["tabs"][0]["solved_tabs"][0];

    assert_eq!(
        solved_tab_json["layout_mode"],
        serde_json::json!("fullscreen")
    );
    assert_eq!(
        solved_tab_json["fullscreen_pane_id"],
        serde_json::json!("pane-00000000-0000-0000-0000-000000000005")
    );
    assert_eq!(
        solved_tab_json["suppressed_pane_ids"],
        serde_json::json!(["pane-00000000-0000-0000-0000-000000000004"])
    );
    assert_eq!(
        solved_tab_json["is_every_pane_suppressed"],
        serde_json::json!(true)
    );
}

#[test]
fn dump_layout_json_of_no_sessions_is_an_empty_array() {
    assert_eq!(render_layouts(&[], OutputFormat::Json), "[]\n");
}

// --- debug events ---

/// One session's remembered events, over the fixed ids the layout fixtures use.
fn build_session_events(recent_events: Vec<RecentEvent>) -> SessionEvents {
    SessionEvents {
        session_id: build_test_layout_session_id(),
        session_name: "quiet-lake".to_string(),
        recent_events,
    }
}

/// The record a `PaneCreated` for the first pane of the fixture tab makes.
fn build_pane_created_event() -> RecentEvent {
    recent_event::record_event(
        &Event::PaneCreated(PaneCreated {
            pane_id: build_test_first_pane_id(),
            tab_id: Some(build_test_layout_tab_id()),
        }),
        build_fixed_test_time(),
    )
}

#[test]
fn debug_events_table_shows_when_what_and_which_ids() {
    let expected_text = "\
session                                       name        at                    event        ids
session-00000000-0000-0000-0000-000000000001  quiet-lake  1970-01-01T00:20:34Z  PaneCreated  tab-00000000-0000-0000-0000-000000000002 pane-00000000-0000-0000-0000-000000000004
session-00000000-0000-0000-0000-000000000001  quiet-lake  1970-01-01T00:20:34Z  Quit         -
";
    let rendered_text = render_recent_events(
        &[build_session_events(vec![
            build_pane_created_event(),
            recent_event::record_event(&Event::Quit(QuitCause::Requested), build_fixed_test_time()),
        ])],
        OutputFormat::Table,
    );

    assert_eq!(rendered_text, expected_text);
}

#[test]
fn debug_events_table_of_a_session_that_remembers_nothing_is_the_header_alone() {
    assert_eq!(
        render_recent_events(&[build_session_events(Vec::new())], OutputFormat::Table),
        "session  name  at  event  ids\n"
    );
}

#[test]
fn debug_events_table_tells_two_sessions_sharing_a_name_apart() {
    let second_session_events = SessionEvents {
        session_id: SessionId::from_uuid(build_test_uuid_with_suffix(9)),
        session_name: "quiet-lake".to_string(),
        recent_events: vec![recent_event::record_event(
            &Event::Restarting,
            build_fixed_test_time(),
        )],
    };

    let rendered_text = render_recent_events(
        &[
            build_session_events(vec![build_pane_created_event()]),
            second_session_events,
        ],
        OutputFormat::Table,
    );

    assert_eq!(
        rendered_text,
        "\
session                                       name        at                    event        ids
session-00000000-0000-0000-0000-000000000001  quiet-lake  1970-01-01T00:20:34Z  PaneCreated  tab-00000000-0000-0000-0000-000000000002 pane-00000000-0000-0000-0000-000000000004
session-00000000-0000-0000-0000-000000000009  quiet-lake  1970-01-01T00:20:34Z  Restarting   -
"
    );
}

#[test]
fn debug_events_json_carries_the_name_the_ids_and_the_time() {
    let rendered_text = render_recent_events(
        &[build_session_events(vec![build_pane_created_event()])],
        OutputFormat::Json,
    );
    let parsed_json: serde_json::Value =
        serde_json::from_str(&rendered_text).expect("the listing is JSON");

    assert_eq!(
        parsed_json,
        serde_json::json!([{
            "session_id": "session-00000000-0000-0000-0000-000000000001",
            "session_name": "quiet-lake",
            "recent_events": [{
                "occurred_at": "1970-01-01T00:20:34Z",
                "event_name": "PaneCreated",
                "session_id": null,
                "client_id": null,
                "tab_id": "tab-00000000-0000-0000-0000-000000000002",
                "pane_id": "pane-00000000-0000-0000-0000-000000000004",
                "command_id": null
            }]
        }])
    );
}

#[test]
fn debug_events_table_lists_the_client_tab_and_pane_ids_in_that_order() {
    let focused_event = recent_event::record_event(
        &Event::PaneFocused(PaneFocused {
            client_id: build_test_layout_client_id(),
            tab_id: Some(build_test_layout_tab_id()),
            pane_id: build_test_first_pane_id(),
            previous_pane_id: None,
        }),
        build_fixed_test_time(),
    );

    let rendered_text = render_recent_events(
        &[build_session_events(vec![focused_event])],
        OutputFormat::Table,
    );

    assert_eq!(
        rendered_text,
        "\
session                                       name        at                    event        ids
session-00000000-0000-0000-0000-000000000001  quiet-lake  1970-01-01T00:20:34Z  PaneFocused  client-00000000-0000-0000-0000-000000000003 tab-00000000-0000-0000-0000-000000000002 pane-00000000-0000-0000-0000-000000000004
"
    );
}

/// A record for `Event::TabCreated`, stamped `occurred_at`.
fn build_tab_created_event_at(occurred_at: SystemTime) -> RecentEvent {
    recent_event::record_event(
        &Event::TabCreated(TabCreated {
            tab_id: build_test_layout_tab_id(),
        }),
        occurred_at,
    )
}

#[test]
fn no_since_flag_keeps_every_event() {
    assert_eq!(
        compute_oldest_event_time(build_fixed_test_time(), None),
        None
    );
}

#[test]
fn a_since_window_counts_back_from_now() {
    assert_eq!(
        compute_oldest_event_time(build_fixed_test_time(), Some(Duration::from_secs(34))),
        Some(SystemTime::UNIX_EPOCH + Duration::from_secs(1200))
    );
}

#[test]
fn a_since_window_older_than_the_clock_can_reach_keeps_every_event() {
    assert_eq!(
        compute_oldest_event_time(build_fixed_test_time(), Some(Duration::from_secs(u64::MAX))),
        None
    );
}

#[test]
fn narrowing_with_no_flags_keeps_every_event() {
    let recent_events = vec![
        build_pane_created_event(),
        build_tab_created_event_at(build_fixed_test_time()),
    ];

    assert_eq!(
        filter_recent_events(recent_events.clone(), None, None),
        recent_events
    );
}

#[test]
fn narrowing_by_name_ignores_case_and_matches_any_part_of_it() {
    let recent_events = vec![
        build_pane_created_event(),
        build_tab_created_event_at(build_fixed_test_time()),
    ];

    assert_eq!(
        filter_recent_events(recent_events.clone(), None, Some("pane")),
        vec![recent_events[0].clone()]
    );
    assert_eq!(
        filter_recent_events(recent_events.clone(), None, Some("TABCREATED")),
        vec![recent_events[1].clone()]
    );

    assert_eq!(
        filter_recent_events(recent_events, None, Some("NoSuchEvent")),
        Vec::new()
    );
}

#[test]
fn narrowing_by_time_keeps_the_boundary_and_drops_what_is_older() {
    let older_event =
        build_tab_created_event_at(SystemTime::UNIX_EPOCH + Duration::from_secs(1233));
    let boundary_event = build_tab_created_event_at(build_fixed_test_time());
    let newer_event =
        build_tab_created_event_at(SystemTime::UNIX_EPOCH + Duration::from_secs(1235));

    let filtered_events = filter_recent_events(
        vec![older_event, boundary_event.clone(), newer_event.clone()],
        Some(build_fixed_test_time()),
        None,
    );

    assert_eq!(filtered_events, vec![boundary_event, newer_event]);
}

#[test]
fn narrowing_by_time_and_name_together_keeps_only_what_passes_both() {
    let old_pane_event = recent_event::record_event(
        &Event::PaneCreated(PaneCreated {
            pane_id: build_test_first_pane_id(),
            tab_id: Some(build_test_layout_tab_id()),
        }),
        SystemTime::UNIX_EPOCH + Duration::from_secs(1233),
    );
    let new_pane_event = build_pane_created_event();
    let new_tab_event = build_tab_created_event_at(build_fixed_test_time());

    let filtered_events = filter_recent_events(
        vec![old_pane_event, new_pane_event.clone(), new_tab_event],
        Some(build_fixed_test_time()),
        Some("pane"),
    );

    assert_eq!(filtered_events, vec![new_pane_event]);
}

#[test]
fn debug_events_json_of_no_sessions_is_an_empty_array() {
    assert_eq!(render_recent_events(&[], OutputFormat::Json), "[]\n");
}

#[test]
fn narrowing_an_empty_listing_keeps_it_empty() {
    assert_eq!(
        filter_recent_events(Vec::new(), Some(build_fixed_test_time()), Some("pane")),
        Vec::new()
    );
}

#[test]
fn a_zero_length_since_window_keeps_only_what_was_recorded_at_that_moment() {
    let earlier_event =
        build_tab_created_event_at(SystemTime::UNIX_EPOCH + Duration::from_secs(1233));
    let current_event = build_tab_created_event_at(build_fixed_test_time());

    let filtered_events = filter_recent_events(
        vec![earlier_event, current_event.clone()],
        compute_oldest_event_time(build_fixed_test_time(), Some(Duration::ZERO)),
        None,
    );

    assert_eq!(filtered_events, vec![current_event]);
}

#[test]
fn a_filter_that_matches_no_event_name_keeps_nothing() {
    let recent_events = vec![
        build_pane_created_event(),
        build_tab_created_event_at(build_fixed_test_time()),
    ];

    for event_name_filter in [
        "'; DROP TABLE events",
        "../../etc/passwd",
        "パネル",
        "🦀",
        "%s%n",
    ] {
        assert_eq!(
            filter_recent_events(recent_events.clone(), None, Some(event_name_filter)),
            Vec::new(),
            "--filter {event_name_filter}"
        );
    }
}

#[test]
fn a_dotted_capital_i_does_not_match_an_ascii_i_in_an_event_name() {
    // "İ".to_lowercase() is "i" plus a combining dot, which no ASCII name holds.
    let recent_events = vec![recent_event::record_event(
        &Event::InputModeChanged(InputModeChanged {
            client_id: build_test_layout_client_id(),
            lock_mode: LockMode::Normal,
        }),
        build_fixed_test_time(),
    )];

    assert_eq!(
        filter_recent_events(recent_events.clone(), None, Some("İ")),
        Vec::new()
    );
    assert_eq!(
        filter_recent_events(recent_events.clone(), None, Some("i")),
        recent_events
    );
}

#[test]
fn debug_events_table_pads_a_wide_session_name_by_terminal_columns() {
    let wide_session_events = SessionEvents {
        session_id: SessionId::from_uuid(build_test_uuid_with_suffix(9)),
        session_name: "S-ふるい-みず".to_string(),
        recent_events: vec![recent_event::record_event(
            &Event::Quit(QuitCause::Requested),
            build_fixed_test_time(),
        )],
    };

    let rendered_text = render_recent_events(
        &[
            build_session_events(vec![build_pane_created_event()]),
            wide_session_events,
        ],
        OutputFormat::Table,
    );

    // `S-ふるい-みず` is 9 characters and 13 terminal columns wide. The `name`
    // column widens to 13.
    assert_eq!(
        rendered_text,
        "\
session                                       name           at                    event        ids
session-00000000-0000-0000-0000-000000000001  quiet-lake     1970-01-01T00:20:34Z  PaneCreated  tab-00000000-0000-0000-0000-000000000002 pane-00000000-0000-0000-0000-000000000004
session-00000000-0000-0000-0000-000000000009  S-ふるい-みず  1970-01-01T00:20:34Z  Quit         -
"
    );
}

#[test]
fn debug_events_table_renders_a_row_for_every_event_a_full_ring_holds() {
    let recent_events = vec![build_pane_created_event(); MAX_RECENT_EVENT_COUNT];

    let rendered_text =
        render_recent_events(&[build_session_events(recent_events)], OutputFormat::Table);

    let header_line =
        "session                                       name        at                    event        ids\n";
    let pane_created_line = "session-00000000-0000-0000-0000-000000000001  quiet-lake  1970-01-01T00:20:34Z  PaneCreated  tab-00000000-0000-0000-0000-000000000002 pane-00000000-0000-0000-0000-000000000004\n";
    assert_eq!(
        rendered_text,
        header_line.to_string() + &pane_created_line.repeat(MAX_RECENT_EVENT_COUNT)
    );
}

#[test]
fn a_pane_lists_its_root_program_status_as_the_last_table_cell() {
    for (program_status, expected_cell) in [
        (
            PaneProgramStatusDiscovery {
                program_status_state: ProgramStatusState::Working,
                blocked_kind: None,
                progress_percent: Some(40),
                app_name: Some("cargo".to_string()),
            },
            "working 40% cargo",
        ),
        (
            PaneProgramStatusDiscovery {
                program_status_state: ProgramStatusState::Blocked,
                blocked_kind: Some(BlockedKind::Question),
                progress_percent: None,
                app_name: Some("codex".to_string()),
            },
            "blocked question codex",
        ),
        (
            PaneProgramStatusDiscovery {
                program_status_state: ProgramStatusState::Done,
                blocked_kind: None,
                progress_percent: None,
                app_name: None,
            },
            "done",
        ),
        (
            PaneProgramStatusDiscovery {
                program_status_state: ProgramStatusState::Blocked,
                blocked_kind: Some(BlockedKind::Permission),
                progress_percent: Some(100),
                app_name: Some("terraform".to_string()),
            },
            "blocked permission 100% terraform",
        ),
        (
            PaneProgramStatusDiscovery {
                program_status_state: ProgramStatusState::Idle,
                blocked_kind: None,
                progress_percent: None,
                app_name: Some("pi".to_string()),
            },
            "idle pi",
        ),
        (
            PaneProgramStatusDiscovery {
                program_status_state: ProgramStatusState::Error,
                blocked_kind: Some(BlockedKind::Auth),
                progress_percent: None,
                app_name: None,
            },
            "error auth",
        ),
    ] {
        let reporting_pane_row = PaneRow {
            program_status: Some(program_status),
            ..build_test_pane_row()
        };
        let rendered_text = render_panes(&[reporting_pane_row], OutputFormat::Table);
        let rendered_row = rendered_text.lines().nth(1).expect("one data row");
        assert_eq!(
            rendered_row.strip_suffix(expected_cell).map(str::trim_end),
            Some(
                "pane-00000000-0000-0000-0000-000000000001  htop  ~       \
                 tab-00000000-0000-0000-0000-000000000001  amber-fox  -              \
                 session-00000000-0000-0000-0000-000000000001  quiet-lake    -"
            ),
            "{expected_cell}"
        );
    }
}

#[test]
fn a_pane_lists_its_root_program_status_in_json_without_title_or_message() {
    let reporting_pane_row = PaneRow {
        program_status: Some(PaneProgramStatusDiscovery {
            program_status_state: ProgramStatusState::Blocked,
            blocked_kind: Some(BlockedKind::Question),
            progress_percent: None,
            app_name: Some("codex".to_string()),
        }),
        ..build_test_pane_row()
    };
    assert_eq!(
        render_panes(&[reporting_pane_row], OutputFormat::Json),
        r#"[
  {
    "pane_id": "pane-00000000-0000-0000-0000-000000000001",
    "pane_name": "htop",
    "pane_folder": "~",
    "tab_id": "tab-00000000-0000-0000-0000-000000000001",
    "tab_name": "amber-fox",
    "floating_pane_id": null,
    "session_id": "session-00000000-0000-0000-0000-000000000001",
    "session_name": "quiet-lake",
    "attention": null,
    "program_status": {
      "program_status_state": "blocked",
      "blocked_kind": "question",
      "progress_percent": null,
      "app_name": "codex"
    }
  }
]
"#
    );
}
