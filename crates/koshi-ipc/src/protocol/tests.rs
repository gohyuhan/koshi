//! Tests for the wire messages: every request and response variant survives a
//! round trip and keeps its own tag, an unknown field is refused on the
//! envelope and ignored on the payload, the connection token prints as
//! `***` and is equal only to a token holding the same bytes, and a clipboard
//! copy of [`MAX_CLIPBOARD_COPY_PART_BYTE_COUNT`] bytes inside a `Prepare` fits
//! one frame.

use std::num::NonZeroU16;
use std::path::PathBuf;
use std::time::{Duration, UNIX_EPOCH};

use koshi_core::client::{ClientOrigin, TerminalFocus};

use crate::layout::{ClientFocus, SolvedPane, SolvedTab, TabLayout};
use crate::plane::Plane;
use crate::router::RouterRequestKind;
use crate::wire::{MaybeKnown, WireName, WireVariants};
use koshi_core::attention::AttentionReasonKind;
use koshi_core::command::{
    Command, CommandSource, MoveFloatingPaneArgs, MovePaneArgs, NewPaneArgs, NewPanePlacement,
    PanePlacementAnchor, PanePlacementTarget, PlacePaneArgs, ScrollPaneArgs, TiledPlacementTarget,
    ToggleLockModeArgs,
};
use koshi_core::command_target::TabReference;
use koshi_core::discovery::{
    ClientDiscovery, PaneAttentionDiscovery, PaneDiscovery, PaneLifecycle,
    PaneProgramStatusDiscovery, SessionDiscovery, TabDiscovery,
};
use koshi_core::event::RejectReason;
use koshi_core::geometry::{
    AxisPercent, Direction, FloatingPaneDimension, FloatingPaneSize, PaneArea, Point, Rect, Size,
};
use koshi_core::ids::{ClientId, CommandId, LayoutAreaId, PaneId, SessionId, TabId};
use koshi_core::key::{
    BindingModifierFlags, Key, KeyEventKind, KeyIdentity, KeyInput, KeyModifierFlags,
};
use koshi_core::lock::LockMode;
use koshi_core::mouse::{MouseButton, MouseKind};
use koshi_core::notification::{NotificationEntry, NotificationQueue};
use koshi_core::process::{ShellKind, SpawnSpec};
use koshi_core::program_status::{BlockedKind, ProgramStatusState};
use koshi_layout::mode::LayoutMode;
use koshi_layout::tree::LayoutNode;
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::json;
use std::collections::BTreeMap;

use super::*;
use koshi_core::clipboard::ClipboardTargets;

/// A token holding a fixed secret.
fn build_test_connection_token() -> ConnectionToken {
    ConnectionToken::from_secret("k7QxSecret")
}

/// An envelope carrying one command with no arguments.
fn build_test_command_envelope() -> CommandEnvelope {
    CommandEnvelope::from_parts(
        CommandId::new(),
        CommandSource::ExternalCli {
            session_id: None,
            target_client_id: None,
        },
        Command::ToggleLockMode(ToggleLockModeArgs::default()),
    )
}

/// An envelope carrying a `NewPane` with every optional field filled, at fixed
/// ids. Encodes to the same bytes on every call.
fn build_populated_test_command_envelope() -> CommandEnvelope {
    build_command_envelope_with_fixed_in_session_source(Command::NewPane(NewPaneArgs {
        placement: NewPanePlacement::Stacked {
            source_pane_id: Some(PaneId::from_uuid(build_fixed_test_uuid())),
            tab_reference: Some(TabReference::TabId(TabId::from_uuid(
                build_fixed_test_uuid(),
            ))),
        },
        working_directory: Some(PathBuf::from("/home/user")),
        spawn_spec: Some(SpawnSpec {
            environment_variable_removals: Default::default(),
            program: PathBuf::from("/bin/zsh"),
            arguments: vec!["-l".to_string()],
            working_directory: Some(PathBuf::from("/home/user")),
            environment_variables: BTreeMap::from([(
                "KOSHI_PANE_ID".to_string(),
                "pane-1".to_string(),
            )]),
            shell_kind: ShellKind::Zsh,
        }),
        client_id: Some(ClientId::from_uuid(build_fixed_test_uuid())),
    }))
}

/// An envelope carrying a `PlacePane` split at fixed ids. Encodes to the same
/// bytes on every call.
fn build_populated_place_pane_command_envelope() -> CommandEnvelope {
    build_command_envelope_with_fixed_in_session_source(Command::PlacePane(PlacePaneArgs {
        source_pane_id: Some(PaneId::from_uuid(build_fixed_test_uuid())),
        placement_target: PanePlacementTarget::Tiled(TiledPlacementTarget::Split {
            destination_tab_id: TabId::from_uuid(build_fixed_test_uuid()),
            anchor: PanePlacementAnchor::Tab,
            direction: Direction::Down,
        }),
    }))
}

/// Build a command envelope with the fixed in-session source used by the wire
/// shape tests.
fn build_command_envelope_with_fixed_in_session_source(command: Command) -> CommandEnvelope {
    CommandEnvelope::from_parts(
        CommandId::from_uuid(build_fixed_test_uuid()),
        CommandSource::InSessionCli {
            session_id: SessionId::from_uuid(build_fixed_test_uuid()),
            client_id: Some(ClientId::from_uuid(build_fixed_test_uuid())),
            pane_id: PaneId::from_uuid(build_fixed_test_uuid()),
            socket_path: PathBuf::from("/run/koshi.sock"),
        },
        command,
    )
}

/// An overview of a session with no tabs, panes, or clients.
fn build_empty_session_overview() -> SessionOverview {
    SessionOverview {
        session: SessionDiscovery {
            session_id: SessionId::new(),
            session_name: "quiet-lake".to_string(),
            created_at: UNIX_EPOCH + Duration::from_secs(1_700_000_000),
            attached_client_ids: Vec::new(),
            pane_count: 0,
            started_by: None,
        },
        tabs: Vec::new(),
        panes: Vec::new(),
        clients: Vec::new(),
        session_start: None,
    }
}

/// One remembered event: a pane created in a tab, stamped at the epoch.
fn build_test_recent_event() -> RecentEvent {
    koshi_core::recent_event::record_event(
        &koshi_core::event::Event::PaneCreated(koshi_core::event::PaneCreated {
            pane_id: PaneId::from_uuid(build_fixed_test_uuid()),
            tab_id: Some(TabId::from_uuid(build_fixed_test_uuid())),
        }),
        std::time::SystemTime::UNIX_EPOCH,
    )
}

/// The layout of a session with one tab, holding one pane, that one client
/// views. The wire form of every field is pinned in `crate::layout::tests`.
fn build_test_session_layout() -> SessionLayout {
    let tab_id = TabId::from_uuid(build_fixed_test_uuid());
    let pane_id = PaneId::from_uuid(build_fixed_test_uuid());
    let client_id = ClientId::from_uuid(build_fixed_test_uuid());

    SessionLayout {
        session_id: SessionId::from_uuid(build_fixed_test_uuid()),
        session_name: "quiet-lake".to_string(),
        tabs: vec![TabLayout {
            tab_id,
            tab_name: "editor".to_string(),
            tab_index: 0,
            layout_tree: LayoutNode::Pane(pane_id),
            solved_tabs: vec![SolvedTab {
                client_id,
                viewport_size: Size {
                    column_count: 80,
                    row_count: 22,
                },
                layout_mode: LayoutMode::Tiled,
                pane_rects: vec![SolvedPane {
                    pane_id,
                    outer_rect: Rect::from_size_at_origin(Size {
                        column_count: 80,
                        row_count: 22,
                    }),
                }],
                suppressed_pane_ids: Vec::new(),
                is_every_pane_suppressed: false,
                stack_headers: Vec::new(),
            }],
        }],
        floating_panes: Vec::new(),
        clients: vec![ClientFocus {
            client_id,
            active_tab_id: tab_id,
            focused_pane_id: Some(pane_id),
        }],
    }
}

/// An overview of a session with one tab, one pane in it, and one attached
/// client, at fixed ids and times. Encodes to the same bytes on every call.
fn build_populated_test_session_overview() -> SessionOverview {
    let session_id = SessionId::from_uuid(build_fixed_test_uuid());
    let tab_id = TabId::from_uuid(build_fixed_test_uuid());
    let pane_id = PaneId::from_uuid(build_fixed_test_uuid());
    let client_id = ClientId::from_uuid(build_fixed_test_uuid());
    let event_timestamp = UNIX_EPOCH + Duration::from_secs(1_700_000_000);

    SessionOverview {
        session: SessionDiscovery {
            session_id,
            session_name: "quiet-lake".to_string(),
            created_at: event_timestamp,
            attached_client_ids: vec![client_id],
            pane_count: 1,
            started_by: None,
        },
        tabs: vec![TabDiscovery {
            tab_id,
            session_id,
            tab_name: "editor".to_string(),
            tab_index: 0,
            active_pane_id: Some(pane_id),
            pane_count: 1,
        }],
        panes: vec![PaneDiscovery {
            pane_id,
            layout_area_id: LayoutAreaId::Tab(tab_id),
            session_id,
            pane_name: Some("vim".to_string()),
            pane_folder: None,
            working_directory: Some(PathBuf::from("/home/user")),
            command_argv: None,
            lifecycle: PaneLifecycle::Running,
            focused_by_client_ids: vec![client_id],
            attention: Some(PaneAttentionDiscovery {
                reason_kind: AttentionReasonKind::Notify,
                raised_at: event_timestamp,
            }),
            program_status: Some(PaneProgramStatusDiscovery {
                program_status_state: ProgramStatusState::Blocked,
                blocked_kind: Some(BlockedKind::Question),
                progress_percent: Some(40),
                app_name: Some("codex".to_string()),
            }),
        }],
        clients: vec![ClientDiscovery {
            client_id,
            label: "C-swift-otter".to_string(),
            color_index: 1,
            session_id,
            attached_at: event_timestamp,
            viewport_size: Size {
                column_count: 80,
                row_count: 24,
            },
            active_tab_id: tab_id,
            focused_pane_id: Some(pane_id),
            lock_mode: LockMode::Normal,
            origin: ClientOrigin::Local { is_same_user: true },
            pane_area: None,
            terminal_focus: TerminalFocus::Unreported,
        }],
        session_start: None,
    }
}

/// Every mouse action a round can carry, in the order the enum declares them,
/// at fixed ids.
fn list_every_mouse_action() -> Vec<WireMouseAction> {
    let pane_id = PaneId::from_uuid(build_fixed_test_uuid());

    vec![
        WireMouseAction::Scroll {
            pane_id,
            is_scrolling_up: true,
            scroll_line_count: 3,
        },
        WireMouseAction::Forward {
            pane_id,
            mouse_kind: MouseKind::Press(MouseButton::Left),
            modifier_flags: BindingModifierFlags::CTRL,
            pane_local_cell: Point { column: 10, row: 3 },
        },
        WireMouseAction::AlternateScrollArrows {
            pane_id,
            is_scrolling_up: false,
            arrow_count: 5,
        },
        WireMouseAction::Resize {
            pane_id,
            border_side: Direction::Left,
            resize_step: -1,
            requested_cell_count: 2,
        },
        WireMouseAction::Command(Box::new(Command::ToggleLockMode(
            ToggleLockModeArgs::default(),
        ))),
        WireMouseAction::MoveFloatingPane {
            command_id: CommandId::from_uuid(build_fixed_test_uuid()),
            command_args: MoveFloatingPaneArgs {
                pane_id,
                top_left_cell: Point { column: 29, row: 8 },
            },
        },
    ]
}

/// One request of every kind, in the order the enum declares them.
pub(crate) fn list_every_request_kind() -> Vec<IpcRequestKind> {
    vec![
        IpcRequestKind::build_hello_request(build_test_connection_token()),
        IpcRequestKind::Attach {
            viewport_size: Size {
                column_count: 80,
                row_count: 24,
            },
            resume_client_id: None,
            resume_token: None,
            pane_area: None,
            can_pan_panes: false,
            graphics_capabilities: crate::protocol::GraphicsCapabilities::default(),
            cell_size: None,
            link_timeout_ms: None,
            max_frames_per_second: 60,
            placement_preview_target: None,
            painted_input_view: None,
            is_viewer_local_input_mode_on: false,
            viewer_consent: ViewerConsent {
                can_server_act_on_viewer: false,
                should_auto_forward_ports: false,
                can_server_write_clipboard: true,
                should_show_system_notifications: false,
            },
        },
        IpcRequestKind::Keyboard {
            key_inputs: vec![build_control_c_key_input()],
            painted_input_pane_moved_by_others_count: 0,
        },
        IpcRequestKind::Resize {
            viewport_size: Size {
                column_count: 120,
                row_count: 40,
            },
            pane_area: None,
            can_pan_panes: false,
            cell_size: None,
        },
        IpcRequestKind::CellSize {
            cell_size: koshi_core::geometry::PixelCellSize::from_pixel_dimensions(10, 20)
                .expect("nonzero cell size"),
        },
        IpcRequestKind::Paste {
            pasted_text: "hello\nworld".to_string(),
            painted_input_pane_moved_by_others_count: 0,
            input_sequence: None,
        },
        IpcRequestKind::Mouse(list_every_mouse_action()),
        IpcRequestKind::NumberedMouse {
            actions: list_every_mouse_action(),
            input_sequence: NonZeroU64::MIN,
        },
        IpcRequestKind::SubmitCommand {
            command_envelope: Box::new(build_test_command_envelope()),
            fired_action: None,
        },
        IpcRequestKind::Discovery,
        IpcRequestKind::Layout { tab_id: None },
        IpcRequestKind::SetPanePlacementPreview {
            placement_target: Some(build_test_placement_preview_target()),
        },
        IpcRequestKind::SetViewerLocalInputMode {
            is_viewer_local_input_mode_on: true,
        },
        IpcRequestKind::SetViewerConsent {
            viewer_consent: ViewerConsent {
                can_server_act_on_viewer: true,
                should_auto_forward_ports: true,
                can_server_write_clipboard: true,
                should_show_system_notifications: true,
            },
        },
        IpcRequestKind::TerminalFocus {
            is_terminal_focused: false,
        },
        build_test_confirm_pane_placement(),
        IpcRequestKind::RecentEvents,
        IpcRequestKind::Restart,
        IpcRequestKind::Leaving { is_returning: true },
        IpcRequestKind::Ping,
        IpcRequestKind::MeasureRoundTrip,
        IpcRequestKind::AcceptInputAfterRefusal {
            input_refusal_count: 1,
        },
        IpcRequestKind::AttachAnswerReceived,
        IpcRequestKind::PaintedUpdate { update_sequence: 7 },
        IpcRequestKind::ClipboardCopyPart {
            copied_bytes: b"hel".to_vec(),
        },
        IpcRequestKind::ClipboardCopy {
            pane_id: PaneId::from_uuid(build_fixed_test_uuid()),
            clipboard_targets: ClipboardTargets::from_target_bytes(b"c"),
            copied_bytes: b"lo".to_vec(),
            has_local_clipboard_tool: true,
        },
        build_run_client_action_request_kind(),
        IpcRequestKind::ClientActionAnswer {
            client_action_request_id: 7,
            refusal: None,
        },
        IpcRequestKind::StartForward {
            pane_id: PaneId::from_uuid(build_fixed_test_uuid()),
            direction: crate::forward_stream::ForwardDirection::ViewerListen,
            listen_end: crate::forward_stream::ForwardListenEnd::Tcp {
                bind_address: None,
                port: 5173,
            },
            connect_end: crate::forward_stream::ForwardConnectEnd::Tcp {
                host: "localhost".to_string(),
                port: 5173,
            },
        },
        IpcRequestKind::ForwardStartAnswer {
            forward_start_request_id: 7,
            outcome: ForwardStartOutcome::Refused {
                message: "no".to_string(),
            },
        },
        IpcRequestKind::OpenOnViewer {
            pane_id: PaneId::from_uuid(build_fixed_test_uuid()),
            receiving_client_id: Some(ClientId::from_uuid(build_fixed_test_uuid())),
            targets: vec![
                ViewerOpenTarget::Url {
                    url: "https://example.com/docs".to_string(),
                },
                ViewerOpenTarget::File {
                    path_names: vec![
                        "home".to_string(),
                        "user".to_string(),
                        "notes.txt".to_string(),
                    ],
                },
                ViewerOpenTarget::Folder {
                    path_names: vec![
                        "home".to_string(),
                        "user".to_string(),
                        "project".to_string(),
                    ],
                },
            ],
            options: ViewerOpenOptions {
                application_name: Some("editor".to_string()),
                is_revealed: true,
                is_new_instance: true,
                is_in_background: true,
            },
        },
        IpcRequestKind::OpenOnViewerAnswer {
            open_on_viewer_request_id: 7,
            outcome: ViewerOpenOutcome::Refused {
                failed_target: ViewerOpenTarget::File {
                    path_names: vec![
                        "home".to_string(),
                        "user".to_string(),
                        "missing.txt".to_string(),
                    ],
                },
                refusal: ViewerOpenRefusal::MissingOpener,
            },
        },
        IpcRequestKind::ViewerSocketAnswer {
            viewer_socket_request_id: 7,
            is_accepted: true,
        },
        IpcRequestKind::ClipboardRead {
            pane_id: PaneId::from_uuid(build_fixed_test_uuid()),
            clipboard_targets: ClipboardTargets::from_target_bytes(b"c"),
            is_read_stand_in: true,
        },
        IpcRequestKind::ClipboardReadAnswer {
            clipboard_read_request_id: 7,
            outcome: ClipboardReadOutcome::Refused {
                refusal: ClipboardReadRefusal::Denied,
            },
        },
        IpcRequestKind::FindPaneLink {
            pane_id: PaneId::from_uuid(build_fixed_test_uuid()),
            line_index: 3,
            column_index: 9,
        },
        IpcRequestKind::ListPaneListeningPorts {
            pane_id: PaneId::from_uuid(build_fixed_test_uuid()),
        },
        IpcRequestKind::Prepare(Box::new(IpcRequestKind::Restart)),
        IpcRequestKind::OpenUpload {
            upload_id: crate::transfer::TransferId::from_bytes([7; 32]),
            transfer_entries: vec![crate::transfer::TransferEntry {
                relative_path: "shot.png".to_string(),
                entry_kind: crate::transfer::TransferEntryKind::File,
                byte_count: 3,
                is_owner_executable: false,
                modified_unix_ms: None,
            }],
            total_byte_count: 3,
            link_timeout_ms: Some(30_000),
        },
        IpcRequestKind::OfferDownload {
            download_id: crate::transfer::TransferId::from_bytes([8; 32]),
            pane_id: PaneId::from_uuid(build_fixed_test_uuid()),
            source_paths: vec!["/home/user/report.pdf".to_string()],
            receiving_client_id: Some(ClientId::from_uuid(build_fixed_test_uuid())),
        },
        IpcRequestKind::OpenDownload {
            download_id: crate::transfer::TransferId::from_bytes([8; 32]),
            held_byte_count_by_entry: vec![1024],
            link_timeout_ms: None,
        },
        IpcRequestKind::DeclineDownload {
            download_id: crate::transfer::TransferId::from_bytes([8; 32]),
            receive_failure: Some(crate::transfer::TransferFailure::NoDownloadFolder),
        },
        IpcRequestKind::RequestDownload {
            download_id: crate::transfer::TransferId::from_bytes([9; 32]),
            remote_paths: vec!["report.pdf".to_string()],
            link_timeout_ms: Some(30_000),
        },
        IpcRequestKind::Commit,
        IpcRequestKind::EndRemoteGrants {
            grant_token_hashes: vec!["a".repeat(64)],
        },
    ]
}

/// A `RunClientAction` for `core:toggle-notification-center` from an
/// external CLI naming its session and client, every id the fixed test id.
fn build_run_client_action_request_kind() -> IpcRequestKind {
    IpcRequestKind::RunClientAction {
        command_id: CommandId::from_uuid(build_fixed_test_uuid()),
        command_source: CommandSource::from_external_cli(
            Some(SessionId::from_uuid(build_fixed_test_uuid())),
            Some(ClientId::from_uuid(build_fixed_test_uuid())),
        ),
        action_reference: ActionReference::from_core_action_name("toggle-notification-center")
            .expect("valid name"),
    }
}

#[test]
fn a_run_client_action_request_has_this_wire_shape() {
    let ipc_request = IpcRequest {
        request_id: 2,
        request_kind: build_run_client_action_request_kind(),
    };

    assert_eq!(round_trip_wire_message(&ipc_request), ipc_request);
    assert_eq!(
        serde_json::to_value(&ipc_request).expect("request encodes"),
        json!({
            "request_id": 2,
            "request_kind": {
                "RunClientAction": {
                    "command_id": "00000000-0000-0000-0000-000000000001",
                    "command_source": {
                        "ExternalCli": {
                            "session_id": "00000000-0000-0000-0000-000000000001",
                            "target_client_id": "00000000-0000-0000-0000-000000000001"
                        }
                    },
                    "action_reference": "core:toggle-notification-center"
                }
            }
        })
    );
}

#[test]
fn a_client_action_answer_carries_its_refusal_or_null() {
    let refused_answer_request = IpcRequest {
        request_id: 9,
        request_kind: IpcRequestKind::ClientActionAnswer {
            client_action_request_id: 7,
            refusal: Some(ClientActionRefusal {
                reject_reason: RejectReason::InvalidState,
                help: "core:confirm-pane-placement runs only in pane-placement mode".to_string(),
            }),
        },
    };

    assert_eq!(
        round_trip_wire_message(&refused_answer_request),
        refused_answer_request
    );
    assert_eq!(
        serde_json::to_value(&refused_answer_request).expect("request encodes"),
        json!({
            "request_id": 9,
            "request_kind": {
                "ClientActionAnswer": {
                    "client_action_request_id": 7,
                    "refusal": {
                        "reject_reason": "InvalidState",
                        "help": "core:confirm-pane-placement runs only in pane-placement mode"
                    }
                }
            }
        })
    );
    assert_eq!(
        serde_json::from_value::<IpcRequestKind>(json!({
            "ClientActionAnswer": { "client_action_request_id": 7, "refusal": null }
        }))
        .expect("a null refusal decodes"),
        IpcRequestKind::ClientActionAnswer {
            client_action_request_id: 7,
            refusal: None,
        }
    );
    assert_eq!(
        serde_json::from_value::<IpcRequestKind>(json!({
            "ClientActionAnswer": { "client_action_request_id": 7 }
        }))
        .expect_err("the refusal field is required")
        .to_string(),
        "missing field `refusal`"
    );
}

/// One answer of every kind, in the order the enum declares them.
pub(crate) fn list_all_ipc_results() -> Vec<IpcResult> {
    vec![
        IpcResult::Hello {
            protocol_version: PROTOCOL_VERSION,
            build_version: "0.3.0".to_string(),
            process_image_id: build_fixed_test_process_image_id(),
        },
        IpcResult::Attached {
            held_panes: Vec::new(),
            client_id: ClientId::from_uuid(build_fixed_test_uuid()),
            session_id: SessionId::from_uuid(build_fixed_test_uuid()),
            notification_queue: build_fixed_session_notification_queue(),
            resume_token: None,
            pane_area: None,
            client_origin: ClientOrigin::Local { is_same_user: true },
            session_os_family: OsFamily::Posix,
            last_taken_request_id: None,
            session_uptime: None,
        },
        IpcResult::CommandResult(CommandResult::Ok {
            command_id: CommandId::from_uuid(build_fixed_test_uuid()),
            emitted_events: Vec::new(),
        }),
        IpcResult::Overview(build_empty_session_overview()),
        IpcResult::Layout(build_test_session_layout()),
        IpcResult::RecentEvents(vec![build_test_recent_event()]),
        IpcResult::Restarting,
        IpcResult::Error(IpcErrorPayload {
            code: IpcErrorCode::BadToken,
            message: "the token does not match".to_string(),
        }),
        IpcResult::ClipboardCopyPartTaken,
        IpcResult::ClipboardCopyRouted {
            is_copy_taken_by_terminal: false,
        },
        IpcResult::ClipboardCopyRefused {
            refusal: crate::protocol::ClipboardCopyRefusal::PaneNotFound,
        },
        IpcResult::Prepared,
        IpcResult::UploadOpened {
            held_byte_count_by_entry: vec![0],
        },
        IpcResult::UploadRefused {
            upload_refusal: crate::transfer::UploadRefusal::NotAllowed,
        },
        IpcResult::UploadAlreadyFinished {
            remote_paths: vec!["/home/user/uploads/x/shot.png".to_string()],
        },
        IpcResult::DownloadOffered {
            receiving_client_label: "alice (laptop)".to_string(),
            total_byte_count: 2_100_000,
        },
        IpcResult::DownloadAlreadyHere,
        IpcResult::DownloadOpened {
            transfer_entries: vec![crate::transfer::TransferEntry {
                relative_path: "report.pdf".to_string(),
                entry_kind: crate::transfer::TransferEntryKind::File,
                byte_count: 2048,
                is_owner_executable: false,
                modified_unix_ms: Some(0),
            }],
            held_byte_count_by_entry: vec![1024],
        },
        IpcResult::DownloadListed {
            transfer_entries: vec![crate::transfer::TransferEntry {
                relative_path: "report.pdf".to_string(),
                entry_kind: crate::transfer::TransferEntryKind::File,
                byte_count: 2048,
                is_owner_executable: false,
                modified_unix_ms: Some(0),
            }],
            session_os_family: OsFamily::Windows,
        },
        IpcResult::DownloadRefused {
            download_refusal: crate::transfer::DownloadRefusal::SeveralClientsCanReceive {
                client_labels: vec!["alice (laptop)".to_string(), "carol (desk)".to_string()],
            },
        },
        IpcResult::RemoteGrantsEnded,
        IpcResult::ForwardStarted {
            forward_id: 3,
            bound_listen_end: crate::forward_stream::ForwardListenEnd::Tcp {
                bind_address: None,
                port: 5173,
            },
            receiving_client_label: "alice (laptop)".to_string(),
        },
        IpcResult::ForwardRefused {
            message: "no".to_string(),
        },
        IpcResult::PaneListeningPorts { ports: vec![5173] },
        IpcResult::ViewerOpenResult(ViewerOpenOutcome::Opened),
        IpcResult::ClipboardRead(ClipboardReadOutcome::Text {
            clipboard_text: String::new(),
        }),
    ]
}

/// The one UUID every fixed id in the koshi-ipc tests uses:
/// `00000000-0000-0000-0000-000000000001`.
pub(crate) fn build_fixed_test_uuid() -> uuid::Uuid {
    uuid::Uuid::parse_str("00000000-0000-0000-0000-000000000001").expect("literal UUID parses")
}

/// The wire form of one session notification entry at fixed ids: sequence 0
/// of the session queue, an `Error` that reads `pane …a1b2 killed by signal
/// 9`, at the Unix epoch, posted once, reporting on no client.
pub(crate) fn build_fixed_notification_entry_json() -> serde_json::Value {
    let wire_identifier = "00000000-0000-0000-0000-000000000001";
    json!({
        "notification_id": {
            "owner": { "Session": wire_identifier },
            "epoch": wire_identifier,
            "sequence": 0
        },
        "source": "Core",
        "severity": "Error",
        "text": "pane …a1b2 killed by signal 9.",
        "created_at": { "secs_since_epoch": 0, "nanos_since_epoch": 0 },
        "repeat_count": 1,
        "subject": null
    })
}

/// The wire form of a session notification queue at fixed ids, at revision
/// 1, holding the one entry of [`build_fixed_notification_entry_json`].
pub(crate) fn build_fixed_notification_queue_json() -> serde_json::Value {
    let wire_identifier = "00000000-0000-0000-0000-000000000001";
    json!({
        "owner": { "Session": wire_identifier },
        "epoch": wire_identifier,
        "revision": 1,
        "queued_entries": [build_fixed_notification_entry_json()]
    })
}

/// The entry of [`build_fixed_notification_entry_json`].
pub(crate) fn build_fixed_notification_entry() -> NotificationEntry {
    serde_json::from_value(build_fixed_notification_entry_json()).expect("the fixed entry decodes")
}

/// The queue of [`build_fixed_notification_queue_json`].
pub(crate) fn build_fixed_session_notification_queue() -> NotificationQueue {
    serde_json::from_value(build_fixed_notification_queue_json()).expect("the fixed queue decodes")
}

/// The process image id built from [`build_fixed_test_uuid`].
pub(crate) fn build_fixed_test_process_image_id() -> ProcessImageId {
    ProcessImageId(build_fixed_test_uuid())
}

/// Encode `wire_message` as JSON and decode it back.
fn round_trip_wire_message<WireMessage: Serialize + DeserializeOwned>(
    wire_message: &WireMessage,
) -> WireMessage {
    let encoded_json = serde_json::to_string(wire_message).expect("message encodes");
    serde_json::from_str(&encoded_json).expect("message decodes")
}

/// The tag an encoded JSON enum variant carries: the single key of
/// `{"Overview": { … }}`, or the string itself for `"Restarting"`.
fn get_variant_tag(encoded_json: &serde_json::Value) -> String {
    if let Some(tag_name) = encoded_json.as_str() {
        return tag_name.to_string();
    }

    let object_fields = encoded_json
        .as_object()
        .expect("a tagged variant encodes as a string or an object");

    assert_eq!(
        object_fields.len(),
        1,
        "expected exactly one tag in {encoded_json}"
    );

    object_fields.keys().next().expect("one key").clone()
}

#[test]
fn the_protocol_version_this_build_speaks_is_seven() {
    assert_eq!(PROTOCOL_VERSION, 7);
}

#[test]
fn the_lowest_protocol_version_this_build_speaks_is_seven() {
    assert_eq!(MIN_PROTOCOL_VERSION, 7);
}

#[test]
fn compute_agreed_protocol_version_uses_highest_shared_version() {
    assert_eq!(compute_agreed_protocol_version(2, 4, 2, 2), Some(2));
    assert_eq!(compute_agreed_protocol_version(2, 3, 2, 3), Some(3));
    assert_eq!(compute_agreed_protocol_version(5, 6, 2, 2), None);
}

#[test]
fn compute_agreed_protocol_version_accepts_one_shared_version() {
    assert_eq!(compute_agreed_protocol_version(1, 2, 2, 5), Some(2));
    assert_eq!(compute_agreed_protocol_version(2, 5, 1, 2), Some(2));
}

#[test]
fn compute_agreed_protocol_version_rejects_inverted_ranges() {
    assert_eq!(compute_agreed_protocol_version(5, 2, 2, 5), None);
    assert_eq!(compute_agreed_protocol_version(2, 5, 5, 2), None);
}

#[test]
fn the_session_plane_answers_a_refusal_as_an_error_result() {
    let ipc_error_payload = IpcErrorPayload {
        code: IpcErrorCode::BadToken,
        message: "the token does not match".to_string(),
    };

    assert_eq!(
        SessionPlane::build_refusal_response(ipc_error_payload.clone()),
        IpcResult::Error(ipc_error_payload)
    );
}

#[test]
fn the_session_plane_answers_a_hello_with_the_agreed_version_the_build_and_its_own_image() {
    assert_eq!(
        SessionPlane::build_hello_response(2, "0.3.0"),
        IpcResult::Hello {
            protocol_version: 2,
            build_version: "0.3.0".to_string(),
            process_image_id: ProcessImageId::get_own(),
        }
    );
}

#[test]
fn every_read_of_the_own_process_image_id_gives_the_same_id() {
    assert_eq!(ProcessImageId::get_own(), ProcessImageId::get_own());
}

#[test]
fn every_generated_process_image_id_is_a_fresh_one() {
    assert_ne!(ProcessImageId::generate(), ProcessImageId::generate());
}

#[test]
fn the_overview_wire_shape_belongs_to_this_protocol_version() {
    // Every field of every struct a `Discovery` answer carries, as this build
    // writes it. A field renamed, retyped or repurposed changes these bytes.
    assert_eq!(
        serde_json::to_value(build_populated_test_session_overview()).expect("overview encodes"),
        json!({
            "session": {
                "session_id": "00000000-0000-0000-0000-000000000001",
                "session_name": "quiet-lake",
                "created_at": { "secs_since_epoch": 1_700_000_000, "nanos_since_epoch": 0 },
                "attached_client_ids": ["00000000-0000-0000-0000-000000000001"],
                "pane_count": 1,
                "started_by": null
            },
            "tabs": [{
                "tab_id": "00000000-0000-0000-0000-000000000001",
                "session_id": "00000000-0000-0000-0000-000000000001",
                "tab_name": "editor",
                "tab_index": 0,
                "active_pane_id": "00000000-0000-0000-0000-000000000001",
                "pane_count": 1
            }],
            "panes": [{
                "pane_id": "00000000-0000-0000-0000-000000000001",
                "layout_area_id": { "Tab": "00000000-0000-0000-0000-000000000001" },
                "session_id": "00000000-0000-0000-0000-000000000001",
                "pane_name": "vim",
                "pane_folder": null,
                "working_directory": "/home/user",
                "command_argv": null,
                "lifecycle": "Running",
                "focused_by_client_ids": ["00000000-0000-0000-0000-000000000001"],
                "attention": {
                    "reason_kind": "Notify",
                    "raised_at": { "secs_since_epoch": 1_700_000_000, "nanos_since_epoch": 0 }
                },
                "program_status": {
                    "program_status_state": "Blocked",
                    "blocked_kind": "Question",
                    "progress_percent": 40,
                    "app_name": "codex"
                }
            }],
            "clients": [{
                "client_id": "00000000-0000-0000-0000-000000000001",
                "label": "C-swift-otter",
                "color_index": 1,
                "session_id": "00000000-0000-0000-0000-000000000001",
                "attached_at": { "secs_since_epoch": 1_700_000_000, "nanos_since_epoch": 0 },
                "viewport_size": { "column_count": 80, "row_count": 24 },
                "active_tab_id": "00000000-0000-0000-0000-000000000001",
                "focused_pane_id": "00000000-0000-0000-0000-000000000001",
                "lock_mode": "Normal",
                "origin": { "Local": { "is_same_user": true } },
                "pane_area": null,
                "terminal_focus": "Unreported"
            }],
            "session_start": null
        })
    );
}

#[test]
fn the_plane_a_remote_client_reaches_names_no_token_verb() {
    // `CreateInvite`, `RevokeToken` and `ListTokens` are request kinds of the
    // router's plane and of no other. A remote client speaks the session
    // plane only.
    for verb in ["CreateInvite", "RevokeToken", "ListTokens"] {
        assert!(
            RouterRequestKind::VARIANTS.contains(&verb),
            "{verb} is a control-plane verb"
        );
        assert!(
            !IpcRequestKind::VARIANTS.contains(&verb),
            "{verb} must stay off the plane a remote client speaks"
        );
    }
}

#[test]
fn the_submit_command_wire_shape_belongs_to_this_protocol_version() {
    // Every field of a command a CLI sends, as this build writes it: the
    // envelope, the source it names, and the whole argument struct of the
    // command inside it. Any field of `Command` or of an `*Args` struct that
    // is added, removed, renamed or retyped changes these bytes. This fixture
    // pins the command vocabulary under the protocol version named by
    // `koshi_core::compat`.
    let ipc_request = IpcRequest {
        request_id: 2,
        request_kind: IpcRequestKind::SubmitCommand {
            command_envelope: Box::new(build_populated_test_command_envelope()),
            fired_action: None,
        },
    };

    assert_eq!(
        serde_json::to_value(&ipc_request).expect("request encodes"),
        json!({
            "request_id": 2,
            "request_kind": {
                "SubmitCommand": {
                    "command_envelope": {
                        "command_id": "00000000-0000-0000-0000-000000000001",
                        "command_source": {
                            "InSessionCli": {
                                "session_id": "00000000-0000-0000-0000-000000000001",
                                "client_id": "00000000-0000-0000-0000-000000000001",
                                "pane_id": "00000000-0000-0000-0000-000000000001",
                                "socket_path": "/run/koshi.sock"
                            }
                        },
                        "client_id": "00000000-0000-0000-0000-000000000001",
                        "command": {
                            "NewPane": {
                                "placement": {
                                    "Stacked": {
                                        "source_pane_id": "00000000-0000-0000-0000-000000000001",
                                        "tab_reference": {
                                            "TabId": "00000000-0000-0000-0000-000000000001"
                                        }
                                    }
                                },
                                "working_directory": "/home/user",
                                "spawn_spec": {
                                    "program": "/bin/zsh",
                                    "arguments": ["-l"],
                                    "working_directory": "/home/user",
                                    "environment_variables": { "KOSHI_PANE_ID": "pane-1" },
                                    "environment_variable_removals": [],
                                    "shell_kind": "Zsh"
                                },
                                "client_id": "00000000-0000-0000-0000-000000000001"
                            }
                        }
                    },
                    "fired_action": null
                }
            }
        })
    );
}

#[test]
fn a_command_a_key_fired_carries_the_action_and_its_painted_count_and_a_request_without_it_is_refused(
) {
    let ipc_request = IpcRequest {
        request_id: 2,
        request_kind: IpcRequestKind::SubmitCommand {
            command_envelope: Box::new(build_test_command_envelope()),
            fired_action: Some(FiredAction {
                action_reference: ActionReference::from_core_action_name("new-pane")
                    .expect("the action name is valid"),
                painted_input_pane_moved_by_others_count: 3,
            }),
        },
    };
    let mut encoded_request = serde_json::to_value(&ipc_request).expect("request encodes");

    assert_eq!(
        encoded_request["request_kind"]["SubmitCommand"]["fired_action"],
        json!({
            "action_reference": "core:new-pane",
            "painted_input_pane_moved_by_others_count": 3
        })
    );
    assert_eq!(round_trip_wire_message(&ipc_request), ipc_request);

    encoded_request["request_kind"]["SubmitCommand"]
        .as_object_mut()
        .expect("the request kind encodes as an object")
        .remove("fired_action");
    let decode_error = serde_json::from_value::<IpcRequest>(encoded_request)
        .expect_err("a submit without the fired action decoded instead of failing");
    assert_eq!(decode_error.to_string(), "missing field `fired_action`");
}

#[test]
fn a_placement_confirm_without_its_fired_action_is_refused() {
    let mut encoded_json =
        serde_json::to_value(build_test_confirm_pane_placement()).expect("request kind encodes");
    encoded_json["ConfirmPanePlacement"]
        .as_object_mut()
        .expect("the confirm encodes as an object")
        .remove("fired_action");

    let decode_error = serde_json::from_value::<IpcRequestKind>(encoded_json)
        .expect_err("a confirm without the fired action decoded instead of failing");

    assert_eq!(decode_error.to_string(), "missing field `fired_action`");
}

#[test]
fn the_new_pane_placement_wire_shapes_belong_to_this_protocol_version() {
    assert_eq!(
        serde_json::to_value(NewPanePlacement::Split {
            source_pane_id: None,
            tab_reference: None,
            direction: Direction::Right,
        })
        .expect("placement encodes"),
        json!({ "Split": { "source_pane_id": null, "tab_reference": null, "direction": "Right" } })
    );
    assert_eq!(
        serde_json::to_value(NewPanePlacement::Floating {
            size: Some(FloatingPaneSize {
                width: FloatingPaneDimension::Cells(NonZeroU16::new(40).expect("40 is nonzero")),
                height: FloatingPaneDimension::Percent(
                    AxisPercent::try_from(60).expect("60 is a percent"),
                ),
            }),
            top_left_cell: Some(Point { column: 5, row: 2 }),
            is_pinned: true,
        })
        .expect("placement encodes"),
        json!({ "Floating": {
            "size": { "width": { "Cells": 40 }, "height": { "Percent": 60 } },
            "top_left_cell": { "column": 5, "row": 2 },
            "is_pinned": true
        } })
    );
    assert_eq!(
        serde_json::to_value(NewPanePlacement::Floating {
            size: None,
            top_left_cell: None,
            is_pinned: false,
        })
        .expect("placement encodes"),
        json!({ "Floating": { "size": null, "top_left_cell": null, "is_pinned": false } })
    );
}

#[test]
fn the_place_pane_command_wire_shape_belongs_to_this_protocol_version() {
    let ipc_request = IpcRequest {
        request_id: 5,
        request_kind: IpcRequestKind::SubmitCommand {
            command_envelope: Box::new(build_populated_place_pane_command_envelope()),
            fired_action: None,
        },
    };
    let encoded_request = serde_json::to_value(&ipc_request).expect("request encodes");

    assert_eq!(
        encoded_request["request_kind"]["SubmitCommand"]["command_envelope"]["command"],
        json!({
            "PlacePane": {
                "source_pane_id": "00000000-0000-0000-0000-000000000001",
                "placement_target": {
                    "Tiled": {
                        "Split": {
                            "destination_tab_id": "00000000-0000-0000-0000-000000000001",
                            "anchor": "Tab",
                            "direction": "Down"
                        }
                    }
                }
            }
        })
    );
}

#[test]
fn the_undock_command_wire_shape_belongs_to_this_protocol_version() {
    let ipc_request = IpcRequest {
        request_id: 6,
        request_kind: IpcRequestKind::SubmitCommand {
            command_envelope: Box::new(build_command_envelope_with_fixed_in_session_source(
                Command::PlacePane(PlacePaneArgs {
                    source_pane_id: Some(PaneId::from_uuid(build_fixed_test_uuid())),
                    placement_target: PanePlacementTarget::Floating {
                        top_left_cell: Some(Point { column: 7, row: 3 }),
                    },
                }),
            )),
            fired_action: None,
        },
    };
    let encoded_request = serde_json::to_value(&ipc_request).expect("request encodes");

    assert_eq!(
        encoded_request["request_kind"]["SubmitCommand"]["command_envelope"]["command"],
        json!({
            "PlacePane": {
                "source_pane_id": "00000000-0000-0000-0000-000000000001",
                "placement_target": {
                    "Floating": { "top_left_cell": { "column": 7, "row": 3 } }
                }
            }
        })
    );
}

#[test]
fn the_stack_dock_command_wire_shape_belongs_to_this_protocol_version() {
    let stack_dock_command = Command::PlacePane(PlacePaneArgs {
        source_pane_id: None,
        placement_target: PanePlacementTarget::Tiled(TiledPlacementTarget::Stack {
            target_pane_id: PaneId::from_uuid(build_fixed_test_uuid()),
        }),
    });
    let ipc_request = IpcRequest {
        request_id: 7,
        request_kind: IpcRequestKind::SubmitCommand {
            command_envelope: Box::new(build_command_envelope_with_fixed_in_session_source(
                stack_dock_command.clone(),
            )),
            fired_action: None,
        },
    };
    let encoded_request = serde_json::to_value(&ipc_request).expect("request encodes");
    let expected_command_json = json!({
        "PlacePane": {
            "source_pane_id": null,
            "placement_target": {
                "Tiled": {
                    "Stack": { "target_pane_id": "00000000-0000-0000-0000-000000000001" }
                }
            }
        }
    });

    assert_eq!(
        encoded_request["request_kind"]["SubmitCommand"]["command_envelope"]["command"],
        expected_command_json
    );
    assert_eq!(
        serde_json::from_value::<Command>(expected_command_json).expect("command decodes"),
        stack_dock_command
    );
}

#[test]
fn the_attach_wire_shape_belongs_to_this_protocol_version() {
    // Both halves of the attach exchange, as this build writes them: what a
    // client sends to join the session, and what the server answers. Any
    // field added, removed, renamed or retyped below, inside
    // `NotificationQueue` included, changes these bytes.
    let ipc_request = IpcRequest {
        request_id: 4,
        request_kind: IpcRequestKind::Attach {
            viewport_size: Size {
                column_count: 80,
                row_count: 24,
            },
            resume_client_id: None,
            resume_token: None,
            pane_area: None,
            can_pan_panes: false,
            graphics_capabilities: crate::protocol::GraphicsCapabilities::default(),
            cell_size: None,
            link_timeout_ms: None,
            max_frames_per_second: 60,
            placement_preview_target: None,
            painted_input_view: Some(PaintedInputView {
                typed_pane_id: Some(PaneId::from_uuid(build_fixed_test_uuid())),
                input_pane_moved_by_others_count: 4,
                dropped_input_request_count: 2,
            }),
            is_viewer_local_input_mode_on: false,
            viewer_consent: ViewerConsent {
                can_server_act_on_viewer: false,
                should_auto_forward_ports: false,
                can_server_write_clipboard: true,
                should_show_system_notifications: false,
            },
        },
    };

    assert_eq!(
        serde_json::to_value(&ipc_request).expect("request encodes"),
        json!({
            "request_id": 4,
            "request_kind": {
                "Attach": {
                    "viewport_size": { "column_count": 80, "row_count": 24 },
                    "max_frames_per_second": 60,
                    "resume_client_id": null,
                    "resume_token": null,
                    "pane_area": null,
                    "placement_preview_target": null,
                    "painted_input_view": {
                        "typed_pane_id": "00000000-0000-0000-0000-000000000001",
                        "input_pane_moved_by_others_count": 4,
                        "dropped_input_request_count": 2
                    },
                    "is_viewer_local_input_mode_on": false, "can_pan_panes": false,
                    "viewer_consent": {"can_server_act_on_viewer": false, "should_auto_forward_ports": false, "can_server_write_clipboard": true, "should_show_system_notifications": false}
                }
            }
        })
    );

    let ipc_response = IpcResponse {
        request_id: Some(4),
        answer_result: IpcResult::Attached {
            client_id: ClientId::from_uuid(build_fixed_test_uuid()),
            session_id: SessionId::from_uuid(build_fixed_test_uuid()),
            notification_queue: build_fixed_session_notification_queue(),
            held_panes: vec![HeldPane {
                pane_id: PaneId::from_uuid(build_fixed_test_uuid()),
                is_waiting: false,
            }],
            resume_token: None,
            pane_area: None,
            client_origin: ClientOrigin::Remote {
                has_whole_machine_grant: true,
            },
            session_os_family: OsFamily::Posix,
            last_taken_request_id: Some(12),
            session_uptime: Some(MachineUptime::from_millis(5000)),
        },
    };

    assert_eq!(
        serde_json::to_value(&ipc_response).expect("response encodes"),
        json!({
            "request_id": 4,
            "answer_result": {
                "Attached": {
                    "client_id": "00000000-0000-0000-0000-000000000001",
                    "session_id": "00000000-0000-0000-0000-000000000001",
                    "notification_queue": build_fixed_notification_queue_json(),
                    "held_panes": [{
                        "pane_id": "00000000-0000-0000-0000-000000000001",
                        "is_waiting": false
                    }],
                    "resume_token": null,
                    "pane_area": null,
                    "client_origin": { "Remote": { "has_whole_machine_grant": true } },
                    "session_os_family": "Posix",
                    "last_taken_request_id": 12,
                    "session_uptime": 5000
                }
            }
        })
    );
}

#[test]
fn an_attached_response_without_the_client_origin_or_the_session_system_is_refused() {
    let attached_response_json = serde_json::to_value(IpcResponse {
        request_id: Some(4),
        answer_result: IpcResult::Attached {
            held_panes: Vec::new(),
            client_id: ClientId::from_uuid(build_fixed_test_uuid()),
            session_id: SessionId::from_uuid(build_fixed_test_uuid()),
            notification_queue: build_fixed_session_notification_queue(),
            resume_token: None,
            pane_area: None,
            client_origin: ClientOrigin::Local { is_same_user: true },
            session_os_family: OsFamily::Windows,
            last_taken_request_id: None,
            session_uptime: None,
        },
    })
    .expect("response encodes");
    for (field_name, field_value) in [
        (
            "client_origin",
            json!({ "Local": { "is_same_user": true } }),
        ),
        ("session_os_family", json!("Windows")),
    ] {
        let mut cut_response_json = attached_response_json.clone();
        let removed_field = cut_response_json["answer_result"]["Attached"]
            .as_object_mut()
            .expect("the answer is an object")
            .remove(field_name);
        assert_eq!(removed_field, Some(field_value));
        assert_eq!(
            serde_json::from_value::<IpcResponse>(cut_response_json)
                .expect_err("the field is required")
                .to_string(),
            format!("missing field `{field_name}`")
        );
    }
}

#[test]
fn attach_reports_positive_kitty_support_and_defaults_an_absent_report_to_false() {
    let kitty_supporting_attach_request = IpcRequest {
        request_id: 4,
        request_kind: IpcRequestKind::Attach {
            viewport_size: Size {
                column_count: 80,
                row_count: 24,
            },
            resume_client_id: None,
            resume_token: None,
            pane_area: None,
            can_pan_panes: false,
            graphics_capabilities: crate::protocol::GraphicsCapabilities {
                supports_kitty: true,
                supports_iterm: false,
                supports_sixel: false,
            },
            cell_size: None,
            link_timeout_ms: None,
            max_frames_per_second: 60,
            placement_preview_target: None,
            painted_input_view: None,
            is_viewer_local_input_mode_on: false,
            viewer_consent: ViewerConsent {
                can_server_act_on_viewer: false,
                should_auto_forward_ports: false,
                can_server_write_clipboard: true,
                should_show_system_notifications: false,
            },
        },
    };
    assert_eq!(
        serde_json::to_value(&kitty_supporting_attach_request)
            .expect("the capability report encodes"),
        json!({
            "request_id": 4,
            "request_kind": {
                "Attach": {
                    "viewport_size": { "column_count": 80, "row_count": 24 },
                    "max_frames_per_second": 60,
                    "resume_client_id": null,
                    "resume_token": null,
                    "pane_area": null,
                    "graphics_capabilities": { "supports_kitty": true, "supports_iterm": false, "supports_sixel": false },
                    "placement_preview_target": null,
                    "painted_input_view": null,
                    "is_viewer_local_input_mode_on": false, "can_pan_panes": false,
                    "viewer_consent": {"can_server_act_on_viewer": false, "should_auto_forward_ports": false, "can_server_write_clipboard": true, "should_show_system_notifications": false}
                }
            }
        })
    );

    let attach_request_without_graphics_report: IpcRequest = serde_json::from_value(json!({
        "request_id": 4,
        "request_kind": {
            "Attach": {
                "viewport_size": { "column_count": 80, "row_count": 24 },
                "max_frames_per_second": 60,
                "resume_client_id": null,
                "resume_token": null,
                "pane_area": null,
                "painted_input_view": null,
                "is_viewer_local_input_mode_on": false, "can_pan_panes": false,
                "viewer_consent": {"can_server_act_on_viewer": false, "should_auto_forward_ports": false, "can_server_write_clipboard": true, "should_show_system_notifications": false}
            }
        }
    }))
    .expect("an attach without a graphics report decodes");
    assert_eq!(
        attach_request_without_graphics_report,
        IpcRequest {
            request_id: 4,
            request_kind: IpcRequestKind::Attach {
                viewport_size: Size {
                    column_count: 80,
                    row_count: 24
                },
                resume_client_id: None,
                resume_token: None,
                pane_area: None,
                can_pan_panes: false,
                graphics_capabilities: crate::protocol::GraphicsCapabilities {
                    supports_kitty: false,
                    supports_iterm: false,
                    supports_sixel: false,
                },
                cell_size: None,
                link_timeout_ms: None,
                max_frames_per_second: 60,
                placement_preview_target: None,
                painted_input_view: None,
                is_viewer_local_input_mode_on: false,
                viewer_consent: ViewerConsent {
                    can_server_act_on_viewer: false,
                    should_auto_forward_ports: false,
                    can_server_write_clipboard: true,
                    should_show_system_notifications: false
                },
            },
        }
    );
}

#[test]
fn graphics_capabilities_default_and_native_detection_cover_each_protocol() {
    assert!(!GraphicsCapabilities::default().has_native_image_protocol());
    assert!(GraphicsCapabilities {
        supports_kitty: true,
        supports_iterm: false,
        supports_sixel: false,
    }
    .has_native_image_protocol());
    assert!(GraphicsCapabilities {
        supports_kitty: false,
        supports_iterm: true,
        supports_sixel: false,
    }
    .has_native_image_protocol());
    assert!(GraphicsCapabilities {
        supports_kitty: false,
        supports_iterm: false,
        supports_sixel: true,
    }
    .has_native_image_protocol());
}

#[test]
fn graphics_capabilities_ignore_unknown_fields_and_default_new_fields() {
    let decoded_graphics_capabilities: GraphicsCapabilities = serde_json::from_value(json!({
        "supports_kitty": true,
        "vendor_extension": "ignored"
    }))
    .expect("unknown capability fields are ignored");

    assert_eq!(
        decoded_graphics_capabilities,
        GraphicsCapabilities {
            supports_kitty: true,
            supports_iterm: false,
            supports_sixel: false,
        }
    );
}

#[test]
fn graphics_capabilities_reject_retired_field_names() {
    for retired_field_name in ["kitty", "iterm", "sixel"] {
        let capability_json = format!(r#"{{"{retired_field_name}":true}}"#);
        let retired_field_error = serde_json::from_str::<GraphicsCapabilities>(&capability_json)
            .expect_err("a retired capability field is refused");

        assert_eq!(
            retired_field_error.to_string(),
            format!(
                "unknown field `{retired_field_name}`, expected one of `supports_kitty`, \
                 `supports_iterm`, `supports_sixel` at line 1 column 8"
            )
        );
    }
}

#[test]
fn attach_rejects_retired_graphics_capability_fields() {
    let attach_request_json = r#"{"request_id":4,"request_kind":{"Attach":{"viewport_size":{"column_count":80,"row_count":24},"resume_client_id":null,"resume_token":null,"pane_area":null,"graphics_capabilities":{"kitty":true}}}}"#;
    let retired_field_error = serde_json::from_str::<IpcRequest>(attach_request_json)
        .expect_err("an attach request cannot use a retired capability field");

    assert_eq!(
        retired_field_error.to_string(),
        "unknown field `kitty`, expected one of `supports_kitty`, `supports_iterm`, \
         `supports_sixel` at line 1 column 186"
    );
}

#[test]
fn an_overview_missing_a_field_this_version_needs_is_refused() {
    // A tab record without `session_id` fails to decode; no default fills it
    // in.
    let mut encoded_json =
        serde_json::to_value(build_populated_test_session_overview()).expect("overview encodes");
    encoded_json["tabs"][0]
        .as_object_mut()
        .expect("a tab encodes as an object")
        .remove("session_id");

    let decode_attempt: Result<SessionOverview, _> = serde_json::from_value(encoded_json);
    let decode_error =
        decode_attempt.expect_err("a tab without its session is not this version's shape");
    assert_eq!(decode_error.to_string(), "missing field `session_id`");
}

#[test]
fn hello_request_round_trips() {
    let ipc_request = IpcRequest {
        request_id: 1,
        request_kind: IpcRequestKind::Hello {
            minimum_protocol_version: MIN_PROTOCOL_VERSION,
            maximum_protocol_version: PROTOCOL_VERSION,
            connection_token: build_test_connection_token(),
            remote_caller: None,
        },
    };

    assert_eq!(round_trip_wire_message(&ipc_request), ipc_request);
}

#[test]
fn hello_request_encodes_to_the_expected_shape() {
    let ipc_request = IpcRequest {
        request_id: 1,
        request_kind: IpcRequestKind::Hello {
            minimum_protocol_version: 1,
            maximum_protocol_version: 2,
            connection_token: build_test_connection_token(),
            remote_caller: None,
        },
    };

    assert_eq!(
        serde_json::to_value(&ipc_request).expect("request encodes"),
        json!({
            "request_id": 1,
            "request_kind": {
                "Hello": {
                    "minimum_protocol_version": 1,
                    "maximum_protocol_version": 2,
                    "connection_token": "k7QxSecret",
                    "remote_caller": null
                }
            }
        })
    );
}

#[test]
fn a_hello_carrying_a_remote_caller_encodes_it_and_reads_it_back() {
    let ipc_request = IpcRequest {
        request_id: 1,
        request_kind: IpcRequestKind::Hello {
            minimum_protocol_version: 6,
            maximum_protocol_version: 6,
            connection_token: build_test_connection_token(),
            remote_caller: Some(RemoteCaller {
                granted_identity: "bob".to_string(),
                grant_token_hash: "a".repeat(64),
                has_whole_machine_grant: true,
                transfer_ticket: Some(ConnectionToken::from_secret("ticket")),
                grant_expires_at: None,
            }),
        },
    };

    assert_eq!(
        serde_json::to_value(&ipc_request).expect("request encodes"),
        json!({
            "request_id": 1,
            "request_kind": {
                "Hello": {
                    "minimum_protocol_version": 6,
                    "maximum_protocol_version": 6,
                    "connection_token": "k7QxSecret",
                    "remote_caller": {
                        "granted_identity": "bob",
                        "grant_token_hash": "a".repeat(64),
                        "has_whole_machine_grant": true,
                        "transfer_ticket": "ticket",
                        "grant_expires_at": null
                    }
                }
            }
        })
    );
    assert_eq!(round_trip_wire_message(&ipc_request), ipc_request);
}

#[test]
fn a_remote_caller_without_its_grant_expiry_does_not_decode() {
    let decode_result = serde_json::from_value::<RemoteCaller>(json!({
        "granted_identity": "bob",
        "grant_token_hash": "a".repeat(64),
        "has_whole_machine_grant": true,
        "transfer_ticket": "ticket"
    }));

    assert_eq!(
        decode_result
            .expect_err("a remote caller names its grant expiry")
            .to_string(),
        "missing field `grant_expires_at`"
    );
}

#[test]
fn a_hello_without_a_remote_caller_field_reads_as_none() {
    let decoded_request: IpcRequest = serde_json::from_value(json!({
        "request_id": 1,
        "request_kind": {
            "Hello": {
                "minimum_protocol_version": 5,
                "maximum_protocol_version": 5,
                "connection_token": "k7QxSecret",
                "is_remote": true,
                "granted_identity": "bob"
            }
        }
    }))
    .expect("a Hello of a build without the field decodes");

    assert_eq!(
        decoded_request,
        IpcRequest {
            request_id: 1,
            request_kind: IpcRequestKind::Hello {
                minimum_protocol_version: 5,
                maximum_protocol_version: 5,
                connection_token: build_test_connection_token(),
                remote_caller: None,
            },
        }
    );
}

#[test]
fn a_remote_caller_missing_a_field_is_refused_naming_the_field() {
    let decode_attempt: Result<IpcRequest, _> = serde_json::from_value(json!({
        "request_id": 1,
        "request_kind": {
            "Hello": {
                "minimum_protocol_version": 6,
                "maximum_protocol_version": 6,
                "connection_token": "k7QxSecret",
                "remote_caller": {
                    "granted_identity": "bob",
                    "has_whole_machine_grant": false,
                    "transfer_ticket": null
                }
            }
        }
    }));

    assert_eq!(
        decode_attempt
            .expect_err("a caller without its grant hash decoded")
            .to_string(),
        "missing field `grant_token_hash`"
    );
}

#[test]
fn a_hello_whose_token_is_not_a_string_is_refused() {
    let decode_attempt: Result<IpcRequest, _> = serde_json::from_str(
        r#"{"request_id":1,"request_kind":{"Hello":{"minimum_protocol_version":2,"maximum_protocol_version":2,"connection_token":5}}}"#,
    );

    let decode_error =
        decode_attempt.expect_err("a number where the token goes decoded instead of failing");
    assert_eq!(
        decode_error.to_string(),
        "invalid type: integer `5`, expected a string at line 1 column 119"
    );
}

#[test]
fn attach_request_round_trips() {
    let ipc_request = IpcRequest {
        request_id: 4,
        request_kind: IpcRequestKind::Attach {
            viewport_size: Size {
                column_count: 80,
                row_count: 24,
            },
            resume_client_id: None,
            resume_token: None,
            pane_area: None,
            can_pan_panes: false,
            graphics_capabilities: crate::protocol::GraphicsCapabilities::default(),
            cell_size: None,
            link_timeout_ms: None,
            max_frames_per_second: 60,
            placement_preview_target: None,
            painted_input_view: None,
            is_viewer_local_input_mode_on: false,
            viewer_consent: ViewerConsent {
                can_server_act_on_viewer: false,
                should_auto_forward_ports: false,
                can_server_write_clipboard: true,
                should_show_system_notifications: false,
            },
        },
    };

    assert_eq!(round_trip_wire_message(&ipc_request), ipc_request);
}

#[test]
fn attach_and_resize_keep_cell_measurements_and_default_omitted_optional_fields() {
    let cell_size = koshi_core::geometry::PixelCellSize::from_pixel_dimensions(10, 20)
        .expect("positive cell dimensions");
    let attach_request = IpcRequest {
        request_id: 4,
        request_kind: IpcRequestKind::Attach {
            viewport_size: Size {
                column_count: 80,
                row_count: 24,
            },
            resume_client_id: None,
            resume_token: None,
            pane_area: None,
            can_pan_panes: false,
            graphics_capabilities: crate::protocol::GraphicsCapabilities::default(),
            cell_size: Some(cell_size),
            link_timeout_ms: None,
            max_frames_per_second: 60,
            placement_preview_target: None,
            painted_input_view: None,
            is_viewer_local_input_mode_on: false,
            viewer_consent: ViewerConsent {
                can_server_act_on_viewer: false,
                should_auto_forward_ports: false,
                can_server_write_clipboard: true,
                should_show_system_notifications: false,
            },
        },
    };
    let resize_request = IpcRequest {
        request_id: 6,
        request_kind: IpcRequestKind::Resize {
            viewport_size: Size {
                column_count: 120,
                row_count: 40,
            },
            pane_area: None,
            can_pan_panes: false,
            cell_size: Some(cell_size),
        },
    };

    assert_eq!(round_trip_wire_message(&attach_request), attach_request);
    assert_eq!(round_trip_wire_message(&resize_request), resize_request);
    assert_eq!(
        serde_json::to_value(&attach_request).expect("attach encodes")["request_kind"]["Attach"]
            ["cell_size"],
        json!({ "pixel_width": 10, "pixel_height": 20 })
    );
    assert_eq!(
        serde_json::from_str::<IpcRequest>(
            r#"{"request_id":4,"request_kind":{"Attach":{"viewport_size":{"column_count":80,"row_count":24},"max_frames_per_second":60,"painted_input_view":null,"is_viewer_local_input_mode_on":false,"can_pan_panes":false,"viewer_consent":{"can_server_act_on_viewer":false,"should_auto_forward_ports":false, "can_server_write_clipboard": true,"should_show_system_notifications":false}}}}"#,
        )
        .expect("an attach naming only its viewport decodes"),
        IpcRequest {
            request_id: 4,
            request_kind: IpcRequestKind::Attach {
                viewport_size: Size { column_count: 80, row_count: 24 },
                resume_client_id: None,
                resume_token: None,
                pane_area: None,
                can_pan_panes: false,
                graphics_capabilities: crate::protocol::GraphicsCapabilities::default(),
                cell_size: None,
                link_timeout_ms: None,
                max_frames_per_second: 60,
                placement_preview_target: None,
                painted_input_view: None,
                is_viewer_local_input_mode_on: false,                viewer_consent: ViewerConsent { can_server_act_on_viewer: false, should_auto_forward_ports: false, can_server_write_clipboard: true, should_show_system_notifications: false },

            },
        }
    );
    assert_eq!(
        serde_json::from_str::<IpcRequest>(
            r#"{"request_id":6,"request_kind":{"Resize":{"viewport_size":{"column_count":120,"row_count":40},"can_pan_panes":false}}}"#,
        )
        .expect("a resize naming only its viewport and its pan claim decodes"),
        IpcRequest {
            request_id: 6,
            request_kind: IpcRequestKind::Resize {
                viewport_size: Size {
                    column_count: 120,
                    row_count: 40,
                },
                pane_area: None,
                can_pan_panes: false,
                cell_size: None,
            },
        }
    );
}

#[test]
fn an_attach_request_naming_a_client_to_come_back_as_round_trips() {
    let ipc_request = IpcRequest {
        request_id: 4,
        request_kind: IpcRequestKind::Attach {
            viewport_size: Size {
                column_count: 80,
                row_count: 24,
            },
            resume_client_id: Some(ClientId::from_uuid(build_fixed_test_uuid())),
            resume_token: None,
            pane_area: None,
            can_pan_panes: false,
            graphics_capabilities: crate::protocol::GraphicsCapabilities::default(),
            cell_size: None,
            link_timeout_ms: None,
            max_frames_per_second: 60,
            placement_preview_target: None,
            painted_input_view: None,
            is_viewer_local_input_mode_on: false,
            viewer_consent: ViewerConsent {
                can_server_act_on_viewer: false,
                should_auto_forward_ports: false,
                can_server_write_clipboard: true,
                should_show_system_notifications: false,
            },
        },
    };

    assert_eq!(round_trip_wire_message(&ipc_request), ipc_request);
}

#[test]
fn an_attach_request_carrying_a_resume_token_keeps_the_secret_whole() {
    let ipc_request = IpcRequest {
        request_id: 4,
        request_kind: IpcRequestKind::Attach {
            viewport_size: Size {
                column_count: 80,
                row_count: 24,
            },
            resume_client_id: Some(ClientId::from_uuid(build_fixed_test_uuid())),
            resume_token: Some(build_test_connection_token()),
            pane_area: None,
            can_pan_panes: false,
            graphics_capabilities: crate::protocol::GraphicsCapabilities::default(),
            cell_size: None,
            link_timeout_ms: None,
            max_frames_per_second: 60,
            placement_preview_target: None,
            painted_input_view: None,
            is_viewer_local_input_mode_on: false,
            viewer_consent: ViewerConsent {
                can_server_act_on_viewer: false,
                should_auto_forward_ports: false,
                can_server_write_clipboard: true,
                should_show_system_notifications: false,
            },
        },
    };

    let IpcRequestKind::Attach {
        resume_token: Some(carried_resume_token),
        ..
    } = round_trip_wire_message(&ipc_request).request_kind
    else {
        panic!("an attach carrying a resume token decodes as one");
    };

    assert_eq!(
        carried_resume_token.expose_secret(),
        build_test_connection_token().expose_secret()
    );
}

#[test]
fn an_attach_request_written_without_a_resume_token_beside_a_resume_decodes_as_no_token() {
    // An attach written with `resume_client_id` and without `resume_token` decodes with
    // `resume_token: None`.
    let decoded_wire_message: IpcRequest = serde_json::from_str(
        r#"{"request_id":4,"request_kind":{"Attach":{"viewport_size":{"column_count":80,"row_count":24},"max_frames_per_second":60,"painted_input_view":null,"is_viewer_local_input_mode_on":false,"can_pan_panes":false,"viewer_consent":{"can_server_act_on_viewer":false,"should_auto_forward_ports":false, "can_server_write_clipboard": true,"should_show_system_notifications":false},"resume_client_id":"00000000-0000-0000-0000-000000000001"}}}"#,
    )
    .expect("an attach without the resume token field decodes");

    assert_eq!(
        decoded_wire_message,
        IpcRequest {
            request_id: 4,
            request_kind: IpcRequestKind::Attach {
                viewport_size: Size {
                    column_count: 80,
                    row_count: 24
                },
                resume_client_id: Some(ClientId::from_uuid(build_fixed_test_uuid())),
                resume_token: None,
                pane_area: None,
                can_pan_panes: false,
                graphics_capabilities: crate::protocol::GraphicsCapabilities::default(),
                cell_size: None,
                link_timeout_ms: None,
                max_frames_per_second: 60,
                placement_preview_target: None,
                painted_input_view: None,
                is_viewer_local_input_mode_on: false,
                viewer_consent: ViewerConsent {
                    can_server_act_on_viewer: false,
                    should_auto_forward_ports: false,
                    can_server_write_clipboard: true,
                    should_show_system_notifications: false
                },
            },
        }
    );
}

#[test]
fn an_attach_naming_no_frame_rate_is_refused() {
    let decode_attempt: Result<IpcRequest, _> = serde_json::from_str(
        r#"{"request_id":4,"request_kind":{"Attach":{"viewport_size":{"column_count":80,"row_count":24},"can_pan_panes":false}}}"#,
    );

    let decode_error = decode_attempt.expect_err("an attach with no frame rate decoded");
    assert_eq!(
        decode_error.to_string(),
        "missing field `max_frames_per_second` at line 1 column 115"
    );
}

#[test]
fn an_attach_naming_an_unknown_pane_area_is_refused() {
    let decode_attempt: Result<IpcRequest, _> = serde_json::from_str(
        r#"{"request_id":1,"request_kind":{"Attach":{"viewport_size":{"column_count":120,"row_count":40},"pane_area":"Bogus"}}}"#,
    );

    let decode_error = decode_attempt.expect_err("an unknown pane area decoded instead of failing");
    assert_eq!(
        decode_error.to_string(),
        "unknown variant `Bogus`, expected `Reported` or `Starving` at line 1 column 113"
    );
}

#[test]
fn an_attach_request_reporting_a_pane_area_round_trips() {
    let reported_pane_area_request = IpcRequest {
        request_id: 1,
        request_kind: IpcRequestKind::Attach {
            viewport_size: Size {
                column_count: 120,
                row_count: 40,
            },
            resume_client_id: None,
            resume_token: None,
            pane_area: Some(PaneArea::Reported(Size {
                column_count: 100,
                row_count: 30,
            })),
            can_pan_panes: false,
            graphics_capabilities: crate::protocol::GraphicsCapabilities::default(),
            cell_size: None,
            link_timeout_ms: None,
            max_frames_per_second: 60,
            placement_preview_target: None,
            painted_input_view: None,
            is_viewer_local_input_mode_on: false,
            viewer_consent: ViewerConsent {
                can_server_act_on_viewer: false,
                should_auto_forward_ports: false,
                can_server_write_clipboard: true,
                should_show_system_notifications: false,
            },
        },
    };

    assert_eq!(
        serde_json::to_value(&reported_pane_area_request).expect("the attach encodes"),
        json!({
            "request_id": 1,
            "request_kind": {
                "Attach": {
                    "viewport_size": { "column_count": 120, "row_count": 40 },
                    "max_frames_per_second": 60,
                    "resume_client_id": null,
                    "resume_token": null,
                    "pane_area": { "Reported": { "column_count": 100, "row_count": 30 } },
                    "placement_preview_target": null,
                    "painted_input_view": null,
                    "is_viewer_local_input_mode_on": false, "can_pan_panes": false,
                    "viewer_consent": {"can_server_act_on_viewer": false, "should_auto_forward_ports": false, "can_server_write_clipboard": true, "should_show_system_notifications": false}
                }
            }
        })
    );
    assert_eq!(
        round_trip_wire_message(&reported_pane_area_request),
        reported_pane_area_request
    );

    let starving_pane_area_request = IpcRequest {
        request_id: 1,
        request_kind: IpcRequestKind::Attach {
            viewport_size: Size {
                column_count: 120,
                row_count: 40,
            },
            resume_client_id: None,
            resume_token: None,
            pane_area: Some(PaneArea::Starving),
            can_pan_panes: false,
            graphics_capabilities: crate::protocol::GraphicsCapabilities::default(),
            cell_size: None,
            link_timeout_ms: None,
            max_frames_per_second: 60,
            placement_preview_target: None,
            painted_input_view: None,
            is_viewer_local_input_mode_on: false,
            viewer_consent: ViewerConsent {
                can_server_act_on_viewer: false,
                should_auto_forward_ports: false,
                can_server_write_clipboard: true,
                should_show_system_notifications: false,
            },
        },
    };

    assert_eq!(
        serde_json::to_value(&starving_pane_area_request).expect("the attach encodes"),
        json!({
            "request_id": 1,
            "request_kind": {
                "Attach": {
                    "viewport_size": { "column_count": 120, "row_count": 40 },
                    "max_frames_per_second": 60,
                    "resume_client_id": null,
                    "resume_token": null,
                    "pane_area": "Starving",
                    "placement_preview_target": null,
                    "painted_input_view": null,
                    "is_viewer_local_input_mode_on": false, "can_pan_panes": false,
                    "viewer_consent": {"can_server_act_on_viewer": false, "should_auto_forward_ports": false, "can_server_write_clipboard": true, "should_show_system_notifications": false}
                }
            }
        })
    );
    assert_eq!(
        round_trip_wire_message(&starving_pane_area_request),
        starving_pane_area_request
    );
}

#[test]
fn restart_request_round_trips() {
    let ipc_request = IpcRequest {
        request_id: 5,
        request_kind: IpcRequestKind::Restart,
    };

    assert_eq!(round_trip_wire_message(&ipc_request), ipc_request);
    assert_eq!(
        serde_json::to_value(&ipc_request).expect("request encodes"),
        json!({ "request_id": 5, "request_kind": "Restart" })
    );
}

#[test]
fn restarting_response_round_trips() {
    let ipc_response = IpcResponse {
        request_id: Some(5),
        answer_result: IpcResult::Restarting,
    };

    assert_eq!(round_trip_wire_message(&ipc_response), ipc_response);
    assert_eq!(
        serde_json::to_value(&ipc_response).expect("response encodes"),
        json!({ "request_id": 5, "answer_result": "Restarting" })
    );
}

#[test]
fn attached_response_round_trips() {
    let ipc_response = IpcResponse {
        request_id: Some(4),
        answer_result: IpcResult::Attached {
            held_panes: Vec::new(),
            client_id: ClientId::new(),
            session_id: SessionId::new(),
            notification_queue: build_fixed_session_notification_queue(),
            resume_token: None,
            pane_area: None,
            client_origin: ClientOrigin::Remote {
                has_whole_machine_grant: false,
            },
            session_os_family: OsFamily::Posix,
            last_taken_request_id: None,
            session_uptime: None,
        },
    };

    assert_eq!(round_trip_wire_message(&ipc_response), ipc_response);
}

#[test]
fn an_attached_response_carrying_a_resume_token_keeps_the_secret_whole() {
    let ipc_response = IpcResponse {
        request_id: Some(4),
        answer_result: IpcResult::Attached {
            held_panes: Vec::new(),
            client_id: ClientId::from_uuid(build_fixed_test_uuid()),
            session_id: SessionId::from_uuid(build_fixed_test_uuid()),
            notification_queue: build_fixed_session_notification_queue(),
            resume_token: Some(build_test_connection_token()),
            pane_area: None,
            client_origin: ClientOrigin::Local { is_same_user: true },
            session_os_family: OsFamily::Posix,
            last_taken_request_id: None,
            session_uptime: None,
        },
    };

    let IpcResult::Attached {
        resume_token: Some(carried_resume_token),
        ..
    } = round_trip_wire_message(&ipc_response).answer_result
    else {
        panic!("an attached answer carrying a resume token decodes as one");
    };

    assert_eq!(
        carried_resume_token.expose_secret(),
        build_test_connection_token().expose_secret()
    );
}

#[test]
fn an_attached_response_written_without_the_resume_token_decodes_as_no_token() {
    // An attached answer written without `resume_token` decodes with
    // `resume_token: None`.
    let decoded_wire_message: IpcResponse = serde_json::from_str(
        r#"{"request_id":4,"answer_result":{"Attached":{"client_id":"00000000-0000-0000-0000-000000000001","session_id":"00000000-0000-0000-0000-000000000001","notification_queue":{"owner":{"Session":"00000000-0000-0000-0000-000000000001"},"epoch":"00000000-0000-0000-0000-000000000001","revision":0,"queued_entries":[]},"held_panes":[],"client_origin":{"Local":{"is_same_user":true}},"session_os_family":"Windows"}}}"#,
    )
    .expect("an attached answer without the resume token field decodes");

    assert_eq!(
        decoded_wire_message,
        IpcResponse {
            request_id: Some(4),
            answer_result: IpcResult::Attached {
                held_panes: Vec::new(),
                client_id: ClientId::from_uuid(build_fixed_test_uuid()),
                session_id: SessionId::from_uuid(build_fixed_test_uuid()),
                notification_queue: serde_json::from_value(json!({
                    "owner": { "Session": "00000000-0000-0000-0000-000000000001" },
                    "epoch": "00000000-0000-0000-0000-000000000001",
                    "revision": 0,
                    "queued_entries": []
                }))
                .expect("an empty queue decodes"),
                resume_token: None,
                pane_area: None,
                client_origin: ClientOrigin::Local { is_same_user: true },
                session_os_family: OsFamily::Windows,
                last_taken_request_id: None,
                session_uptime: None,
            },
        }
    );
}

#[test]
fn an_attach_envelope_carrying_an_authority_field_is_refused() {
    // The envelope's own fields are fixed: an attach frame that adds one beside
    // `request_id` and `request_kind` fails to decode.
    let decode_attempt: Result<IpcRequest, _> = serde_json::from_str(
        r#"{"request_id":4,"tier":"admin","request_kind":{"Attach":{"viewport_size":{"column_count":80,"row_count":24}}}}"#,
    );

    // The same frame without `tier` decodes in
    // `an_attach_naming_its_own_authority_carries_none_of_it`.
    let decode_error =
        decode_attempt.expect_err("an unknown envelope field decoded instead of failing");
    assert_eq!(
        decode_error.to_string(),
        "unknown field `tier`, expected `request_id` or `request_kind` at line 1 column 22"
    );
}

#[test]
fn an_attach_envelope_naming_where_it_connected_from_is_refused() {
    // An attach frame naming `origin` beside `request_id` and `request_kind` fails to
    // decode.
    let decode_attempt: Result<IpcRequest, _> = serde_json::from_str(
        r#"{"request_id":4,"origin":"Remote","request_kind":{"Attach":{"viewport_size":{"column_count":80,"row_count":24}}}}"#,
    );

    let decode_error =
        decode_attempt.expect_err("an unknown envelope field decoded instead of failing");
    assert_eq!(
        decode_error.to_string(),
        "unknown field `origin`, expected `request_id` or `request_kind` at line 1 column 24"
    );
}

#[test]
fn an_attach_naming_where_it_connected_from_carries_none_of_it() {
    // An `origin` inside the `Attach` payload is ignored. The decoded request
    // holds the viewport size and nothing of it.
    let attach_request_with_origin: IpcRequest = serde_json::from_str(
        r#"{"request_id":4,"request_kind":{"Attach":{"viewport_size":{"column_count":80,"row_count":24},"max_frames_per_second":60,"painted_input_view":null,"is_viewer_local_input_mode_on":false,"can_pan_panes":false,"viewer_consent":{"can_server_act_on_viewer":false,"should_auto_forward_ports":false, "can_server_write_clipboard": true,"should_show_system_notifications":false},"origin":"Remote"}}}"#,
    )
    .expect("an attach carrying an extra field still decodes");

    assert_eq!(
        attach_request_with_origin,
        IpcRequest {
            request_id: 4,
            request_kind: IpcRequestKind::Attach {
                viewport_size: Size {
                    column_count: 80,
                    row_count: 24
                },
                resume_client_id: None,
                resume_token: None,
                pane_area: None,
                can_pan_panes: false,
                graphics_capabilities: crate::protocol::GraphicsCapabilities::default(),
                cell_size: None,
                link_timeout_ms: None,
                max_frames_per_second: 60,
                placement_preview_target: None,
                painted_input_view: None,
                is_viewer_local_input_mode_on: false,
                viewer_consent: ViewerConsent {
                    can_server_act_on_viewer: false,
                    should_auto_forward_ports: false,
                    can_server_write_clipboard: true,
                    should_show_system_notifications: false
                },
            },
        }
    );
}

#[test]
fn an_attach_naming_its_own_authority_carries_none_of_it() {
    // A field inside the `Attach` payload that this build does not have is
    // ignored. The decoded request holds the viewport size and nothing of it.
    let attach_request_with_tier: IpcRequest = serde_json::from_str(
        r#"{"request_id":4,"request_kind":{"Attach":{"viewport_size":{"column_count":80,"row_count":24},"max_frames_per_second":60,"painted_input_view":null,"is_viewer_local_input_mode_on":false,"can_pan_panes":false,"viewer_consent":{"can_server_act_on_viewer":false,"should_auto_forward_ports":false, "can_server_write_clipboard": true,"should_show_system_notifications":false},"tier":"admin"}}}"#,
    )
    .expect("an attach carrying an extra field still decodes");

    let attach_request_without_tier: IpcRequest = serde_json::from_str(
        r#"{"request_id":4,"request_kind":{"Attach":{"viewport_size":{"column_count":80,"row_count":24},"max_frames_per_second":60,"painted_input_view":null,"is_viewer_local_input_mode_on":false,"can_pan_panes":false,"viewer_consent":{"can_server_act_on_viewer":false,"should_auto_forward_ports":false, "can_server_write_clipboard": true,"should_show_system_notifications":false}}}}"#,
    )
    .expect("the same attach without the extra field decodes");

    let expected_attach_request = IpcRequest {
        request_id: 4,
        request_kind: IpcRequestKind::Attach {
            viewport_size: Size {
                column_count: 80,
                row_count: 24,
            },
            resume_client_id: None,
            resume_token: None,
            pane_area: None,
            can_pan_panes: false,
            graphics_capabilities: crate::protocol::GraphicsCapabilities::default(),
            cell_size: None,
            link_timeout_ms: None,
            max_frames_per_second: 60,
            placement_preview_target: None,
            painted_input_view: None,
            is_viewer_local_input_mode_on: false,
            viewer_consent: ViewerConsent {
                can_server_act_on_viewer: false,
                should_auto_forward_ports: false,
                can_server_write_clipboard: true,
                should_show_system_notifications: false,
            },
        },
    };

    assert_eq!(
        attach_request_with_tier, expected_attach_request,
        "the authority field left nothing behind in the decoded request"
    );
    assert_eq!(
        attach_request_without_tier, expected_attach_request,
        "the two frames decode to the same request"
    );
}

#[test]
fn keyboard_request_round_trips() {
    let ipc_request = IpcRequest {
        request_id: 5,
        request_kind: IpcRequestKind::Keyboard {
            key_inputs: vec![build_control_c_key_input(), build_control_c_key_input()],
            painted_input_pane_moved_by_others_count: 0,
        },
    };

    assert_eq!(round_trip_wire_message(&ipc_request), ipc_request);
}

#[test]
fn a_keyboard_request_names_its_events_key_inputs_and_painted_count_on_the_wire() {
    let request_kind = IpcRequestKind::Keyboard {
        key_inputs: vec![build_control_c_key_input()],
        painted_input_pane_moved_by_others_count: 7,
    };

    assert_eq!(
        serde_json::to_value(&request_kind).expect("request encodes"),
        json!({
            "Keyboard": {
                "key_inputs": [serde_json::to_value(build_control_c_key_input())
                    .expect("key input encodes")],
                "painted_input_pane_moved_by_others_count": 7
            }
        })
    );
}

#[test]
fn a_keyboard_or_paste_request_without_its_painted_count_is_refused() {
    let keyboard_json = json!({
        "Keyboard": {
            "key_inputs": [serde_json::to_value(build_control_c_key_input())
                .expect("key input encodes")]
        }
    });
    let paste_json = json!({ "Paste": { "pasted_text": "ls" } });

    for request_json in [keyboard_json, paste_json] {
        let decode_error = serde_json::from_value::<IpcRequestKind>(request_json)
            .expect_err("a request without its painted count decoded instead of failing");
        assert_eq!(
            decode_error.to_string(),
            "missing field `painted_input_pane_moved_by_others_count`"
        );
    }
}

#[test]
fn an_attach_or_a_resize_without_its_pan_claim_is_refused() {
    let viewport_size = json!({ "column_count": 80, "row_count": 24 });
    for request_json in [
        json!({ "Attach": { "viewport_size": viewport_size } }),
        json!({ "Resize": { "viewport_size": viewport_size } }),
    ] {
        let decode_error = serde_json::from_value::<IpcRequestKind>(request_json)
            .expect_err("a request without its pan claim decoded instead of failing");

        assert_eq!(decode_error.to_string(), "missing field `can_pan_panes`");
    }
}

#[test]
fn an_attach_without_its_painted_input_view_is_refused() {
    let attach_json = json!({
        "Attach": {
            "viewport_size": { "column_count": 80, "row_count": 24 },
            "max_frames_per_second": 60,
            "placement_preview_target": null,
            "can_pan_panes": false
        }
    });

    let decode_error = serde_json::from_value::<IpcRequestKind>(attach_json)
        .expect_err("an attach without its painted typed pane decoded instead of failing");

    assert_eq!(
        decode_error.to_string(),
        "missing field `painted_input_view`"
    );
}

#[test]
fn an_attach_without_its_viewer_local_input_mode_is_refused() {
    let attach_json = json!({
        "Attach": {
            "viewport_size": { "column_count": 80, "row_count": 24 },
            "max_frames_per_second": 60,
            "placement_preview_target": null,
            "painted_input_view": null,
            "can_pan_panes": false
        }
    });

    let decode_error = serde_json::from_value::<IpcRequestKind>(attach_json)
        .expect_err("an attach without its local input mode decoded instead of failing");

    assert_eq!(
        decode_error.to_string(),
        "missing field `is_viewer_local_input_mode_on`"
    );
}

#[test]
fn a_keyboard_request_carries_every_reported_field() {
    let all_modifier_flags = KeyModifierFlags::from_bits(0b1111_1111);
    let ipc_request = IpcRequest {
        request_id: 5,
        request_kind: IpcRequestKind::Keyboard {
            key_inputs: vec![KeyInput {
                key: KeyIdentity::Key(Key::Char('1')),
                key_event_kind: KeyEventKind::Release,
                shifted_key: Some('!'),
                base_layout_key: Some('q'),
                associated_text: "e\u{301}".to_string(),
                modifier_flags: all_modifier_flags,
                input_sequence: None,
            }],
            painted_input_pane_moved_by_others_count: 0,
        },
    };

    assert_eq!(round_trip_wire_message(&ipc_request), ipc_request);
}

/// The complete key event a viewer reads for `Ctrl+c`: a press, with no
/// alternative keys and no associated text.
fn build_control_c_key_input() -> KeyInput {
    KeyInput {
        key: KeyIdentity::Key(Key::Char('c')),
        key_event_kind: KeyEventKind::Press,
        shifted_key: None,
        base_layout_key: None,
        associated_text: String::new(),
        modifier_flags: KeyModifierFlags::CTRL,
        input_sequence: None,
    }
}

#[test]
fn resize_request_round_trips() {
    let ipc_request = IpcRequest {
        request_id: 6,
        request_kind: IpcRequestKind::Resize {
            viewport_size: Size {
                column_count: 120,
                row_count: 40,
            },
            pane_area: None,
            can_pan_panes: false,
            cell_size: None,
        },
    };

    assert_eq!(round_trip_wire_message(&ipc_request), ipc_request);
}

#[test]
fn a_resize_request_reporting_a_starving_pane_area_round_trips() {
    let ipc_request = IpcRequest {
        request_id: 6,
        request_kind: IpcRequestKind::Resize {
            viewport_size: Size {
                column_count: 2,
                row_count: 2,
            },
            pane_area: Some(PaneArea::Starving),
            can_pan_panes: false,
            cell_size: None,
        },
    };

    assert_eq!(round_trip_wire_message(&ipc_request), ipc_request);
    assert_eq!(
        serde_json::to_value(&ipc_request).expect("request encodes"),
        json!({
            "request_id": 6,
            "request_kind": {
                "Resize": { "viewport_size": { "column_count": 2, "row_count": 2 }, "pane_area": "Starving", "can_pan_panes": false }
            }
        })
    );
}

#[test]
fn every_mouse_action_round_trips() {
    for mouse_action in list_every_mouse_action() {
        assert_eq!(round_trip_wire_message(&mouse_action), mouse_action);
    }
}

#[test]
fn a_mouse_request_keeps_its_round_in_the_order_it_was_sent() {
    // Three actions that differ from one another: a reordered or dropped one
    // changes the decoded round.
    let pane_id = PaneId::from_uuid(build_fixed_test_uuid());
    let ipc_request = IpcRequest {
        request_id: 7,
        request_kind: IpcRequestKind::Mouse(vec![
            WireMouseAction::Scroll {
                pane_id,
                is_scrolling_up: true,
                scroll_line_count: 3,
            },
            WireMouseAction::Command(Box::new(Command::ToggleLockMode(
                ToggleLockModeArgs::default(),
            ))),
            WireMouseAction::Resize {
                pane_id,
                border_side: Direction::Left,
                resize_step: -1,
                requested_cell_count: 2,
            },
        ]),
    };

    assert_eq!(round_trip_wire_message(&ipc_request), ipc_request);
}

#[test]
fn a_mouse_action_carrying_an_unknown_field_ignores_it() {
    let scroll_request_with_pixels: IpcRequest = serde_json::from_str(
        r#"{"request_id":7,"request_kind":{"Mouse":[{"Scroll":{"pane_id":"00000000-0000-0000-0000-000000000001","is_scrolling_up":true,"scroll_line_count":3,"pixels":9}}]}}"#,
    )
    .expect("a field this build does not know is ignored");

    let scroll_request: IpcRequest = serde_json::from_str(
        r#"{"request_id":7,"request_kind":{"Mouse":[{"Scroll":{"pane_id":"00000000-0000-0000-0000-000000000001","is_scrolling_up":true,"scroll_line_count":3}}]}}"#,
    )
    .expect("the same round without the extra field decodes");

    assert_eq!(
        scroll_request_with_pixels, scroll_request,
        "the extra field left nothing behind in the decoded round"
    );
    assert_eq!(
        scroll_request,
        IpcRequest {
            request_id: 7,
            request_kind: IpcRequestKind::Mouse(vec![WireMouseAction::Scroll {
                pane_id: PaneId::from_uuid(build_fixed_test_uuid()),
                is_scrolling_up: true,
                scroll_line_count: 3,
            }]),
        }
    );
}

#[test]
fn pane_commands_round_trip_inside_a_submit_command_request() {
    let pane_commands = [
        Command::MovePane(MovePaneArgs {
            pane_id: Some(PaneId::from_uuid(build_fixed_test_uuid())),
            direction: Direction::Left,
        }),
        Command::PlacePane(PlacePaneArgs {
            source_pane_id: Some(PaneId::from_uuid(build_fixed_test_uuid())),
            placement_target: PanePlacementTarget::Tiled(TiledPlacementTarget::Split {
                destination_tab_id: TabId::from_uuid(build_fixed_test_uuid()),
                anchor: PanePlacementAnchor::Tab,
                direction: Direction::Down,
            }),
        }),
        Command::ScrollPane(ScrollPaneArgs {
            pane_id: Some(PaneId::from_uuid(build_fixed_test_uuid())),
            scroll_line_count: -7,
        }),
    ];

    for (request_id, pane_command) in pane_commands.into_iter().enumerate() {
        let ipc_request = IpcRequest {
            request_id: request_id as u64,
            request_kind: IpcRequestKind::SubmitCommand {
                command_envelope: Box::new(CommandEnvelope::from_parts(
                    CommandId::from_uuid(build_fixed_test_uuid()),
                    CommandSource::ExternalCli {
                        session_id: None,
                        target_client_id: None,
                    },
                    pane_command,
                )),
                fired_action: None,
            },
        };
        assert_eq!(round_trip_wire_message(&ipc_request), ipc_request);
    }
}

#[test]
fn submit_command_request_round_trips() {
    let ipc_request = IpcRequest {
        request_id: 2,
        request_kind: IpcRequestKind::SubmitCommand {
            command_envelope: Box::new(build_test_command_envelope()),
            fired_action: None,
        },
    };

    assert_eq!(round_trip_wire_message(&ipc_request), ipc_request);
}

#[test]
fn discovery_request_round_trips() {
    let ipc_request = IpcRequest {
        request_id: 3,
        request_kind: IpcRequestKind::Discovery,
    };

    assert_eq!(round_trip_wire_message(&ipc_request), ipc_request);
}

#[test]
fn discovery_request_encodes_to_the_expected_shape() {
    let ipc_request = IpcRequest {
        request_id: 3,
        request_kind: IpcRequestKind::Discovery,
    };

    assert_eq!(
        serde_json::to_value(&ipc_request).expect("request encodes"),
        json!({ "request_id": 3, "request_kind": "Discovery" })
    );
}

#[test]
fn paste_request_round_trips_its_text_whole() {
    let ipc_request = IpcRequest {
        request_id: 8,
        request_kind: IpcRequestKind::Paste {
            pasted_text: "hello\nworld\u{1b}[A\ttab \u{0} 日本語 🐚".to_string(),
            painted_input_pane_moved_by_others_count: 0,
            input_sequence: None,
        },
    };

    assert_eq!(round_trip_wire_message(&ipc_request), ipc_request);
}

#[test]
fn recent_events_request_round_trips() {
    let ipc_request = IpcRequest {
        request_id: 9,
        request_kind: IpcRequestKind::RecentEvents,
    };

    assert_eq!(round_trip_wire_message(&ipc_request), ipc_request);
    assert_eq!(
        serde_json::to_value(&ipc_request).expect("request encodes"),
        json!({ "request_id": 9, "request_kind": "RecentEvents" })
    );
}

#[test]
fn leaving_request_round_trips_with_whether_the_client_returns() {
    for is_returning in [false, true] {
        let ipc_request = IpcRequest {
            request_id: 10,
            request_kind: IpcRequestKind::Leaving { is_returning },
        };

        assert_eq!(round_trip_wire_message(&ipc_request), ipc_request);
        assert_eq!(
            serde_json::to_value(&ipc_request).expect("request encodes"),
            json!({
                "request_id": 10,
                "request_kind": { "Leaving": { "is_returning": is_returning } }
            })
        );
    }
}

#[test]
fn ping_request_round_trips_as_its_bare_name() {
    let ipc_request = IpcRequest {
        request_id: 11,
        request_kind: IpcRequestKind::Ping,
    };

    assert_eq!(round_trip_wire_message(&ipc_request), ipc_request);
    assert_eq!(
        serde_json::to_value(&ipc_request).expect("request encodes"),
        json!({ "request_id": 11, "request_kind": "Ping" })
    );
}

#[test]
fn attach_answer_received_request_round_trips_as_its_bare_name() {
    let ipc_request = IpcRequest {
        request_id: 4,
        request_kind: IpcRequestKind::AttachAnswerReceived,
    };

    assert_eq!(round_trip_wire_message(&ipc_request), ipc_request);
    assert_eq!(
        serde_json::to_value(&ipc_request).expect("request encodes"),
        json!({ "request_id": 4, "request_kind": "AttachAnswerReceived" })
    );
}

#[test]
fn attach_carries_a_link_timeout_only_when_it_has_one() {
    let build_attach = |link_timeout_ms: Option<u32>| IpcRequest {
        request_id: 2,
        request_kind: IpcRequestKind::Attach {
            viewport_size: Size {
                column_count: 80,
                row_count: 24,
            },
            resume_client_id: None,
            resume_token: None,
            pane_area: None,
            can_pan_panes: false,
            graphics_capabilities: crate::protocol::GraphicsCapabilities::default(),
            cell_size: None,
            link_timeout_ms,
            max_frames_per_second: 60,
            placement_preview_target: None,
            painted_input_view: None,
            is_viewer_local_input_mode_on: false,
            viewer_consent: ViewerConsent {
                can_server_act_on_viewer: false,
                should_auto_forward_ports: false,
                can_server_write_clipboard: true,
                should_show_system_notifications: false,
            },
        },
    };
    let attach_with_timeout = build_attach(Some(30_000));
    let attach_without_timeout = build_attach(None);

    assert_eq!(
        round_trip_wire_message(&attach_with_timeout),
        attach_with_timeout
    );
    assert_eq!(
        round_trip_wire_message(&attach_without_timeout),
        attach_without_timeout
    );
    let encoded_with_timeout = serde_json::to_value(&attach_with_timeout).expect("request encodes");
    assert_eq!(
        encoded_with_timeout["request_kind"]["Attach"]["link_timeout_ms"],
        json!(30_000)
    );
    let encoded_without_timeout =
        serde_json::to_value(&attach_without_timeout).expect("request encodes");
    assert_eq!(
        encoded_without_timeout["request_kind"]["Attach"].get("link_timeout_ms"),
        None
    );
}

#[test]
fn hello_response_round_trips() {
    let ipc_response = IpcResponse {
        request_id: Some(1),
        answer_result: IpcResult::Hello {
            protocol_version: PROTOCOL_VERSION,
            build_version: "0.3.0".to_string(),
            process_image_id: build_fixed_test_process_image_id(),
        },
    };

    assert_eq!(round_trip_wire_message(&ipc_response), ipc_response);
}

#[test]
fn a_hello_response_without_the_build_version_is_refused() {
    let decode_error = serde_json::from_str::<IpcResponse>(
        r#"{"request_id":1,"answer_result":{"Hello":{"protocol_version":4}}}"#,
    )
    .expect_err("every session server names its build");

    assert_eq!(
        decode_error.to_string(),
        "missing field `build_version` at line 1 column 63"
    );
}

#[test]
fn a_hello_response_without_the_process_image_id_is_refused() {
    let decode_error = serde_json::from_str::<IpcResponse>(
        r#"{"request_id":1,"answer_result":{"Hello":{"protocol_version":5,"build_version":"0.6.0"}}}"#,
    )
    .expect_err("every session server names its process image");

    assert_eq!(
        decode_error.to_string(),
        "missing field `process_image_id` at line 1 column 87"
    );
}

#[test]
fn a_hello_answer_carrying_an_unknown_field_ignores_it() {
    let decoded_wire_message: IpcResponse = serde_json::from_str(
        r#"{"request_id":1,"answer_result":{"Hello":{"protocol_version":2,"build_version":"0.3.0","process_image_id":"00000000-0000-0000-0000-000000000001","build_date":"2026-01-01"}}}"#,
    )
    .expect("a field this build does not know is ignored");

    assert_eq!(
        decoded_wire_message,
        IpcResponse {
            request_id: Some(1),
            answer_result: IpcResult::Hello {
                protocol_version: 2,
                build_version: "0.3.0".to_string(),
                process_image_id: build_fixed_test_process_image_id(),
            },
        }
    );
}

#[test]
fn applied_command_result_response_round_trips() {
    let ipc_response = IpcResponse {
        request_id: Some(2),
        answer_result: IpcResult::CommandResult(CommandResult::Ok {
            command_id: CommandId::new(),
            emitted_events: Vec::new(),
        }),
    };

    assert_eq!(round_trip_wire_message(&ipc_response), ipc_response);
}

#[test]
fn rejected_command_result_response_round_trips() {
    let ipc_response = IpcResponse {
        request_id: Some(2),
        answer_result: IpcResult::CommandResult(CommandResult::Rejected {
            command_id: CommandId::new(),
            reason: RejectReason::TargetNotFound,
            help: Some("name a session with --session".to_string()),
        }),
    };

    assert_eq!(round_trip_wire_message(&ipc_response), ipc_response);
}

#[test]
fn overview_response_round_trips() {
    let ipc_response = IpcResponse {
        request_id: Some(3),
        answer_result: IpcResult::Overview(build_empty_session_overview()),
    };

    assert_eq!(round_trip_wire_message(&ipc_response), ipc_response);
}

#[test]
fn a_layout_request_naming_one_tab_round_trips() {
    let ipc_request = IpcRequest {
        request_id: 4,
        request_kind: IpcRequestKind::Layout {
            tab_id: Some(TabId::from_uuid(build_fixed_test_uuid())),
        },
    };

    assert_eq!(round_trip_wire_message(&ipc_request), ipc_request);
}

#[test]
fn a_layout_request_naming_no_tab_round_trips() {
    let ipc_request = IpcRequest {
        request_id: 4,
        request_kind: IpcRequestKind::Layout { tab_id: None },
    };

    assert_eq!(round_trip_wire_message(&ipc_request), ipc_request);
}

#[test]
fn a_layout_request_encodes_to_the_expected_shape() {
    let ipc_request = IpcRequest {
        request_id: 4,
        request_kind: IpcRequestKind::Layout {
            tab_id: Some(TabId::from_uuid(build_fixed_test_uuid())),
        },
    };

    assert_eq!(
        serde_json::to_value(&ipc_request).expect("request encodes"),
        json!({
            "request_id": 4,
            "request_kind": { "Layout": { "tab_id": "00000000-0000-0000-0000-000000000001" } }
        })
    );
}

#[test]
fn a_layout_request_for_every_tab_encodes_a_null_tab() {
    let ipc_request = IpcRequest {
        request_id: 4,
        request_kind: IpcRequestKind::Layout { tab_id: None },
    };

    assert_eq!(
        serde_json::to_value(&ipc_request).expect("request encodes"),
        json!({ "request_id": 4, "request_kind": { "Layout": { "tab_id": null } } })
    );
}

#[test]
fn a_layout_request_carrying_an_unknown_field_ignores_it() {
    let decoded_wire_message: IpcRequest = serde_json::from_str(
        r#"{"request_id":4,"request_kind":{"Layout":{"tab_id":null,"junk":5}}}"#,
    )
    .expect("a field this build does not know is ignored");

    assert_eq!(
        decoded_wire_message,
        IpcRequest {
            request_id: 4,
            request_kind: IpcRequestKind::Layout { tab_id: None },
        }
    );
}

#[test]
fn a_layout_request_written_without_a_tab_decodes_as_every_tab() {
    let decoded_wire_message: IpcRequest =
        serde_json::from_str(r#"{"request_id":4,"request_kind":{"Layout":{}}}"#)
            .expect("a layout request naming no tab decodes");

    assert_eq!(
        decoded_wire_message,
        IpcRequest {
            request_id: 4,
            request_kind: IpcRequestKind::Layout { tab_id: None },
        }
    );
}

#[test]
fn a_request_envelope_carrying_an_unknown_field_is_still_refused() {
    // A misspelled `request_id` beside a correct one is refused.
    let decode_attempt: Result<IpcRequest, _> =
        serde_json::from_str(r#"{"request_id":4,"requst_id":9,"request_kind":"Discovery"}"#);

    let decode_error =
        decode_attempt.expect_err("an unknown envelope field decoded instead of failing");
    assert_eq!(
        decode_error.to_string(),
        "unknown field `requst_id`, expected `request_id` or `request_kind` at line 1 column 27"
    );
}

#[test]
fn layout_response_round_trips() {
    let ipc_response = IpcResponse {
        request_id: Some(4),
        answer_result: IpcResult::Layout(build_test_session_layout()),
    };

    assert_eq!(round_trip_wire_message(&ipc_response), ipc_response);
}

#[test]
fn recent_events_response_round_trips() {
    let ipc_response = IpcResponse {
        request_id: Some(9),
        answer_result: IpcResult::RecentEvents(vec![build_test_recent_event()]),
    };

    assert_eq!(round_trip_wire_message(&ipc_response), ipc_response);
}

#[test]
fn error_response_round_trips() {
    let ipc_response = IpcResponse {
        request_id: Some(1),
        answer_result: IpcResult::Error(IpcErrorPayload {
            code: IpcErrorCode::UnsupportedVersion,
            message: "this Koshi speaks protocol 1, the caller speaks 2".to_string(),
        }),
    };

    assert_eq!(round_trip_wire_message(&ipc_response), ipc_response);
}

#[test]
fn error_response_encodes_its_code_by_variant_name() {
    let ipc_response = IpcResponse {
        request_id: Some(4),
        answer_result: IpcResult::Error(IpcErrorPayload {
            code: IpcErrorCode::HelloRequired,
            message: "open the connection first".to_string(),
        }),
    };

    assert_eq!(
        serde_json::to_value(&ipc_response).expect("response encodes"),
        json!({
            "request_id": 4,
            "answer_result": {
                "Error": { "code": "HelloRequired", "message": "open the connection first" }
            }
        })
    );
}

#[test]
fn a_refusal_naming_the_other_users_setting_round_trips() {
    let ipc_response = IpcResponse {
        request_id: Some(7),
        answer_result: IpcResult::Error(IpcErrorPayload {
            code: IpcErrorCode::OtherUsersOff,
            message: "this Koshi serves only the user who started it".to_string(),
        }),
    };

    assert_eq!(round_trip_wire_message(&ipc_response), ipc_response);
    assert_eq!(
        serde_json::to_value(&ipc_response).expect("response encodes"),
        json!({
            "request_id": 7,
            "answer_result": {
                "Error": {
                    "code": "OtherUsersOff",
                    "message": "this Koshi serves only the user who started it"
                }
            }
        })
    );
}

/// A refusal code this build has no name for decodes as
/// `IpcErrorCode::Unknown`. The message beside it decodes whole.
#[test]
fn a_refusal_code_this_build_cannot_name_reads_as_unknown() {
    let ipc_error_payload: IpcErrorPayload =
        serde_json::from_str(r#"{"code":"rate_limited","message":"too many attach requests"}"#)
            .expect("error payload decodes");

    assert_eq!(
        ipc_error_payload,
        IpcErrorPayload {
            code: IpcErrorCode::Unknown,
            message: "too many attach requests".to_string(),
        }
    );
}

#[test]
fn a_refusal_written_without_a_code_reads_as_unknown() {
    let ipc_error_payload: IpcErrorPayload =
        serde_json::from_str(r#"{"message":"too many attach requests"}"#)
            .expect("a refusal without a code decodes");

    assert_eq!(
        ipc_error_payload,
        IpcErrorPayload {
            code: IpcErrorCode::Unknown,
            message: "too many attach requests".to_string(),
        }
    );
}

#[test]
fn a_refusal_written_without_a_message_is_refused() {
    let decode_attempt: Result<IpcErrorPayload, _> = serde_json::from_str(r#"{"code":"BadToken"}"#);

    let decode_error =
        decode_attempt.expect_err("a refusal without a message decoded instead of failing");
    assert_eq!(
        decode_error.to_string(),
        "missing field `message` at line 1 column 19"
    );
}

/// Each refusal code encodes to its variant name: `BadToken` reads
/// `"BadToken"`.
#[test]
fn every_refusal_code_encodes_to_its_own_wire_name() {
    // The match is exhaustive: a refusal code missing from it does not
    // compile.
    let expected_wire_name = |refusal_code: IpcErrorCode| match refusal_code {
        IpcErrorCode::BadToken => "BadToken",
        IpcErrorCode::UnsupportedVersion => "UnsupportedVersion",
        IpcErrorCode::UnsupportedKind => "UnsupportedKind",
        IpcErrorCode::MalformedRequest => "MalformedRequest",
        IpcErrorCode::RequestFailed => "RequestFailed",
        IpcErrorCode::NotFound => "NotFound",
        IpcErrorCode::HelloRequired => "HelloRequired",
        IpcErrorCode::OtherUsersOff => "OtherUsersOff",
        IpcErrorCode::Restarting => "Restarting",
        IpcErrorCode::ResourceLimit => "ResourceLimit",
        IpcErrorCode::Unknown => "Unknown",
    };

    for refusal_code in [
        IpcErrorCode::BadToken,
        IpcErrorCode::UnsupportedVersion,
        IpcErrorCode::UnsupportedKind,
        IpcErrorCode::MalformedRequest,
        IpcErrorCode::RequestFailed,
        IpcErrorCode::NotFound,
        IpcErrorCode::HelloRequired,
        IpcErrorCode::OtherUsersOff,
        IpcErrorCode::Restarting,
        IpcErrorCode::ResourceLimit,
        IpcErrorCode::Unknown,
    ] {
        assert_eq!(
            serde_json::to_value(refusal_code).expect("code encodes"),
            json!(expected_wire_name(refusal_code)),
        );
    }
}

#[test]
fn a_response_to_unreadable_bytes_names_no_request() {
    let ipc_response = IpcResponse {
        request_id: None,
        answer_result: IpcResult::Error(IpcErrorPayload {
            code: IpcErrorCode::MalformedRequest,
            message: "the request could not be read".to_string(),
        }),
    };

    assert_eq!(round_trip_wire_message(&ipc_response), ipc_response);
    assert_eq!(
        serde_json::to_value(&ipc_response).expect("response encodes")["request_id"],
        json!(null)
    );
}

/// The placement target of the fixed test pane and the fixed test tab.
fn build_test_placement_preview_target() -> PanePlacementPreviewTarget {
    PanePlacementPreviewTarget {
        source_pane_id: PaneId::from_uuid(build_fixed_test_uuid()),
        destination_tab_id: TabId::from_uuid(build_fixed_test_uuid()),
    }
}

/// A confirm of a swap of the fixed test pane, expecting an `80x22` tab with
/// an empty solve.
fn build_test_confirm_pane_placement() -> IpcRequestKind {
    IpcRequestKind::ConfirmPanePlacement {
        command_id: CommandId::from_uuid(build_fixed_test_uuid()),
        source_pane_id: PaneId::from_uuid(build_fixed_test_uuid()),
        placement_target: TiledPlacementTarget::Swap {
            target_pane_id: PaneId::from_uuid(build_fixed_test_uuid()),
        },
        expected_placed_tab_layout: PlacedTabLayout {
            tab_id: TabId::from_uuid(build_fixed_test_uuid()),
            tab_size: Size {
                column_count: 80,
                row_count: 22,
            },
            layout_solve: koshi_layout::solver::LayoutSolve::default(),
        },
        fired_action: Some(FiredAction {
            action_reference: ActionReference::from_core_action_name("confirm-pane-placement")
                .expect("the action name is valid"),
            painted_input_pane_moved_by_others_count: 3,
        }),
    }
}

#[test]
fn a_placement_preview_request_uses_the_declared_wire_field_names() {
    let named_target_json = serde_json::to_value(IpcRequestKind::SetPanePlacementPreview {
        placement_target: Some(build_test_placement_preview_target()),
    })
    .expect("request kind encodes");
    let stopped_preview_json = serde_json::to_value(IpcRequestKind::SetPanePlacementPreview {
        placement_target: None,
    })
    .expect("request kind encodes");

    assert_eq!(
        named_target_json,
        json!({
            "SetPanePlacementPreview": {
                "placement_target": {
                    "source_pane_id": "00000000-0000-0000-0000-000000000001",
                    "destination_tab_id": "00000000-0000-0000-0000-000000000001"
                }
            }
        })
    );
    assert_eq!(
        stopped_preview_json,
        json!({"SetPanePlacementPreview": {"placement_target": null}})
    );
}

#[test]
fn a_viewer_local_input_mode_request_uses_the_declared_wire_field_names_and_round_trips() {
    let request_kind = IpcRequestKind::SetViewerLocalInputMode {
        is_viewer_local_input_mode_on: true,
    };

    let encoded_json = serde_json::to_value(&request_kind).expect("request kind encodes");

    assert_eq!(
        encoded_json,
        json!({"SetViewerLocalInputMode": {"is_viewer_local_input_mode_on": true}})
    );
    assert_eq!(
        serde_json::from_value::<IpcRequestKind>(encoded_json).expect("the request decodes"),
        request_kind
    );
}

#[test]
fn a_viewer_local_input_mode_request_without_its_field_is_refused() {
    let decode_error =
        serde_json::from_value::<IpcRequestKind>(json!({"SetViewerLocalInputMode": {}}))
            .expect_err("a request without its field decoded instead of failing");

    assert_eq!(
        decode_error.to_string(),
        "missing field `is_viewer_local_input_mode_on`"
    );
}

#[test]
fn a_viewer_consent_request_uses_the_declared_wire_field_names_and_round_trips() {
    for viewer_consent in [
        ViewerConsent {
            can_server_act_on_viewer: true,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            should_show_system_notifications: true,
        },
        ViewerConsent {
            can_server_act_on_viewer: false,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            should_show_system_notifications: false,
        },
        ViewerConsent {
            can_server_act_on_viewer: true,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            should_show_system_notifications: false,
        },
    ] {
        let request_kind = IpcRequestKind::SetViewerConsent { viewer_consent };

        let encoded_json = serde_json::to_value(&request_kind).expect("request kind encodes");

        assert_eq!(
            encoded_json,
            json!({"SetViewerConsent": {"viewer_consent": viewer_consent}})
        );
        assert_eq!(
            serde_json::from_value::<IpcRequestKind>(encoded_json).expect("the request decodes"),
            request_kind
        );
    }
}

#[test]
fn a_viewer_consent_request_without_its_field_is_refused() {
    let decode_error = serde_json::from_value::<IpcRequestKind>(json!({"SetViewerConsent": {}}))
        .expect_err("a request without its field decoded instead of failing");

    assert_eq!(decode_error.to_string(), "missing field `viewer_consent`");
}

#[test]
fn an_attach_request_carries_a_viewer_consent_and_refuses_its_absence() {
    for viewer_consent in [
        ViewerConsent {
            can_server_act_on_viewer: true,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            should_show_system_notifications: true,
        },
        ViewerConsent {
            can_server_act_on_viewer: false,
            should_auto_forward_ports: false,
            can_server_write_clipboard: true,
            should_show_system_notifications: false,
        },
    ] {
        let ipc_request = IpcRequest {
            request_id: 4,
            request_kind: IpcRequestKind::Attach {
                viewport_size: Size {
                    column_count: 80,
                    row_count: 24,
                },
                resume_client_id: None,
                resume_token: None,
                pane_area: None,
                can_pan_panes: false,
                graphics_capabilities: crate::protocol::GraphicsCapabilities::default(),
                cell_size: None,
                link_timeout_ms: None,
                max_frames_per_second: 60,
                placement_preview_target: None,
                painted_input_view: None,
                is_viewer_local_input_mode_on: false,
                viewer_consent,
            },
        };

        assert_eq!(round_trip_wire_message(&ipc_request), ipc_request);

        let mut encoded_value = serde_json::to_value(&ipc_request).expect("request encodes");
        assert_eq!(
            encoded_value["request_kind"]["Attach"]["viewer_consent"],
            json!(viewer_consent)
        );
        encoded_value["request_kind"]["Attach"]
            .as_object_mut()
            .expect("attach object")
            .remove("viewer_consent");
        let decode_error = serde_json::from_value::<IpcRequest>(encoded_value)
            .expect_err("an attach without viewer_consent decoded instead of failing");
        assert_eq!(decode_error.to_string(), "missing field `viewer_consent`");
    }
}

#[test]
fn a_placement_confirm_uses_the_declared_wire_field_names_and_round_trips() {
    let confirm_request_kind = build_test_confirm_pane_placement();

    let encoded_json = serde_json::to_value(&confirm_request_kind).expect("request kind encodes");

    let confirm_fields = encoded_json["ConfirmPanePlacement"]
        .as_object()
        .expect("the confirm is tagged with its name");
    assert_eq!(
        confirm_fields
            .keys()
            .map(String::as_str)
            .collect::<Vec<&str>>(),
        [
            "command_id",
            "expected_placed_tab_layout",
            "fired_action",
            "placement_target",
            "source_pane_id"
        ]
    );
    assert_eq!(
        encoded_json["ConfirmPanePlacement"]["expected_placed_tab_layout"]["tab_size"],
        json!({"column_count": 80, "row_count": 22})
    );
    assert_eq!(
        encoded_json["ConfirmPanePlacement"]["fired_action"],
        json!({
            "action_reference": "core:confirm-pane-placement",
            "painted_input_pane_moved_by_others_count": 3
        })
    );
    assert_eq!(
        serde_json::from_value::<IpcRequestKind>(encoded_json).expect("the confirm decodes"),
        confirm_request_kind
    );
}

#[test]
fn every_request_kind_is_tagged_with_its_name() {
    for request_kind in list_every_request_kind() {
        let encoded_json = serde_json::to_value(&request_kind).expect("request kind encodes");

        assert_eq!(
            get_variant_tag(&encoded_json),
            request_kind.get_request_kind_name(),
            "{request_kind:?}"
        );
    }
}

#[test]
fn every_ipc_result_variant_has_its_wire_name() {
    for ipc_result in list_all_ipc_results() {
        let encoded_json = serde_json::to_value(&ipc_result).expect("the IPC result encodes");

        assert_eq!(
            get_variant_tag(&encoded_json),
            ipc_result.get_wire_name(),
            "{ipc_result:?}"
        );
    }
}

#[test]
fn variants_lists_every_request_kind_in_declaration_order() {
    let request_kind_names: Vec<&str> = list_every_request_kind()
        .iter()
        .map(IpcRequestKind::get_request_kind_name)
        .collect();

    assert_eq!(request_kind_names, IpcRequestKind::VARIANTS);
}

#[test]
fn variants_lists_every_result_in_declaration_order() {
    let result_wire_names: Vec<&str> = list_all_ipc_results()
        .iter()
        .map(IpcResult::get_wire_name)
        .collect();

    assert_eq!(result_wire_names, IpcResult::VARIANTS);
}

#[test]
fn a_request_naming_a_kind_this_build_does_not_have_reads_as_unknown() {
    let decoded_wire_message: IncomingRequest =
        serde_json::from_str(r#"{"request_id":9,"request_kind":{"Floating":{"pane_id":3}}}"#)
            .expect("a kind this build does not have decodes as unknown");

    assert_eq!(
        decoded_wire_message,
        IncomingRequest {
            request_id: 9,
            typed_at: None,
            request_kind: MaybeKnown::Unknown {
                variant_name: "Floating".to_string(),
            },
        }
    );
}

#[test]
fn a_request_naming_a_kind_this_build_has_reads_as_known() {
    let decoded_wire_message: IncomingRequest =
        serde_json::from_str(r#"{"request_id":9,"request_kind":{"Layout":{"tab_id":null}}}"#)
            .expect("a kind this build has decodes as known");

    assert_eq!(
        decoded_wire_message,
        IncomingRequest {
            request_id: 9,
            typed_at: None,
            request_kind: MaybeKnown::Known(IpcRequestKind::Layout { tab_id: None }),
        }
    );
}

#[test]
fn a_response_naming_a_result_this_build_does_not_have_reads_as_unknown() {
    let decoded_wire_message: IncomingResponse =
        serde_json::from_str(r#"{"request_id":9,"answer_result":"Rebooted"}"#)
            .expect("a result this build does not have decodes as unknown");

    assert_eq!(
        decoded_wire_message,
        IncomingResponse {
            request_id: Some(9),
            answer_result: MaybeKnown::Unknown {
                variant_name: "Rebooted".to_string(),
            },
        }
    );
}

#[test]
fn a_response_naming_a_result_this_build_has_reads_as_known() {
    let decoded_wire_message: IncomingResponse =
        serde_json::from_str(r#"{"request_id":9,"answer_result":"Restarting"}"#)
            .expect("a result this build has decodes as known");

    assert_eq!(
        decoded_wire_message,
        IncomingResponse {
            request_id: Some(9),
            answer_result: MaybeKnown::Known(IpcResult::Restarting),
        }
    );
}

/// A response carrying a field beside `request_id` and `answer_result` is
/// refused. An absent `request_id` means the request could not be read.
#[test]
fn a_response_with_a_misspelled_request_id_is_refused() {
    // The result decodes on its own in
    // `a_response_envelope_this_build_reads_decodes`; the misspelled field is
    // the only fault in these bytes.
    let decode_attempt: Result<IpcResponse, _> = serde_json::from_str(
        r#"{"requst_id":7,"answer_result":{"Hello":{"protocol_version":4,"build_version":"0.5.0","process_image_id":"00000000-0000-0000-0000-000000000001"}},"request_id":7}"#,
    );

    let decode_error =
        decode_attempt.expect_err("a misspelled envelope field decoded instead of failing");
    assert_eq!(
        decode_error.to_string(),
        "unknown field `requst_id`, expected `request_id` or `answer_result` at line 1 column 12"
    );
}

#[test]
fn a_response_envelope_this_build_reads_decodes() {
    let decoded_wire_message: IpcResponse = serde_json::from_str(
        r#"{"request_id":7,"answer_result":{"Hello":{"protocol_version":4,"build_version":"0.5.0","process_image_id":"00000000-0000-0000-0000-000000000001"}}}"#,
    )
    .expect("the same bytes without the misspelling decode");

    assert_eq!(
        decoded_wire_message,
        IpcResponse {
            request_id: Some(7),
            answer_result: IpcResult::Hello {
                protocol_version: 4,
                build_version: "0.5.0".to_string(),
                process_image_id: build_fixed_test_process_image_id(),
            },
        }
    );
}

#[test]
fn a_request_carrying_an_unknown_field_is_refused() {
    let decode_attempt: Result<IpcRequest, _> =
        serde_json::from_str(r#"{"request_id":1,"request_kind":"Discovery","junk":5}"#);

    let decode_error =
        decode_attempt.expect_err("an unknown envelope field decoded instead of failing");
    assert_eq!(
        decode_error.to_string(),
        "unknown field `junk`, expected `request_id` or `request_kind` at line 1 column 49"
    );
}

/// A field inside the Hello payload that this build does not have is ignored.
/// The envelope around it refuses one.
#[test]
fn a_hello_carrying_an_unknown_field_ignores_it() {
    let decoded_wire_message: IpcRequest = serde_json::from_str(
        r#"{"request_id":1,"request_kind":{"Hello":{"minimum_protocol_version":2,"maximum_protocol_version":2,"connection_token":"k7QxSecret","is_remote":false,"junk":5}}}"#,
    )
    .expect("a field this build does not know is ignored");

    assert_eq!(
        decoded_wire_message,
        IpcRequest {
            request_id: 1,
            request_kind: IpcRequestKind::Hello {
                minimum_protocol_version: 2,
                maximum_protocol_version: 2,
                connection_token: build_test_connection_token(),
                remote_caller: None,
            },
        }
    );
}

/// A Hello without `minimum_protocol_version` is refused; no default fills it in.
#[test]
fn a_hello_missing_a_version_is_refused() {
    let decode_attempt: Result<IpcRequest, _> = serde_json::from_str(
        r#"{"request_id":1,"request_kind":{"Hello":{"maximum_protocol_version":2,"connection_token":"k7QxSecret"}}}"#,
    );

    let decode_error =
        decode_attempt.expect_err("a Hello missing a version decoded instead of failing");
    assert_eq!(
        decode_error.to_string(),
        "missing field `minimum_protocol_version` at line 1 column 102"
    );
}

/// `IpcRequestKind::build_hello_request` fills `minimum_protocol_version` with
/// `MIN_PROTOCOL_VERSION` and `maximum_protocol_version` with `PROTOCOL_VERSION`,
/// carries the token through, and carries no `remote_caller`.
#[test]
fn the_hello_this_build_sends_carries_the_range_it_speaks() {
    assert_eq!(
        IpcRequestKind::build_hello_request(build_test_connection_token()),
        IpcRequestKind::Hello {
            minimum_protocol_version: MIN_PROTOCOL_VERSION,
            maximum_protocol_version: PROTOCOL_VERSION,
            connection_token: build_test_connection_token(),
            remote_caller: None,
        }
    );
}

#[test]
fn token_encodes_as_a_bare_string() {
    assert_eq!(
        serde_json::to_value(build_test_connection_token()).expect("token encodes"),
        json!("k7QxSecret")
    );
}

#[test]
fn token_decodes_from_a_bare_string() {
    let decoded_connection_token: ConnectionToken =
        serde_json::from_str(r#""k7QxSecret""#).expect("a bare string decodes as a token");

    assert_eq!(decoded_connection_token, build_test_connection_token());
}

#[test]
fn token_debug_hides_the_secret() {
    assert_eq!(
        format!("{:?}", build_test_connection_token()),
        "ConnectionToken(***)"
    );
}

#[test]
fn token_display_hides_the_secret() {
    assert_eq!(build_test_connection_token().to_string(), "***");
}

#[test]
fn nesting_a_token_in_a_request_keeps_it_out_of_debug_output() {
    let ipc_request = IpcRequest {
        request_id: 1,
        request_kind: IpcRequestKind::Hello {
            minimum_protocol_version: 1,
            maximum_protocol_version: 1,
            connection_token: build_test_connection_token(),
            remote_caller: None,
        },
    };

    assert_eq!(
        format!("{ipc_request:?}"),
        "Envelope { request_id: 1, request_kind: Hello { minimum_protocol_version: 1, \
         maximum_protocol_version: 1, connection_token: ConnectionToken(***), remote_caller: None } }"
    );
}

#[test]
fn tokens_holding_the_same_secret_are_equal() {
    assert_eq!(
        ConnectionToken::from_secret("k7QxSecret"),
        build_test_connection_token()
    );
}

#[test]
fn tokens_differing_in_one_byte_are_not_equal() {
    assert_ne!(
        ConnectionToken::from_secret("k7QxSecreT"),
        build_test_connection_token()
    );
}

#[test]
fn tokens_differing_in_the_first_byte_are_not_equal() {
    assert_ne!(
        ConnectionToken::from_secret("K7QxSecret"),
        build_test_connection_token()
    );
}

#[test]
fn a_token_that_is_a_prefix_of_another_is_not_equal() {
    assert_ne!(
        ConnectionToken::from_secret("k7QxSecre"),
        build_test_connection_token()
    );
}

#[test]
fn an_empty_token_is_not_equal_to_a_real_one() {
    assert_ne!(
        ConnectionToken::from_secret(""),
        build_test_connection_token()
    );
}

#[test]
fn two_empty_tokens_are_equal() {
    assert_eq!(
        ConnectionToken::from_secret(""),
        ConnectionToken::from_secret("")
    );
}

#[test]
fn expose_returns_the_secret_for_writing_it_to_the_endpoint_file() {
    assert_eq!(build_test_connection_token().expose_secret(), "k7QxSecret");
}

#[test]
fn a_generated_token_is_64_lowercase_hex_characters() {
    let generated_token = ConnectionToken::generate();
    let generated_secret = generated_token.expose_secret();
    assert_eq!(generated_secret.len(), 64, "{generated_secret}");
    assert!(
        generated_secret
            .bytes()
            .all(|secret_byte| matches!(secret_byte, b'0'..=b'9' | b'a'..=b'f')),
        "{generated_secret}"
    );
}

#[test]
fn two_generated_tokens_differ() {
    assert_ne!(ConnectionToken::generate(), ConnectionToken::generate());
}

#[test]
fn only_the_empty_secret_is_an_empty_token() {
    assert!(ConnectionToken::from_secret("").is_empty());
    assert!(!ConnectionToken::from_secret("k").is_empty());
    assert!(!ConnectionToken::generate().is_empty());
}

/// A `Prepare` carrying a `ClipboardCopy` with the longest request id and
/// target field this build sends, carrying `copied_byte_count` bytes of
/// `0xff`.
fn build_largest_prepared_clipboard_copy_request(
    copied_byte_count: usize,
    has_local_clipboard_tool: bool,
) -> IpcRequest {
    IpcRequest {
        request_id: u64::MAX,
        request_kind: IpcRequestKind::Prepare(Box::new(IpcRequestKind::ClipboardCopy {
            pane_id: PaneId::from_uuid(build_fixed_test_uuid()),
            clipboard_targets: ClipboardTargets::from_target_bytes(b"cpqs01234567"),
            copied_bytes: vec![0xff; copied_byte_count],
            has_local_clipboard_tool,
        })),
    }
}

#[test]
fn a_prepared_clipboard_copy_of_the_largest_part_fits_one_frame_for_both_tool_flags() {
    for (has_local_clipboard_tool, expected_frame_byte_count) in [
        (true, crate::transport::MAX_FRAME_BYTE_COUNT as usize - 4),
        (false, crate::transport::MAX_FRAME_BYTE_COUNT as usize - 3),
    ] {
        let clipboard_copy_request = build_largest_prepared_clipboard_copy_request(
            MAX_CLIPBOARD_COPY_PART_BYTE_COUNT,
            has_local_clipboard_tool,
        );

        assert_eq!(
            serde_json::to_vec(&clipboard_copy_request)
                .expect("request encodes")
                .len(),
            expected_frame_byte_count
        );
        let mut written_frame_bytes = Vec::new();
        crate::transport::write_message(&mut written_frame_bytes, &clipboard_copy_request)
            .expect("the largest part fits one frame");
        assert_eq!(written_frame_bytes.len(), 4 + expected_frame_byte_count);
    }
}

#[test]
fn a_prepared_clipboard_copy_three_bytes_past_the_largest_part_is_refused_without_a_local_tool() {
    let clipboard_copy_request = build_largest_prepared_clipboard_copy_request(
        MAX_CLIPBOARD_COPY_PART_BYTE_COUNT + 3,
        false,
    );

    assert_eq!(
        serde_json::to_vec(&clipboard_copy_request)
            .expect("request encodes")
            .len(),
        crate::transport::MAX_FRAME_BYTE_COUNT as usize + 1
    );
    let mut written_frame_bytes = Vec::new();
    let Err(crate::error::IpcError::FrameTooLarge {
        maximum_frame_byte_count,
        ..
    }) = crate::transport::write_message(&mut written_frame_bytes, &clipboard_copy_request)
    else {
        panic!(
            "a part three bytes past the largest one must not fit one frame without a local tool"
        );
    };
    assert_eq!(
        maximum_frame_byte_count,
        crate::transport::MAX_FRAME_BYTE_COUNT
    );
    assert_eq!(written_frame_bytes, Vec::<u8>::new());
}

#[test]
fn a_prepared_clipboard_copy_three_bytes_past_the_largest_part_fills_one_frame_with_a_local_tool() {
    let clipboard_copy_request =
        build_largest_prepared_clipboard_copy_request(MAX_CLIPBOARD_COPY_PART_BYTE_COUNT + 3, true);

    assert_eq!(
        serde_json::to_vec(&clipboard_copy_request)
            .expect("request encodes")
            .len(),
        crate::transport::MAX_FRAME_BYTE_COUNT as usize
    );
    let mut written_frame_bytes = Vec::new();
    crate::transport::write_message(&mut written_frame_bytes, &clipboard_copy_request)
        .expect("the three bytes fit one frame with a local tool");
    assert_eq!(
        written_frame_bytes.len(),
        4 + crate::transport::MAX_FRAME_BYTE_COUNT as usize
    );
}

#[test]
fn a_clipboard_copy_part_round_trips_as_base64() {
    let clipboard_copy_part = IpcRequestKind::ClipboardCopyPart {
        copied_bytes: vec![0x1b, b']', 0xc3, 0xa9],
    };

    assert_eq!(
        serde_json::to_value(&clipboard_copy_part).expect("request kind encodes"),
        json!({ "ClipboardCopyPart": { "copied_bytes": "G13DqQ==" } })
    );
    assert_eq!(
        round_trip_wire_message(&clipboard_copy_part),
        clipboard_copy_part
    );
}

#[test]
fn a_prepare_carries_its_request_and_a_commit_and_a_prepared_answer_carry_nothing() {
    let prepare_request_kind = IpcRequestKind::Prepare(Box::new(IpcRequestKind::SubmitCommand {
        command_envelope: Box::new(build_test_command_envelope()),
        fired_action: None,
    }));

    assert_eq!(
        serde_json::to_value(IpcRequestKind::Prepare(Box::new(IpcRequestKind::Restart)))
            .expect("request kind encodes"),
        json!({ "Prepare": "Restart" })
    );
    assert_eq!(
        round_trip_wire_message(&prepare_request_kind),
        prepare_request_kind
    );
    assert_eq!(
        serde_json::to_value(IpcRequestKind::Commit).expect("request kind encodes"),
        json!("Commit")
    );
    assert_eq!(
        serde_json::to_value(IpcResult::Prepared).expect("result encodes"),
        json!("Prepared")
    );
}

#[test]
fn a_clipboard_copy_answer_names_whether_the_tool_runs() {
    assert_eq!(
        serde_json::to_value(IpcResult::ClipboardCopyRouted {
            is_copy_taken_by_terminal: true,
        })
        .expect("result encodes"),
        json!({ "ClipboardCopyRouted": { "is_copy_taken_by_terminal": true } })
    );
    assert_eq!(
        serde_json::to_value(IpcResult::ClipboardCopyPartTaken).expect("result encodes"),
        json!("ClipboardCopyPartTaken")
    );
}

#[test]
fn a_paint_report_names_only_its_update_sequence() {
    let paint_report = IpcRequest {
        request_id: 9,
        request_kind: IpcRequestKind::PaintedUpdate { update_sequence: 8 },
    };

    let encoded_json = serde_json::to_value(&paint_report).expect("the paint report encodes");

    assert_eq!(
        encoded_json,
        json!({
            "request_id": 9,
            "request_kind": {"PaintedUpdate": {"update_sequence": 8}},
        })
    );
    assert_eq!(
        serde_json::from_value::<IpcRequest>(encoded_json).expect("the paint report decodes"),
        paint_report
    );
}

#[test]
fn an_open_on_viewer_request_keeps_target_order_options_and_optional_client() {
    let open_request = IpcRequest {
        request_id: 41,
        request_kind: IpcRequestKind::OpenOnViewer {
            pane_id: PaneId::from_uuid(build_fixed_test_uuid()),
            receiving_client_id: Some(ClientId::from_uuid(build_fixed_test_uuid())),
            targets: vec![
                ViewerOpenTarget::Url {
                    url: "https://example.com/docs".to_string(),
                },
                ViewerOpenTarget::File {
                    path_names: vec![
                        "home".to_string(),
                        "user".to_string(),
                        "notes.txt".to_string(),
                    ],
                },
                ViewerOpenTarget::Folder {
                    path_names: vec![
                        "home".to_string(),
                        "user".to_string(),
                        "project".to_string(),
                    ],
                },
            ],
            options: ViewerOpenOptions {
                application_name: Some("editor".to_string()),
                is_revealed: true,
                is_new_instance: true,
                is_in_background: true,
            },
        },
    };

    assert_eq!(
        serde_json::to_value(&open_request.request_kind).expect("request kind encodes"),
        json!({
            "OpenOnViewer": {
                "pane_id": "00000000-0000-0000-0000-000000000001",
                "receiving_client_id": "00000000-0000-0000-0000-000000000001",
                "targets": [
                    { "Url": { "url": "https://example.com/docs" } },
                    { "File": { "path_names": ["home", "user", "notes.txt"] } },
                    { "Folder": { "path_names": ["home", "user", "project"] } },
                ],
                "options": {
                    "application_name": "editor",
                    "is_revealed": true,
                    "is_new_instance": true,
                    "is_in_background": true,
                },
            }
        })
    );
    assert_eq!(round_trip_wire_message(&open_request), open_request);

    let unnamed_client_request = IpcRequest {
        request_id: 42,
        request_kind: IpcRequestKind::OpenOnViewer {
            pane_id: PaneId::from_uuid(build_fixed_test_uuid()),
            receiving_client_id: None,
            targets: vec![ViewerOpenTarget::Folder {
                path_names: Vec::new(),
            }],
            options: ViewerOpenOptions::default(),
        },
    };
    let unnamed_client_json =
        serde_json::to_value(&unnamed_client_request).expect("request encodes");
    let request_kind_fields = unnamed_client_json["request_kind"]["OpenOnViewer"]
        .as_object()
        .expect("the request kind is an object");
    assert!(!request_kind_fields.contains_key("receiving_client_id"));
    assert_eq!(
        round_trip_wire_message(&unnamed_client_request),
        unnamed_client_request
    );
}

#[test]
fn an_open_on_viewer_refusal_names_the_failed_target_and_typed_reason() {
    let refused_target = ViewerOpenTarget::Folder {
        path_names: vec!["home".to_string(), "user".to_string(), "report".to_string()],
    };
    let answer_request = IpcRequest {
        request_id: 43,
        request_kind: IpcRequestKind::OpenOnViewerAnswer {
            open_on_viewer_request_id: 41,
            outcome: ViewerOpenOutcome::Refused {
                failed_target: refused_target.clone(),
                refusal: ViewerOpenRefusal::Denied,
            },
        },
    };

    assert_eq!(
        serde_json::to_value(&answer_request.request_kind).expect("request kind encodes"),
        json!({
            "OpenOnViewerAnswer": {
                "open_on_viewer_request_id": 41,
                "outcome": {
                    "Refused": {
                        "failed_target": { "Folder": { "path_names": ["home", "user", "report"] } },
                        "refusal": "Denied",
                    }
                },
            }
        })
    );
    assert_eq!(round_trip_wire_message(&answer_request), answer_request);

    let opened_result = IpcResult::ViewerOpenResult(ViewerOpenOutcome::Opened);
    assert_eq!(
        serde_json::to_value(&opened_result).expect("result encodes"),
        json!({ "ViewerOpenResult": "Opened" })
    );
    assert_eq!(round_trip_wire_message(&opened_result), opened_result);
}

#[test]
fn viewer_open_refusal_reasons_all_survive_a_round_trip() {
    let refusal_reasons = [
        ViewerOpenRefusal::NoReceivingTerminal,
        ViewerOpenRefusal::AmbiguousReceivingTerminal {
            candidate_client_ids: vec![ClientId::from_uuid(build_fixed_test_uuid())],
        },
        ViewerOpenRefusal::HandledLocally,
        ViewerOpenRefusal::ReceivingTerminalDisconnected,
        ViewerOpenRefusal::Denied,
        ViewerOpenRefusal::MissingOpener,
        ViewerOpenRefusal::OpenFailed,
        ViewerOpenRefusal::WrongTargetKind,
        ViewerOpenRefusal::SessionFolderUnavailable,
        ViewerOpenRefusal::ForwardUnavailable,
        ViewerOpenRefusal::InvalidPathNames,
        ViewerOpenRefusal::QuestionLimitReached,
        ViewerOpenRefusal::QuestionTooLong,
    ];

    for refusal in refusal_reasons {
        let answer = ViewerOpenOutcome::Refused {
            failed_target: ViewerOpenTarget::Url {
                url: "https://example.com".to_string(),
            },
            refusal: refusal.clone(),
        };
        assert_eq!(round_trip_wire_message(&answer), answer, "{refusal:?}");
    }
}

#[test]
fn open_targets_and_pane_links_check_session_path_components_on_decode() {
    for path_names in [
        json!([]),
        json!(["C", "notes"]),
        json!(["home", "user"]),
        json!(["a:b"]),
    ] {
        for target in [
            json!({"File":{"path_names":path_names}}),
            json!({"Folder":{"path_names":path_names}}),
        ] {
            let decoded: ViewerOpenTarget = serde_json::from_value(target.clone()).unwrap();
            assert_eq!(serde_json::to_value(decoded).unwrap(), target);
        }
    }
    for invalid_name in ["", ".", "..", "/root", "a/b", "a\\b", "a\0b"] {
        let path_names = ["home", invalid_name];
        for target in [
            json!({"File":{"path_names":path_names}}),
            json!({"Folder":{"path_names":path_names}}),
        ] {
            serde_json::from_value::<ViewerOpenTarget>(target).expect_err("invalid path name");
        }
        serde_json::from_value::<PaneLink>(json!({"SessionPath":{
            "path_names": path_names, "file_uri": "file://host/home/user"
        }}))
        .expect_err("invalid link path");
    }
}

#[test]
fn clipboard_text_stays_out_of_debug_output_but_reaches_the_caller() {
    let answer = ClipboardReadOutcome::Text {
        clipboard_text: "private text".to_owned(),
    };
    assert_eq!(format!("{answer:?}"), format!("Text({REDACTED})"));
    assert_eq!(round_trip_wire_message(&answer), answer);
}

#[test]
fn a_clipboard_read_empty_text_is_a_success_distinct_from_a_refusal() {
    let empty_text_answer = IpcResponse {
        request_id: Some(51),
        answer_result: IpcResult::ClipboardRead(ClipboardReadOutcome::Text {
            clipboard_text: String::new(),
        }),
    };
    let refused_answer = IpcResponse {
        request_id: Some(52),
        answer_result: IpcResult::ClipboardRead(ClipboardReadOutcome::Refused {
            refusal: ClipboardReadRefusal::SecretPane,
        }),
    };

    assert_eq!(
        serde_json::to_value(&empty_text_answer).expect("response encodes"),
        json!({
            "request_id": 51,
            "answer_result": { "ClipboardRead": { "Text": { "clipboard_text": "" } } },
        })
    );
    assert_eq!(
        serde_json::to_value(&refused_answer).expect("response encodes"),
        json!({
            "request_id": 52,
            "answer_result": {
                "ClipboardRead": { "Refused": { "refusal": "SecretPane" } }
            },
        })
    );
    assert_eq!(
        round_trip_wire_message(&empty_text_answer),
        empty_text_answer
    );
    assert_eq!(round_trip_wire_message(&refused_answer), refused_answer);
    assert_ne!(
        &empty_text_answer.answer_result,
        &refused_answer.answer_result
    );
}

#[test]
fn clipboard_read_refusal_reasons_all_survive_a_round_trip() {
    let refusal_reasons = [
        ClipboardReadRefusal::NoReceivingTerminal,
        ClipboardReadRefusal::ReceivingTerminalDisconnected,
        ClipboardReadRefusal::MissingAccess,
        ClipboardReadRefusal::SecretPane,
        ClipboardReadRefusal::Denied,
        ClipboardReadRefusal::TimedOut,
        ClipboardReadRefusal::ReadFailed,
        ClipboardReadRefusal::UnsupportedSelection,
        ClipboardReadRefusal::ReadingInProgress,
        ClipboardReadRefusal::ReplyTooLarge {
            maximum_reply_byte_count: 16_777_216,
        },
        ClipboardReadRefusal::QuestionLimitReached,
    ];

    for refusal in refusal_reasons {
        let outcome = ClipboardReadOutcome::Refused {
            refusal: refusal.clone(),
        };
        assert_eq!(round_trip_wire_message(&outcome), outcome, "{refusal:?}");
    }
    let read_answer = IpcRequest {
        request_id: 53,
        request_kind: IpcRequestKind::ClipboardReadAnswer {
            clipboard_read_request_id: 51,
            outcome: ClipboardReadOutcome::Text {
                clipboard_text: "copied text".to_string(),
            },
        },
    };
    assert_eq!(round_trip_wire_message(&read_answer), read_answer);
}

#[test]
fn a_find_pane_link_request_keeps_a_row_past_the_32_bit_range() {
    let find_request = IpcRequest {
        request_id: 61,
        request_kind: IpcRequestKind::FindPaneLink {
            pane_id: PaneId::from_uuid(build_fixed_test_uuid()),
            line_index: 4_294_967_296,
            column_index: 9,
        },
    };
    assert_eq!(
        serde_json::to_value(&find_request.request_kind).expect("request encodes"),
        json!({
            "FindPaneLink": {
                "pane_id": "00000000-0000-0000-0000-000000000001",
                "line_index": 4_294_967_296_u64,
                "column_index": 9,
            }
        })
    );
    assert_eq!(round_trip_wire_message(&find_request), find_request);
}

#[test]
fn a_pane_link_round_trips_as_no_link_a_uri_and_a_session_path() {
    let build_session_path = |location: Option<PaneLinkLocation>| PaneLink::SessionPath {
        path_names: vec![
            "home".to_string(),
            "user".to_string(),
            "notes.txt".to_string(),
        ],
        file_uri: "file://host/home/user/notes.txt".to_string(),
        path_kind: SessionPathKind::File,
        location,
        link_text: "~/notes.txt".to_string(),
    };
    let location = PaneLinkLocation {
        line_number: std::num::NonZeroU32::new(12).expect("nonzero line"),
        column_number: std::num::NonZeroU32::new(4),
    };
    for (pane_link, expected_json) in [
        (PaneLink::NoLink, json!("NoLink")),
        (
            PaneLink::MissingPath {
                path_text: "src/gone.rs".to_string(),
            },
            json!({ "MissingPath": { "path_text": "src/gone.rs" } }),
        ),
        (
            PaneLink::Uri {
                uri: "https://example.com/docs".to_string(),
            },
            json!({ "Uri": { "uri": "https://example.com/docs" } }),
        ),
        (
            build_session_path(None),
            json!({ "SessionPath": {
                "path_names": ["home", "user", "notes.txt"],
                "file_uri": "file://host/home/user/notes.txt",
                "path_kind": "File",
                "link_text": "~/notes.txt",
            } }),
        ),
        (
            build_session_path(Some(location)),
            json!({ "SessionPath": {
                "path_names": ["home", "user", "notes.txt"],
                "file_uri": "file://host/home/user/notes.txt",
                "path_kind": "File",
                "location": { "line_number": 12, "column_number": 4 },
                "link_text": "~/notes.txt",
            } }),
        ),
    ] {
        assert_eq!(
            serde_json::to_value(&pane_link).expect("the link encodes"),
            expected_json
        );
        assert_eq!(round_trip_wire_message(&pane_link), pane_link);
    }
}

#[test]
fn pane_link_location_refuses_zero_line_and_column_numbers() {
    assert!(serde_json::from_str::<PaneLinkLocation>(r#"{"line_number":0}"#).is_err());
    assert!(
        serde_json::from_str::<PaneLinkLocation>(r#"{"line_number":1,"column_number":0}"#).is_err()
    );
    assert!(serde_json::from_str::<PaneLinkLocation>(r#"{"column_number":1}"#).is_err());
    assert_eq!(
        serde_json::from_str::<PaneLinkLocation>(r#"{"line_number":1}"#)
            .expect("column is optional"),
        PaneLinkLocation {
            line_number: std::num::NonZeroU32::new(1).expect("nonzero line"),
            column_number: None,
        }
    );
}

#[test]
fn unnumbered_keyboard_paste_and_mouse_requests_omit_sequence_numbers() {
    let paste_kind = IpcRequestKind::Paste {
        pasted_text: "ls".to_string(),
        painted_input_pane_moved_by_others_count: 0,
        input_sequence: None,
    };
    assert_eq!(
        serde_json::to_string(&paste_kind).expect("paste encodes"),
        r#"{"Paste":{"pasted_text":"ls","painted_input_pane_moved_by_others_count":0}}"#
    );

    let key_input = build_control_c_key_input();
    let keyboard_kind = IpcRequestKind::Keyboard {
        key_inputs: vec![key_input.clone()],
        painted_input_pane_moved_by_others_count: 7,
    };
    assert_eq!(
        serde_json::to_value(&keyboard_kind).expect("keyboard encodes"),
        json!({
            "Keyboard": {
                "key_inputs": [serde_json::to_value(&key_input).expect("key input encodes")],
                "painted_input_pane_moved_by_others_count": 7,
            }
        })
    );
    let key_input_json = serde_json::to_value(&key_input).expect("key input encodes");
    assert!(!key_input_json
        .as_object()
        .expect("key input is an object")
        .contains_key("input_sequence"));

    let scroll_action = WireMouseAction::Scroll {
        pane_id: PaneId::from_uuid(build_fixed_test_uuid()),
        is_scrolling_up: true,
        scroll_line_count: 3,
    };
    let mouse_kind = IpcRequestKind::Mouse(vec![scroll_action.clone()]);
    assert_eq!(
        serde_json::to_value(&mouse_kind).expect("mouse encodes"),
        json!({ "Mouse": [scroll_action] })
    );
    assert_eq!(
        serde_json::from_value::<IpcRequestKind>(json!({ "Mouse": [scroll_action] }))
            .expect("an unnumbered round decodes"),
        mouse_kind
    );
}

#[test]
fn numbered_keyboard_batch_paste_and_mouse_round_trip_with_their_input_numbers() {
    let first_key = KeyInput {
        input_sequence: NonZeroU64::new(10),
        ..build_control_c_key_input()
    };
    let second_key = KeyInput {
        input_sequence: NonZeroU64::new(11),
        ..build_control_c_key_input()
    };
    let keyboard_kind = IpcRequestKind::Keyboard {
        key_inputs: vec![first_key.clone(), second_key.clone()],
        painted_input_pane_moved_by_others_count: 7,
    };
    assert_eq!(
        serde_json::to_value(&keyboard_kind).expect("keyboard encodes"),
        json!({
            "Keyboard": {
                "key_inputs": [
                    serde_json::to_value(&first_key).expect("first key encodes"),
                    serde_json::to_value(&second_key).expect("second key encodes"),
                ],
                "painted_input_pane_moved_by_others_count": 7,
            }
        })
    );
    assert_eq!(
        serde_json::to_value(&first_key).expect("key input encodes")["input_sequence"],
        json!(10)
    );
    assert_eq!(
        serde_json::to_value(&second_key).expect("key input encodes")["input_sequence"],
        json!(11)
    );
    assert_eq!(round_trip_wire_message(&keyboard_kind), keyboard_kind);

    let paste_kind = IpcRequestKind::Paste {
        pasted_text: "hello".to_string(),
        painted_input_pane_moved_by_others_count: 4,
        input_sequence: NonZeroU64::new(12),
    };
    assert_eq!(
        serde_json::to_value(&paste_kind).expect("paste encodes"),
        json!({
            "Paste": {
                "pasted_text": "hello",
                "painted_input_pane_moved_by_others_count": 4,
                "input_sequence": 12,
            }
        })
    );
    assert_eq!(round_trip_wire_message(&paste_kind), paste_kind);

    let scroll_action = WireMouseAction::Scroll {
        pane_id: PaneId::from_uuid(build_fixed_test_uuid()),
        is_scrolling_up: false,
        scroll_line_count: 2,
    };
    let mouse_kind = IpcRequestKind::NumberedMouse {
        actions: vec![scroll_action.clone()],
        input_sequence: NonZeroU64::new(13).unwrap(),
    };
    assert_eq!(
        serde_json::to_value(&mouse_kind).expect("mouse encodes"),
        json!({
            "NumberedMouse": {
                "actions": [scroll_action],
                "input_sequence": 13,
            }
        })
    );
    assert_eq!(round_trip_wire_message(&mouse_kind), mouse_kind);
}

#[test]
fn viewer_requests_preserve_the_receiver_independently_of_the_request_number() {
    for client_number in [1, 2] {
        let client_id = ClientId::from_uuid(uuid::Uuid::from_u128(client_number));
        let request = IpcRequest {
            request_id: 71,
            request_kind: IpcRequestKind::OpenOnViewer {
                pane_id: PaneId::from_uuid(build_fixed_test_uuid()),
                receiving_client_id: Some(client_id),
                targets: vec![ViewerOpenTarget::Url {
                    url: "https://example.com".to_string(),
                }],
                options: ViewerOpenOptions::default(),
            },
        };
        assert_eq!(round_trip_wire_message(&request), request);
        assert_eq!(
            serde_json::to_value(&request).unwrap()["request_kind"]["OpenOnViewer"]
                ["receiving_client_id"],
            json!(client_id)
        );
    }
}

#[test]
fn malformed_and_unknown_new_requests_and_events_are_refused_or_unknown() {
    let unknown_request: IncomingRequest = serde_json::from_str(
        r#"{"request_id":1,"request_kind":{"OpenOnViewerLater":{"pane_id":"00000000-0000-0000-0000-000000000001"}}}"#,
    )
    .expect("an unknown request kind decodes as unknown");
    assert_eq!(
        unknown_request,
        IncomingRequest {
            request_id: 1,
            typed_at: None,
            request_kind: MaybeKnown::Unknown {
                variant_name: "OpenOnViewerLater".to_string(),
            },
        }
    );
    let unknown_event: crate::event::IncomingEvent = serde_json::from_str(
        r#"{"FutureEvent":{"pane_id":"00000000-0000-0000-0000-000000000001"}}"#,
    )
    .expect("an unknown event decodes as unknown");
    assert_eq!(
        unknown_event,
        MaybeKnown::Unknown {
            variant_name: "FutureEvent".to_string(),
        }
    );
    for malformed_request in [
        r#"{"request_id":2,"request_kind":{"OpenOnViewer":{"pane_id":"00000000-0000-0000-0000-000000000001","targets":[]}}}"#,
        r#"{"request_id":2,"request_kind":{"OpenOnViewer":{"pane_id":"00000000-0000-0000-0000-000000000001","targets":[],"options":{}}}}"#,
        r#"{"request_id":3,"request_kind":{"NumberedMouse":{"actions":[],"input_sequence":0}}}"#,
        r#"{"request_id":3,"request_kind":{"OpenOnViewerAnswer":{"open_on_viewer_request_id":1}}}"#,
        r#"{"request_id":4,"request_kind":{"ClipboardRead":{}}}"#,
        r#"{"request_id":5,"request_kind":{"FindPaneLink":{"pane_id":"00000000-0000-0000-0000-000000000001","line_index":-1,"column_index":0}}}"#,
    ] {
        assert!(
            serde_json::from_str::<IncomingRequest>(malformed_request).is_err(),
            "{malformed_request}"
        );
    }
    for malformed_outcome in [
        r#"{"Text":{}}"#,
        r#"{"Refused":{}}"#,
        r#"{"Refused":{"refusal":"UnknownReason"}}"#,
    ] {
        assert!(
            serde_json::from_str::<ClipboardReadOutcome>(malformed_outcome).is_err(),
            "{malformed_outcome}"
        );
    }
}

#[test]
fn find_url_scheme_reads_a_scheme_of_two_or_more_characters() {
    assert_eq!(find_url_scheme("https://example.com"), Some("https"));
    assert_eq!(find_url_scheme("zoommtg://join?id=1"), Some("zoommtg"));
    assert_eq!(find_url_scheme("svn+ssh://host/repo"), Some("svn+ssh"));
    assert_eq!(find_url_scheme("mailto:user@example.com"), Some("mailto"));
}

#[test]
fn find_url_scheme_finds_none_in_a_path_or_a_malformed_scheme() {
    assert_eq!(find_url_scheme("C:\\Windows\\System32\\cmd.exe"), None);
    assert_eq!(find_url_scheme("report.pdf"), None);
    assert_eq!(find_url_scheme("/home/user/report.pdf"), None);
    assert_eq!(find_url_scheme("1http://host"), None);
    assert_eq!(find_url_scheme("ht tp://host"), None);
    assert_eq!(find_url_scheme(":rest"), None);
}
