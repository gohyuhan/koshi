//! The loop-facing surface: the thin methods the binary's event loop calls to
//! run one dispatch pass, route one inbox event to its handler, time renders,
//! decide when to repaint, push the frames that are due, tell whether any pane
//! is still live, and group-kill every child when the loop panics (the normal
//! quit path takes the staged [`Server::shutdown`]). They wrap the frame
//! paces, the timed-render deadlines, the PTY maps, and the handlers, which
//! are crate-private; the loop lives outside this crate.

use std::ops::ControlFlow;
use std::sync::mpsc::RecvTimeoutError;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use koshi_core::command::{
    Command, CommandResult, CommandSource, FocusPaneArgs, FocusTarget, LockModeArgs,
    ToggleLockModeArgs,
};
use koshi_core::event::RejectReason;
use koshi_core::ids::{ClientId, PaneId};
use koshi_core::process::KillPolicy;
use koshi_ipc::machine_uptime::MachineUptime;

use crate::runtime::event::RuntimeEvent;
use crate::runtime::presence_notice::PresenceChange;
use crate::server::Server;

/// What one [`run_dispatch_pass`](Server::run_dispatch_pass) ended on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchPassOutcome {
    /// The pass ran, and no event it handled was a [`RuntimeEvent::Quit`].
    Served,
    /// The pass ran, and an event it handled was a [`RuntimeEvent::Quit`].
    QuitEventHandled,
    /// The inbox lost its last sender while the pass waited on it. The pass
    /// handled nothing.
    InboxClosed,
}

impl Server {
    /// Run one dispatch pass, in this order:
    ///
    /// 1. When no pane's output queue holds output or an exit, wait for one
    ///    inbox event, at most until
    ///    [`compute_next_render_wakeup`](Self::compute_next_render_wakeup) or
    ///    the earliest answer deadline of a waiting viewer action request, or
    ///    the earliest rebind deadline of a pane download a restart kept, or
    ///    the earliest instant a view stops standing that a pane download
    ///    offered to a departed terminal waits for, whichever comes first.
    /// 2. Handle that event, then every event the inbox already holds: keys,
    ///    IPC requests, resizes, timers, and output wakes. A run of
    ///    [`RuntimeEvent::Resize`] events with no other event between them
    ///    applies each client's last resize of the run only.
    /// 3. Give the first pane in the turn rotation one turn of at most
    ///    [`PANE_OUTPUT_TURN_BYTE_LIMIT`](crate::runtime::pty_inbox::PANE_OUTPUT_TURN_BYTE_LIMIT)
    ///    bytes, then handle every event the inbox holds again, as step 2
    ///    does. A pane whose queue still holds output goes back to the end of
    ///    the rotation, behind every pane whose wake arrived during its turn. A
    ///    pass that handled a [`RuntimeEvent::Quit`] in step 2 gives no turn.
    /// 4. Answer each viewer action and viewer socket request whose deadline
    ///    has passed, withdraw each pane download a restart kept whose rebind
    ///    deadline has passed, end each pane download whose terminal left no
    ///    view that still stands (`end_unreturned_client_offers`), then push
    ///    the frames that are due ([`push_due_frames`](Self::push_due_frames)).
    ///
    /// Example — pane `A` holds 1 MiB, and the wake of pane `B`, which holds
    /// 10 bytes, arrives during `A`'s turn: the next pass gives `B` its turn.
    ///
    /// Example — 30 resizes from client `1` wait in the inbox: the pass applies
    /// the 30th size only, and each pane's PTY and terminal grid change once.
    pub fn run_dispatch_pass(&mut self) -> DispatchPassOutcome {
        let mut waited_event = None;
        if self.ready_output_pane_ids.is_empty() {
            let wait_start_time = Instant::now();
            let client_action_answer_wakeup = self
                .waiting_client_actions
                .find_earliest_answer_deadline()
                .map(|answer_deadline| answer_deadline.saturating_duration_since(wait_start_time));
            let download_offer_rebind_wakeup = self
                .download_offers
                .find_earliest_rebind_deadline()
                .map(|rebind_deadline| rebind_deadline.saturating_duration_since(wait_start_time));
            let wait_start_wall_time = SystemTime::now();
            let download_offer_return_wakeup = self
                .find_earliest_offer_return_deadline(wait_start_wall_time)
                .map(|return_deadline| {
                    return_deadline
                        .duration_since(wait_start_wall_time)
                        .unwrap_or(Duration::ZERO)
                });
            let port_scan_wakeup = self
                .find_next_port_scan_deadline()
                .map(|scan_deadline| scan_deadline.saturating_duration_since(wait_start_time));
            let clipboard_read_wakeup =
                self.find_earliest_clipboard_read_deadline()
                    .map(|clipboard_read_deadline| {
                        clipboard_read_deadline.saturating_duration_since(wait_start_time)
                    });
            let viewer_socket_wakeup =
                self.find_earliest_viewer_socket_deadline()
                    .map(|viewer_socket_deadline| {
                        viewer_socket_deadline.saturating_duration_since(wait_start_time)
                    });
            let next_wakeup = [
                self.compute_next_render_wakeup(wait_start_time),
                client_action_answer_wakeup,
                download_offer_rebind_wakeup,
                download_offer_return_wakeup,
                port_scan_wakeup,
                clipboard_read_wakeup,
                viewer_socket_wakeup,
            ]
            .into_iter()
            .flatten()
            .min();
            waited_event = match next_wakeup {
                Some(wakeup_timeout) => {
                    match self.get_inbox_receiver().recv_timeout(wakeup_timeout) {
                        Ok(runtime_event) => Some(runtime_event),
                        Err(RecvTimeoutError::Timeout) => None,
                        Err(RecvTimeoutError::Disconnected) => {
                            return DispatchPassOutcome::InboxClosed
                        }
                    }
                }
                None => match self.get_inbox_receiver().recv() {
                    Ok(runtime_event) => Some(runtime_event),
                    Err(_) => return DispatchPassOutcome::InboxClosed,
                },
            };
        }
        let mut has_quit_event = self.handle_runtime_events(waited_event);
        if !has_quit_event {
            let served_pane_id = self.serve_output_turn();
            has_quit_event |= self.handle_runtime_events(None);
            if let Some(served_pane_id) = served_pane_id {
                self.ready_output_pane_ids.push_back(served_pane_id);
            }
        }
        let pass_end_time = Instant::now();
        self.run_due_port_detection_scan(pass_end_time);
        self.answer_overdue_client_actions(pass_end_time);
        self.answer_overdue_clipboard_reads(pass_end_time);
        self.answer_overdue_viewer_sockets(pass_end_time);
        self.withdraw_unbound_download_offers(pass_end_time);
        self.end_unreturned_client_offers(SystemTime::now());
        self.push_due_frames(pass_end_time);
        if has_quit_event {
            DispatchPassOutcome::QuitEventHandled
        } else {
            DispatchPassOutcome::Served
        }
    }

    /// Handle `first_runtime_event`, then every event the inbox holds now,
    /// without waiting, in arrival order. Returns whether one of them was a
    /// [`RuntimeEvent::Quit`].
    ///
    /// A [`RuntimeEvent::Resize`] waits until the next event of another kind
    /// arrives or the inbox is empty. Each waiting resize replaces the one
    /// waiting for the same client, and the waiting resizes then apply in the
    /// order of their arrival. Example — resizes `A1`, `B1`, `A2`, then a key:
    /// `B1` applies, then `A2`, then the key.
    fn handle_runtime_events(&mut self, mut first_runtime_event: Option<RuntimeEvent>) -> bool {
        let mut has_quit_event = false;
        let mut waiting_resize_events: Vec<(ClientId, RuntimeEvent)> = Vec::new();
        loop {
            let Some(runtime_event) = first_runtime_event
                .take()
                .or_else(|| self.get_inbox_receiver().try_recv().ok())
            else {
                break;
            };
            if let RuntimeEvent::Resize { client_id, .. } = runtime_event {
                waiting_resize_events
                    .retain(|(waiting_client_id, _)| *waiting_client_id != client_id);
                waiting_resize_events.push((client_id, runtime_event));
                continue;
            }
            for (_, resize_event) in waiting_resize_events.drain(..) {
                has_quit_event |= self.handle_runtime_event(resize_event).is_break();
            }
            has_quit_event |= self.handle_runtime_event(runtime_event).is_break();
        }
        for (_, resize_event) in waiting_resize_events {
            has_quit_event |= self.handle_runtime_event(resize_event).is_break();
        }
        has_quit_event
    }

    /// Route one inbox event to its handler, publishing whatever events the
    /// handler emits. Returns [`ControlFlow::Break`] when the event is a quit
    /// request, which each loop reads on its own terms. A [`RuntimeEvent::Quit`]
    /// is a terminal hangup: it breaks the loop and leaves teardown on the
    /// graceful path. An explicit quit travels through
    /// [`Command::KillSession`].
    ///
    /// Every event that continues the loop ends by recording the view changes
    /// it made (`Server::record_view_changes`), with the
    /// client whose own connection carried it
    /// ([`RuntimeEvent::find_sending_client_id`]).
    pub fn handle_runtime_event(&mut self, runtime_event: RuntimeEvent) -> ControlFlow<()> {
        let sending_client_id = runtime_event.find_sending_client_id();
        match runtime_event {
            RuntimeEvent::Quit => return ControlFlow::Break(()),
            // The output itself waits in the queue; the pane gets its turns in
            // the dispatch pass.
            RuntimeEvent::PtyReadable { pane_output_queue } => {
                self.handle_pty_readable(pane_output_queue);
            }
            // A raw chord is the viewer's to read: it holds the keymap, the
            // input mode and any open sequence, and hands the session either a
            // resolved action or a press to write. One arriving here belongs to
            // no attached viewer, and is dropped.
            RuntimeEvent::KeyInput { client_id, .. } => {
                tracing::debug!(%client_id, "dropping a key no attached viewer resolved");
            }
            RuntimeEvent::ClientInput {
                client_id,
                request_id,
                typed_at,
                input_event,
            } => {
                if self.take_client_input(
                    client_id,
                    request_id,
                    typed_at,
                    MachineUptime::read(),
                    Instant::now(),
                ) {
                    return self.handle_runtime_event(*input_event);
                }
            }
            RuntimeEvent::ClientAcceptedInputRefusal {
                client_id,
                input_refusal_count,
            } => {
                if let Some(client) = self.get_client_mut(client_id) {
                    client.accept_input_after_refusal(input_refusal_count);
                }
            }
            // An attached client's viewer already read these events: its
            // keymap bound nothing to them, or no chord could name them. The
            // pane write reads each whole event: the receiving pane's keyboard
            // flags decide which of its fields reach that pane. Events typed
            // against a frame older than the last move of the client's input
            // pane by others reach no pane (`drop_stale_input`).
            RuntimeEvent::ClientKeyboard {
                client_id,
                key_inputs,
                painted_input_pane_moved_by_others_count,
            } => {
                self.allow_client_frame_now(client_id);
                if !self.drop_stale_input(client_id, painted_input_pane_moved_by_others_count) {
                    self.handle_key_inputs(client_id, &key_inputs);
                }
            }
            // An attached client's viewer already read this mouse event against
            // the frame it painted: the round names every pane it touches. The
            // round is answered on that client's own queue.
            RuntimeEvent::ClientMouse {
                client_id,
                request_id,
                mouse_actions,
                input_sequence,
            } => {
                self.allow_client_frame_now(client_id);
                self.run_client_mouse_with_input_sequence(
                    client_id,
                    request_id,
                    mouse_actions,
                    input_sequence,
                );
            }
            // `koshi actions run` asks one attached client to run a
            // viewer-local action; the caller waits for that client's answer.
            RuntimeEvent::IpcClientAction {
                command_id,
                command_source,
                action_reference,
                response_sender,
            } => {
                self.request_client_action(
                    command_id,
                    &command_source,
                    action_reference,
                    response_sender,
                );
            }
            RuntimeEvent::ClientActionAnswer {
                client_id,
                client_action_request_id,
                refusal,
            } => self.answer_client_action(client_id, client_action_request_id, refusal),
            RuntimeEvent::IpcForwardStart {
                pane_id,
                direction,
                listen_end,
                connect_end,
                caller,
            } => {
                self.start_forward_on_receiving_client(
                    pane_id,
                    direction,
                    listen_end,
                    connect_end,
                    caller,
                );
            }
            RuntimeEvent::ForwardStartAnswer {
                client_id,
                forward_start_request_id,
                outcome,
            } => self.answer_forward_start(client_id, forward_start_request_id, outcome),
            RuntimeEvent::IpcOpenOnViewer {
                caller_origin,
                pane_id,
                receiving_client_id,
                targets,
                options,
                caller,
            } => self.open_on_viewer_on_receiving_client(
                caller_origin,
                pane_id,
                receiving_client_id,
                targets,
                options,
                caller,
            ),
            RuntimeEvent::OpenOnViewerAnswer {
                client_id,
                open_on_viewer_request_id,
                outcome,
            } => self.answer_open_on_viewer(client_id, open_on_viewer_request_id, outcome),
            RuntimeEvent::IpcClipboardRead {
                caller_origin,
                pane_id,
                receiving_client_id,
                clipboard_targets,
                is_read_stand_in,
                caller,
            } => self.read_clipboard_on_receiving_client(
                caller_origin,
                pane_id,
                receiving_client_id,
                clipboard_targets,
                is_read_stand_in,
                caller,
            ),
            RuntimeEvent::IpcViewerRequestCallerLeft { connection_number } => {
                self.withdraw_viewer_requests_of_connection(connection_number);
            }
            RuntimeEvent::ClipboardReadAnswer {
                client_id,
                clipboard_read_request_id,
                outcome,
            } => self.answer_clipboard_read(client_id, clipboard_read_request_id, outcome),
            RuntimeEvent::FindPaneLink {
                client_id,
                request_id,
                pane_id,
                line_index,
                column_index,
            } => {
                self.answer_find_pane_link(client_id, request_id, pane_id, line_index, column_index)
            }
            RuntimeEvent::PaneLinkFileCheckFinished {
                client_id,
                request_id,
                file_check_number,
                pane_link,
            } => {
                self.answer_finished_file_check(client_id, request_id, file_check_number, pane_link)
            }
            RuntimeEvent::ListeningPortScanFinished { scan_result } => {
                self.handle_port_scan_finished(scan_result)
            }
            RuntimeEvent::IpcListPaneListeningPorts {
                pane_id,
                response_sender,
            } => {
                let answer = self.list_pane_listening_ports(pane_id);
                let _ = response_sender.send(answer);
            }
            RuntimeEvent::IpcOfferDownload {
                download_offer_request,
            } => self.offer_download(*download_offer_request),
            RuntimeEvent::IpcWithdrawDownloadOffer {
                download_id,
                offer_binding_id,
            } => self.withdraw_download_offer(download_id, offer_binding_id),
            RuntimeEvent::ClientDeclineDownload {
                client_id,
                download_id,
                receive_failure,
            } => self.decline_download(client_id, download_id, receive_failure),
            RuntimeEvent::IpcOpenDownload {
                download_id,
                transfer_ticket,
                connection_number,
                response_sender,
            } => {
                let _ = response_sender.send(self.open_download(
                    download_id,
                    &transfer_ticket,
                    connection_number,
                ));
            }
            RuntimeEvent::IpcDownloadTransferEnded {
                download_id,
                connection_number,
                download_transfer_end,
            } => self.end_download_transfer(download_id, connection_number, download_transfer_end),
            // A raw mouse event is the viewer's to read: only the frame it
            // painted says which pane the pointer is over and which gesture is
            // under way. One arriving here belongs to no attached viewer, and
            // is dropped.
            RuntimeEvent::MouseInput { client_id, .. } => {
                tracing::debug!(%client_id, "dropping a mouse event no attached viewer answered");
            }
            RuntimeEvent::OuterTerminalFocusChanged {
                client_id,
                is_terminal_focused,
            } => self.handle_terminal_focus_change(client_id, is_terminal_focused),
            // The viewer reads a raw paste against its input mode and sends it
            // as `ClientPaste`. A raw paste arriving here belongs to no
            // attached viewer, and is dropped.
            RuntimeEvent::HostPaste { client_id, .. } => {
                tracing::debug!(%client_id, "dropping a paste no attached viewer read");
            }
            // The viewer answers a drag-and-drop message. One arriving here
            // belongs to no attached viewer, and is dropped.
            RuntimeEvent::HostDragAndDrop { client_id, .. } => {
                tracing::debug!(%client_id, "dropping a drag-and-drop message no viewer read");
            }
            // A paste typed against a frame older than the last move of the
            // client's input pane by others reaches no pane, as keys do.
            RuntimeEvent::ClientPaste {
                client_id,
                pasted_text,
                painted_input_pane_moved_by_others_count,
                input_sequence,
            } => {
                self.allow_client_frame_now(client_id);
                if !self.drop_stale_input(client_id, painted_input_pane_moved_by_others_count) {
                    self.handle_host_paste_with_input_sequence(
                        client_id,
                        &pasted_text,
                        input_sequence,
                    );
                }
            }
            RuntimeEvent::ClientDetached {
                client_id,
                detached_at,
                is_streamed,
                is_returning,
                has_sent_leaving,
            } => {
                // The view is filed before the detach, which removes the record
                // it is read from. A client whose attach reply was never
                // written files it under the token its attach presented alone.
                self.close_viewer_socket_streams_for_client(client_id);
                if !is_streamed {
                    self.saved_view_store.forget_minted_resume_token(client_id);
                }
                self.save_client_view(client_id, detached_at);
                let client_detach_events = if is_returning {
                    self.handle_returning_client_detach(client_id)
                } else if has_sent_leaving {
                    self.handle_client_detach(client_id)
                } else {
                    self.detach_client(client_id, PresenceChange::Disconnected)
                };
                self.publish_events(&client_detach_events);
            }
            RuntimeEvent::ClientAttachAnswerReceived { client_id } => {
                let is_port_detection_eligible_before_change =
                    self.is_client_eligible_for_port_detection(client_id);
                self.handle_attach_answer_received(client_id);
                self.note_client_port_detection_eligibility_change(
                    client_id,
                    is_port_detection_eligible_before_change,
                );
            }
            RuntimeEvent::AppConfigFileRead {
                app_config_reading,
                new_config_warnings,
            } => {
                let reload_events =
                    self.apply_app_config_reading(*app_config_reading, &new_config_warnings);
                self.publish_events(&reload_events);
            }
            RuntimeEvent::PostSessionNotification {
                session_id,
                severity,
                text,
            } => self.post_session_notification(session_id, severity, &text, None, None),
            RuntimeEvent::Resize {
                client_id,
                viewport_size,
                pane_area,
                can_pan_panes,
                cell_size,
            } => {
                let resize_events = self.handle_client_resize(
                    client_id,
                    viewport_size,
                    pane_area,
                    can_pan_panes,
                    cell_size,
                );
                self.publish_events(&resize_events);
            }
            RuntimeEvent::CellSize {
                client_id,
                cell_size,
            } => self.handle_client_cell_size(client_id, cell_size),
            // A rejected command from a key binding goes back to that client
            // alone, naming the action its key fired. A command whose target
            // is a direction or the next or previous floating pane, and that
            // found none, goes back as nothing. A command from a key binding
            // typed against a frame older than the last move of the client's
            // input pane by others does not run, and goes back rejected with
            // `RejectReason::ViewChanged`. A rejected lock command from a key
            // binding that names no other client becomes that client's last
            // settled lock command, which its next frame carries.
            RuntimeEvent::Ipc {
                command_envelope,
                fired_action,
                response_sender,
            } => {
                if let CommandSource::KeyBinding { client_id }
                | CommandSource::Mouse { client_id } = command_envelope.command_source
                {
                    self.allow_client_frame_now(client_id);
                }
                let key_binding_client_id = match command_envelope.command_source {
                    CommandSource::KeyBinding { client_id } => Some(client_id),
                    _ => None,
                };
                let has_directional_target = matches!(
                    &command_envelope.command,
                    Command::FocusPane(FocusPaneArgs {
                        focus_target: FocusTarget::Direction(_)
                            | FocusTarget::NextFloatingPane
                            | FocusTarget::PreviousFloatingPane,
                        ..
                    })
                );
                let is_own_lock_command = match &command_envelope.command {
                    Command::SetLockMode(LockModeArgs { client_id, .. })
                    | Command::ToggleLockMode(ToggleLockModeArgs { client_id }) => {
                        client_id.is_none() || *client_id == key_binding_client_id
                    }
                    _ => false,
                };
                let is_stale_key_binding_command = match (key_binding_client_id, &fired_action) {
                    (Some(client_id), Some(fired_action)) => self.is_input_stale(
                        client_id,
                        fired_action.painted_input_pane_moved_by_others_count,
                    ),
                    _ => false,
                };
                let command_result = if is_stale_key_binding_command {
                    CommandResult::Rejected {
                        command_id: command_envelope.command_id,
                        reason: RejectReason::ViewChanged,
                        help: None,
                    }
                } else {
                    self.submit_command(*command_envelope)
                };
                if let (
                    Some(client_id),
                    CommandResult::Rejected {
                        command_id,
                        reason,
                        help,
                    },
                ) = (key_binding_client_id, &command_result)
                {
                    if is_own_lock_command {
                        if let Some(client) = self.get_client_mut(client_id) {
                            client.set_last_settled_lock_command_id(*command_id);
                        }
                    }
                    if !(has_directional_target && *reason == RejectReason::TargetNotFound) {
                        self.send_command_rejection(
                            client_id,
                            *command_id,
                            fired_action.map(|fired_action| fired_action.action_reference),
                            *reason,
                            help.clone(),
                        );
                    }
                }
                // A closed reply channel means the connection thread is gone.
                // A command that applied stays applied.
                let _ = response_sender.send(command_result);
            }
            RuntimeEvent::IpcAttach {
                resume_client_id,
                resume_token,
                viewport_size,
                pane_area,
                can_pan_panes,
                cell_size,
                supports_native_images,
                attached_at,
                client_origin,
                granted_identity,
                remote_attachment,
                max_frames_per_second,
                placement_preview_target,
                painted_input_view,
                is_viewer_local_input_mode_on,
                viewer_consent,
                response_sender,
            } => {
                // The client and its subscription are registered together here:
                // the notification queue in the answer holds every post made
                // before the subscription, and every later post reaches it.
                let attach_accepted = self.handle_ipc_attach(
                    resume_client_id,
                    resume_token,
                    viewport_size,
                    pane_area,
                    can_pan_panes,
                    cell_size,
                    supports_native_images,
                    attached_at,
                    client_origin,
                    granted_identity.as_deref(),
                    max_frames_per_second,
                    placement_preview_target,
                    painted_input_view,
                    is_viewer_local_input_mode_on,
                );
                if let (Some(attach_accepted), Some(remote_attachment)) =
                    (&attach_accepted, remote_attachment)
                {
                    self.file_remote_attachment(attach_accepted.client_id, remote_attachment);
                }
                if let Some(attach_accepted) = &attach_accepted {
                    self.viewer_consent_by_client_id
                        .insert(attach_accepted.client_id, viewer_consent);
                    self.note_client_port_detection_eligibility_change(
                        attach_accepted.client_id,
                        false,
                    );
                }
                let _ = response_sender.send(attach_accepted);
            }
            RuntimeEvent::IpcEndRemoteGrants {
                grant_token_hashes,
                ended_at,
                response_sender,
            } => {
                self.end_remote_grants(&grant_token_hashes, ended_at);
                let _ = response_sender.send(());
            }
            RuntimeEvent::IpcFindTicketClient {
                transfer_ticket,
                response_sender,
            } => {
                let _ =
                    response_sender.send(self.find_transfer_ticket_client_label(&transfer_ticket));
            }
            RuntimeEvent::IpcDiscovery { response_sender } => {
                let _ = response_sender.send(self.build_overview());
            }
            RuntimeEvent::IpcLayout {
                tab_id,
                response_sender,
            } => {
                let _ = response_sender.send(self.build_session_layout(tab_id));
            }
            RuntimeEvent::SetPanePlacementPreview {
                client_id,
                placement_target,
            } => self.set_pane_placement_preview(client_id, placement_target),
            RuntimeEvent::SetViewerLocalInputMode {
                client_id,
                is_viewer_local_input_mode_on,
            } => self.set_viewer_local_input_mode(client_id, is_viewer_local_input_mode_on),
            RuntimeEvent::SetViewerConsent {
                client_id,
                viewer_consent,
            } => self.set_viewer_consent(client_id, viewer_consent),
            RuntimeEvent::ConfirmPanePlacement {
                client_id,
                command_id,
                source_pane_id,
                placement_target,
                expected_placed_tab_layout,
                fired_action,
            } => {
                self.allow_client_frame_now(client_id);
                let _ = self.confirm_pane_placement(
                    client_id,
                    command_id,
                    source_pane_id,
                    placement_target,
                    &expected_placed_tab_layout,
                    fired_action,
                );
            }
            // The restart is taken here, and the swap runs after the loop
            // ends. The caller reads the reply on a socket that is still up.
            RuntimeEvent::IpcRestart { response_sender } => {
                self.is_restart_requested = true;
                let _ = response_sender.send(());
            }
            RuntimeEvent::IpcClipboardCopyPart {
                held_copy_byte_count,
                response_sender,
            } => {
                let _ =
                    response_sender.send(self.check_clipboard_copy_prepare(held_copy_byte_count));
            }
            RuntimeEvent::IpcPrepare { response_sender } => {
                let _ = response_sender.send(());
            }
            RuntimeEvent::IpcClipboardCopyPrepare {
                copied_byte_count,
                response_sender,
            } => {
                let _ = response_sender.send(self.check_clipboard_copy_prepare(copied_byte_count));
            }
            RuntimeEvent::IpcClipboardCopy {
                pane_id,
                clipboard_targets,
                copied_bytes,
                has_local_clipboard_tool,
                response_sender,
            } => {
                let copy_routing = self.route_clipboard_tool_copy(
                    pane_id,
                    &clipboard_targets,
                    copied_bytes,
                    has_local_clipboard_tool,
                );
                let _ = response_sender.send(copy_routing);
            }
            RuntimeEvent::DropUnclaimedClients {
                grace_window_id,
                unclaimed_client_deadline,
            } => {
                if grace_window_id == self.grace_window_id {
                    let unclaimed_client_drop_events =
                        self.handle_drop_unclaimed_clients(unclaimed_client_deadline);
                    self.publish_events(&unclaimed_client_drop_events);
                }
            }
            // The frame the subscriber is owed goes from this pass's
            // `push_due_frames`, at the subscriber's pace.
            RuntimeEvent::QueueRoomFreed => {}
            // The marks of other clients' input that the taken frame named
            // count as taken in this pass's `push_due_frames`.
            RuntimeEvent::QueuedFrameTaken => {}
            RuntimeEvent::ViewerSocketAccepted {
                variable_name,
                peer_process_id,
                connection,
                acknowledgement_sender,
                listener_generation,
            } => {
                self.handle_viewer_socket_accepted(
                    listener_generation,
                    variable_name,
                    peer_process_id,
                    connection,
                );
                let _ = acknowledgement_sender.try_send(());
            }
            RuntimeEvent::ViewerSocketAnswer {
                client_id,
                viewer_socket_request_id,
                is_accepted,
            } => {
                self.handle_viewer_socket_answer(client_id, viewer_socket_request_id, is_accepted);
            }
            RuntimeEvent::ViewerSocketProgramBytes {
                viewer_socket_request_id,
                bytes,
                acknowledgement_sender,
            } => {
                self.handle_viewer_socket_program_bytes(
                    viewer_socket_request_id,
                    bytes,
                    acknowledgement_sender,
                );
            }
            RuntimeEvent::ViewerSocketProgramEnded {
                viewer_socket_request_id,
            } => {
                self.handle_viewer_socket_program_ended(viewer_socket_request_id);
            }
            RuntimeEvent::ViewerSocketRelayWriterFinished {
                viewer_socket_request_id,
            } => {
                self.handle_viewer_socket_relay_writer_finished(viewer_socket_request_id);
            }
            RuntimeEvent::ViewerSocketClientFrame { client_id, frame } => {
                let viewer_socket_request_id = match &frame {
                    koshi_ipc::viewer_socket_stream::ViewerSocketFrame::Data {
                        viewer_socket_request_id,
                        ..
                    }
                    | koshi_ipc::viewer_socket_stream::ViewerSocketFrame::End {
                        viewer_socket_request_id,
                    } => *viewer_socket_request_id,
                };
                self.handle_viewer_socket_client_frame(client_id, viewer_socket_request_id, frame);
            }
        }
        self.record_view_changes(sending_client_id);
        ControlFlow::Continue(())
    }

    /// How long the loop may block at `current_time` before
    /// [`push_due_frames`](Self::push_due_frames) must run: `None` to sleep
    /// until an event, else the shortest of four waits (`Some(ZERO)` to run
    /// now):
    ///
    /// 1. For each subscriber that can take a frame and whose client's view
    ///    changed, the time until its frame pace lets a frame go.
    /// 2. The time until the earliest end of any pane's open
    ///    synchronized-output group.
    /// 3. For each pane with a running image animation that the client of a
    ///    subscriber that can take a frame shows, the first time on one of
    ///    those subscribers' frame grids
    ///    (`FramePace::compute_grid_frame_time`)
    ///    at or after both its next animation frame and `current_time`. An
    ///    animation whose clock has not started is due at once. An animation
    ///    that no such client shows sets no wait.
    /// 4. The time until the earliest expiry of a mark of another client's
    ///    input that a subscriber holds, zero when that expiry is at or before
    ///    `current_time` (`PeerInputView::find_next_mark_expiry`). A mark has
    ///    an expiry once the writing thread of the subscriber's connection
    ///    took a frame that names it.
    /// 5. The time until the earliest deferred read of a pane process's folder
    ///    (`refresh_process_folder`).
    ///
    /// Reads no terminal engine.
    ///
    /// Example — one client at 60 frames a second, which got a frame at
    /// `t`, shows a pane whose animation frame lasts 8 ms: the wait at `t` is
    /// 16666667 ns, not 8 ms. A wake at which the animation shows the same
    /// frame again sends nothing, and the next wait runs to the next grid
    /// time, `t + 33333334 ns`.
    pub fn compute_next_render_wakeup(&self, current_time: Instant) -> Option<Duration> {
        let frame_wakeup = self
            .subscriptions
            .iter()
            .filter(|frame_subscription| {
                self.event_bus
                    .can_take_frame(frame_subscription.subscriber_id)
            })
            .filter_map(|frame_subscription| {
                frame_subscription
                    .frame_pace
                    .compute_frame_wait(current_time)
            })
            .min();
        let folder_read_wakeup = self
            .pane_folder_read_deadlines
            .find_earliest_render_deadline()
            .map(|read_deadline| read_deadline.saturating_duration_since(current_time));
        let synchronized_output_wakeup = self
            .pane_synchronized_output_deadlines
            .find_earliest_render_deadline()
            .map(|render_deadline| render_deadline.saturating_duration_since(current_time));
        let animation_wakeup = self
            .find_shown_animation_wakeup_at(current_time)
            .map(|animation_wakeup_at| animation_wakeup_at.saturating_duration_since(current_time));
        let peer_input_mark_wakeup = self
            .subscriptions
            .iter()
            .filter_map(|frame_subscription| {
                frame_subscription.peer_input_view.find_next_mark_expiry()
            })
            .min()
            .map(|mark_expiry| mark_expiry.saturating_duration_since(current_time));
        let input_sequence_wakeup = self
            .subscriptions
            .iter()
            .filter_map(|frame_subscription| {
                frame_subscription
                    .input_sequence_view
                    .find_next_settlement_deadline()
            })
            .min()
            .map(|settlement_deadline| settlement_deadline.saturating_duration_since(current_time));
        let input_report_wakeup = self
            .subscriptions
            .iter()
            .filter_map(|frame_subscription| frame_subscription.input_report_due_at)
            .min()
            .map(|input_report_due_at| input_report_due_at.saturating_duration_since(current_time));
        [
            frame_wakeup,
            synchronized_output_wakeup,
            animation_wakeup,
            peer_input_mark_wakeup,
            input_sequence_wakeup,
            input_report_wakeup,
            folder_read_wakeup,
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// The earliest time at which an animation frame can reach a client, as
    /// step 3 of [`compute_next_render_wakeup`](Self::compute_next_render_wakeup)
    /// states, or `None` when no client that can take a frame shows a pane
    /// with a running animation. Reads the panes in deadline order, and stops
    /// at the first deadline that is not earlier than the best time found.
    fn find_shown_animation_wakeup_at(&self, current_time: Instant) -> Option<Instant> {
        let mut earliest_wakeup_at: Option<Instant> = None;
        for (animation_deadline, pane_id) in self.pane_animation_deadlines.list_render_deadlines() {
            if earliest_wakeup_at.is_some_and(|wakeup_at| animation_deadline >= wakeup_at) {
                break;
            }
            let grid_wakeup_at = self
                .subscriptions
                .iter()
                .filter(|frame_subscription| {
                    self.event_bus
                        .can_take_frame(frame_subscription.subscriber_id)
                        && self.is_pane_shown_to_client(frame_subscription.client_id, pane_id)
                })
                .map(|frame_subscription| {
                    frame_subscription
                        .frame_pace
                        .compute_grid_frame_time(animation_deadline.max(current_time))
                })
                .min();
            let Some(wakeup_at) = grid_wakeup_at else {
                continue;
            };
            if earliest_wakeup_at.is_none_or(|earliest_wakeup_at| wakeup_at < earliest_wakeup_at) {
                earliest_wakeup_at = Some(wakeup_at);
            }
        }
        earliest_wakeup_at
    }

    /// Run every pane's timed render that is due at `current_time`: for each
    /// pane whose synchronized-output end or animation frame is due, releases
    /// its open synchronized-output group when its time ran out, advances its
    /// image animations to `current_time` (an animation whose clock has not
    /// started starts it at `current_time`), and records its next timed
    /// renders. A changed animation frame marks the view of each subscriber
    /// whose client shows the pane
    /// (`mark_views_showing_pane`).
    ///
    /// No other pane's engine is read. A due pane that no client shows
    /// advances here too, on a pass that runs for another reason. A client
    /// that starts to show it sees the animation frame its full elapsed time
    /// selects.
    pub fn advance_due_pane_renders(&mut self, current_time: Instant) {
        let mut due_pane_ids = self
            .pane_synchronized_output_deadlines
            .take_due_pane_ids(current_time);
        for pane_id in self
            .pane_animation_deadlines
            .take_due_pane_ids(current_time)
        {
            if !due_pane_ids.contains(&pane_id) {
                due_pane_ids.push(pane_id);
            }
        }
        for pane_id in due_pane_ids {
            let is_synchronized_output_expired = self
                .terminal_engine_by_pane_id
                .get(&pane_id)
                .is_some_and(|terminal_engine| {
                    terminal_engine.get_next_synchronized_output_delay(current_time)
                        == Some(Duration::ZERO)
                });
            if is_synchronized_output_expired {
                self.expire_synchronized_output(pane_id, current_time);
            }
            let has_animation_change = self
                .terminal_engine_by_pane_id
                .get_mut(&pane_id)
                .is_some_and(|terminal_engine| {
                    terminal_engine.advance_image_animations(current_time)
                });
            if has_animation_change {
                self.mark_views_showing_pane(pane_id);
            }
            self.refresh_pane_render_deadlines(pane_id, current_time);
        }
        for pane_id in self
            .pane_folder_read_deadlines
            .take_due_pane_ids(current_time)
        {
            if self.refresh_process_folder(pane_id, current_time) {
                self.mark_views_listing_floating_pane(pane_id);
                self.mark_views_showing_pane(pane_id);
            }
        }
    }

    /// Record `pane_id`'s next timed renders, read from its engine at
    /// `current_time`: its next image animation frame, and the end of its open
    /// synchronized-output group. A pane with neither, or with no engine, has
    /// no timed render.
    pub(crate) fn refresh_pane_render_deadlines(&mut self, pane_id: PaneId, current_time: Instant) {
        let terminal_engine = self.terminal_engine_by_pane_id.get(&pane_id);
        let animation_deadline = terminal_engine
            .and_then(|terminal_engine| {
                terminal_engine.get_next_image_animation_delay(current_time)
            })
            .map(|animation_delay| current_time + animation_delay);
        let synchronized_output_deadline = terminal_engine
            .and_then(|terminal_engine| {
                terminal_engine.get_next_synchronized_output_delay(current_time)
            })
            .map(|synchronized_output_delay| current_time + synchronized_output_delay);
        self.pane_animation_deadlines
            .set_pane_render_deadline(pane_id, animation_deadline);
        self.pane_synchronized_output_deadlines
            .set_pane_render_deadline(pane_id, synchronized_output_deadline);
    }

    /// Run the timed renders due at `current_time`
    /// ([`advance_due_pane_renders`](Self::advance_due_pane_renders)), mark
    /// the views the pass changed and build again the placement previews that
    /// read a changed state (`mark_changed_views`), bring each subscriber's
    /// marks of other clients' input up to date at `current_time`
    /// (`Server::update_peer_input_marks`), hand a fresh snapshot to each
    /// paused subscriber that can take one
    /// ([`resync_lagged`](Self::resync_lagged)), then put each client's
    /// current frame on its queue when its frame is due
    /// ([`push_frames`](Self::push_frames)). A view change that a timed render
    /// makes reaches the frames of the same pass: a bell that a
    /// synchronized-output timeout releases marks the frame of every client of
    /// the session in that pass. The snapshots and the frames are built from
    /// the same state. A serve loop calls it once per pass, after the events it
    /// read.
    pub fn push_due_frames(&mut self, current_time: Instant) {
        self.advance_due_pane_renders(current_time);
        self.mark_changed_views();
        self.update_peer_input_marks(current_time);
        self.update_input_sequences(current_time);
        self.resync_lagged(current_time);
        self.push_frames(current_time);
    }

    /// Whether any pane's PTY is still live — the loop exits once none remain.
    pub fn has_active_panes(&self) -> bool {
        !self.live_pane_ids.is_empty()
    }

    /// Immediately group-kill every live pane's child (`KillPolicy::Tree`),
    /// reaping every descendant. The abrupt teardown for the panic path — no
    /// grace window while unwinding; the normal quit path takes the staged
    /// [`Server::shutdown`].
    pub fn kill_all_panes(&mut self) {
        let pty_backend = Arc::clone(self.get_pty_backend());
        for pane_id in self.live_pane_ids.iter().copied() {
            let _ = pty_backend.kill_pane(pane_id, KillPolicy::Tree);
        }
    }
}

#[cfg(test)]
mod tests;
