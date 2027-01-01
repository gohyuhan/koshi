//! Client lifecycle (attach, resize, detach) and the handlers of commands
//! that change one client's own state: lock mode, mouse select, and that
//! client's move, pin and minimize of a floating pane.

use super::*;

use std::collections::HashSet;

use koshi_core::client::{is_same_shown_label, resolve_client_label};
use koshi_core::geometry::PixelCellSize;
use koshi_core::notification::NotificationSubject;
use koshi_ipc::placement::PanePlacementPreviewTarget;
use koshi_ipc::protocol::{ConnectionToken, PaintedInputView, ViewerConsent};

use crate::runtime::event::AttachAccepted;
use crate::runtime::presence_notice::{
    build_presence_notice, format_presence_notice, PresenceChange,
};
use crate::runtime::saved_view::SavedView;
use koshi_session::client::ArrivalNotice;

impl Server {
    /// Record `cell_size` as the measured cell size of `client_id`, then reflow
    /// the tab it views and the session's floating panes. A client that no
    /// session holds changes nothing.
    /// Publishes one [`Event::PtyResized`] per resized PTY: the tab's panes
    /// first, then the floating panes
    /// ([`reflow_floating_panes`](Self::reflow_floating_panes)).
    pub(crate) fn handle_client_cell_size(
        &mut self,
        client_id: ClientId,
        cell_size: PixelCellSize,
    ) {
        let Some(session_id) = self
            .get_session_for_client(client_id)
            .map(|session| session.session_id)
        else {
            return;
        };
        let Some(session) = self.session_by_id.get_mut(&session_id) else {
            return;
        };
        let Some(client) = session.clients.get_client_by_id(client_id) else {
            return;
        };
        let active_tab_id = client.get_active_tab_id();
        if let Some(client) = session.clients.get_client_mut_by_id(client_id) {
            client.update_cell_size(Some(cell_size));
        }
        let pty_backend = Arc::clone(self.get_pty_backend());
        let mut emitted_events = Vec::new();
        self.reflow_tab_if_viewed(
            pty_backend.as_ref(),
            session_id,
            active_tab_id,
            &mut emitted_events,
        );
        self.reflow_floating_panes(pty_backend.as_ref(), session_id, &mut emitted_events);
        self.publish_events(&emitted_events);
    }

    /// Serve one attach arriving over the control socket, in this single
    /// dispatcher turn: settle which client this is, register it on the tab it
    /// views, publish what the attach emitted, subscribe it to the session's
    /// deliveries, and read the session's notification queue back.
    ///
    /// `resume_client_id` names the client record a caller asks to come back as, after
    /// the session replaced its own process image. The record is handed back
    /// when the swap carried it and no attach has claimed it since
    /// (`client_ids_awaiting_reconnect`), the tab it was viewing still exists,
    /// and `resume_token` stands for the record
    /// ([`SavedViewStore::find_client_id_by_resume_token`](crate::runtime::saved_view::SavedViewStore::find_client_id_by_resume_token)):
    /// the token its last attach minted, or the token that attach presented
    /// while the client has not said that it read its answer. The arriving viewport, pane area
    /// and origin replace the record's, and its per-tab focus, zoom, scrollback
    /// offsets, selections, floating view, lock mode, mouse selection mode,
    /// label and color all stay. That is the
    /// whole of the `resume_client_id` path — no `resume_client_id`, an id the session does not
    /// hold, an id whose tab is gone, an id that an attach in this process
    /// minted or already claimed, and an id presented with no token or another client's token all
    /// mint a fresh client instead, so an attach never fails over
    /// `resume_client_id`. Example: after a swap, a viewer that names the
    /// owner's client id with no token attaches as a fresh client, and the
    /// owner's own attach with its token takes its record back. Example:
    /// `bob` claims a record after a swap, and the answer is lost on the wire.
    /// The next dial names the same id with the same token, takes the claimed
    /// record over, and gets a fresh id.
    ///
    /// `resume_token` names the view a caller asks to have back, filed when
    /// that caller's last client detached. A token that proves a
    /// `resume_client_id` claim has no view filed under it: a client's view is
    /// filed only once its record goes. A client that takes a view back gets
    /// the id of the client that left it ([`SavedView::client_id`]). The one
    /// exception is a takeover of an attached client, described below. The
    /// view puts the client on the tab it names while the session holds that
    /// tab, gives the client the `color_index` and the label it names while
    /// no attached client holds each one ([`Self::handle_client_attach`]),
    /// and then restores the rest of the view onto the client
    /// ([`Self::restore_saved_view`]). The pane downloads offered to the
    /// client that left the view go to the client that takes it back
    /// ([`Self::move_returned_client_offers`]), before it subscribes.
    /// Example: remote `bob` drops its link, and the session files its view.
    /// `bob` dials again with its token and attaches with the same client id.
    /// The token
    /// is consumed by this one attach: presenting it again restores nothing. A
    /// token the session holds no view under, and a token older than 24
    /// hours, attach with a fresh view instead of failing. An attach that
    /// returns `None` reads no token and spends none: that view stands until
    /// its 24 hours run out.
    ///
    /// A token minted for a client that is still attached, or for a record
    /// that came across a swap and still awaits reconnect, takes that client
    /// over: its view is filed under the token ([`Self::save_client_view`]),
    /// its record is removed with no quit, and the view comes back onto the
    /// client that then registers. A client taken over while attached is
    /// replaced by a client with a fresh id, and the late detach and input of
    /// its connection name a client the session no longer holds. A record
    /// awaiting reconnect is replaced by a client with the same id. Its subscription goes with
    /// the record, and every mouse button it holds is released
    /// ([`Self::release_client_mouse_buttons`]). Example: a viewer on another
    /// machine dials again before the session read that its first link
    /// dropped; the dial gets the view back, and the session holds one client
    /// for that viewer, not two.
    ///
    /// A freshly minted client with no saved view, or with a saved view whose
    /// tab the session no longer holds, opens on the session's starting tab
    /// ([`Session::starting_tab_id`]) while the session holds it, else on the
    /// tab with the lowest index. Example: the first terminal of a profile
    /// whose second tab carries `focus` opens on that tab, and a second
    /// terminal opens on the first tab.
    ///
    /// Every accepted attach mints a new token, carried back on
    /// [`AttachAccepted::resume_token`].
    ///
    /// `pane_area` is recorded on the client record, `None` included, and
    /// handed back on [`AttachAccepted::pane_area`]. `cell_size` is the
    /// terminal's measured cell size in pixels, recorded before the tab
    /// reflows; `None` records no measurement.
    ///
    /// Registration, subscription, and the copies of the session's notification
    /// queue and of its held panes land in the same turn.
    /// [`AttachAccepted::notification_queue`] holds every post made before the
    /// subscription, and every later post reaches the subscription: no post
    /// can slip between them. [`AttachAccepted::held_panes`] lists every pane
    /// the session holds at the subscription, and the subscription receives
    /// each later raise, clear and close of a pane. The
    /// subscription also receives each quit and restart published after it
    /// ([`EventBus::publish`](crate::runtime::bus::EventBus::publish)), and
    /// its first frame is due at once. `None` when no session is
    /// running, or when the one running holds no tab to view — neither is
    /// something a client can attach to. `attached_at` is supplied by the
    /// caller, and the client's record reads no clock; a notice the attach
    /// posts carries the wall-clock time of its post. The subscription
    /// gets a frame at most `max_frames_per_second` times a second
    /// ([`subscribe`](Self::subscribe)).
    ///
    /// `placement_preview_target` is named as the client's placement preview
    /// after its view is restored and before it subscribes
    /// ([`set_pane_placement_preview`](Self::set_pane_placement_preview)).
    /// The client's first frame carries the target's preview. `None` names no
    /// target.
    ///
    /// `painted_input_view` starts the client's input counts at the
    /// subscription ([`subscribe`](Self::subscribe)): the input fields of the
    /// newest frame the caller painted on an earlier connection, or `None` on
    /// a first attach.
    ///
    /// `supports_native_images` says whether the caller's terminal paints
    /// native images. A tab takes the cell size of the earliest such client
    /// that reported one before that of any other client
    /// ([`Session::get_tab_cell_size`](koshi_session::session::state::Session::get_tab_cell_size)).
    ///
    /// `is_viewer_local_input_mode_on` is recorded on the client before it
    /// subscribes ([`set_viewer_local_input_mode`](Self::set_viewer_local_input_mode)).
    /// The next frame of every other client of the session names the client's
    /// keys as the caller's viewer has them.
    ///
    /// `client_origin` and `granted_identity` describe the connection, as
    /// [`Self::handle_client_attach`] reads them: a freshly minted client with
    /// no saved view, or whose saved label another client holds, takes its
    /// label from them, and a client record taken back keeps its label.
    ///
    /// The attach posts no arrival notice. A client the attach mints owes the
    /// other clients one ([`Client::get_unannounced_arrival`]):
    /// [`ArrivalNotice::Joined`] when it took back no view,
    /// [`ArrivalNotice::Reconnected`] when it took back the view of a client
    /// they saw arrive, and the notice that client still owed when they never
    /// saw it arrive. A token that takes over a record awaiting its re-attach
    /// passes that record's notice on as it stood, and a claimed record keeps
    /// its own. The notice posts once the client proves it holds this answer
    /// ([`handle_attach_answer_received`](Self::handle_attach_answer_received)).
    /// A record the token names that frames list goes first, with
    /// [`PresenceChange::Disconnected`] when the other clients saw it arrive.
    ///
    /// A presented token that claimed a record or took back a view keeps
    /// standing for the client until that proof
    /// ([`SavedViewStore::hold_presented_token`](crate::runtime::saved_view::SavedViewStore::hold_presented_token)):
    /// a client whose answer was lost comes back with the token it still
    /// holds. Example: `bob` dials again, and the answer is lost on the wire.
    /// The next dial presents the same token, takes back the same view, and
    /// every other client gets `bob (2) reconnected` once.
    // Carries the whole of one attach request: what it claims back (`resume_client_id`,
    // `resume_token`), the view it arrives with (`viewport_size`, `pane_area`,
    // `cell_size`, `supports_native_images`, `placement_preview_target`, `painted_input_view`,
    // `is_viewer_local_input_mode_on`), who the connection carries
    // (`client_origin`, `granted_identity`), and how the connection is served
    // (`attached_at`, `max_frames_per_second`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn handle_ipc_attach(
        &mut self,
        resume_client_id: Option<ClientId>,
        resume_token: Option<ConnectionToken>,
        viewport_size: Size,
        pane_area: Option<PaneArea>,
        can_pan_panes: bool,
        cell_size: Option<PixelCellSize>,
        supports_native_images: bool,
        attached_at: SystemTime,
        client_origin: ClientOrigin,
        granted_identity: Option<&str>,
        max_frames_per_second: u16,
        placement_preview_target: Option<PanePlacementPreviewTarget>,
        painted_input_view: Option<PaintedInputView>,
        is_viewer_local_input_mode_on: bool,
    ) -> Option<AttachAccepted> {
        let session = self.get_sole_session()?;
        let session_id = session.session_id;
        let starting_tab_id = session.find_starting_tab_id()?;

        let claimed_client_view = resume_client_id.and_then(|claimed_client_id| {
            let client = session.clients.get_client_by_id(claimed_client_id)?;
            let client_active_tab_id = client.get_active_tab_id();
            let is_awaiting_reconnect = self
                .client_ids_awaiting_reconnect
                .contains(&claimed_client_id);
            let is_claim_proven = resume_token.as_ref().is_some_and(|resume_token| {
                self.saved_view_store
                    .find_client_id_by_resume_token(resume_token)
                    == Some(claimed_client_id)
            });
            (session.tabs.contains_key(&client_active_tab_id)
                && is_awaiting_reconnect
                && is_claim_proven)
                .then_some((claimed_client_id, client_active_tab_id))
        });
        let mut emitted_events = Vec::new();
        // A token minted for a client the session still holds, attached or
        // awaiting its re-attach, or still held for it: that client's view is
        // filed under the token and taken below, and its record goes. A record
        // that frames list goes as disconnected when the other clients saw it
        // arrive; a record awaiting its re-attach goes with no notice.
        let mut is_taking_over_waiting_record = false;
        let mut is_taking_over_attached_record = false;
        let mut taken_over_typist_pane_ids: Vec<PaneId> = Vec::new();
        let mut taken_over_operator_pane_ids: Vec<PaneId> = Vec::new();
        if let (None, Some(resume_token)) = (claimed_client_view, resume_token.as_ref()) {
            if let Some(previous_client_id) = self
                .saved_view_store
                .find_client_id_by_resume_token(resume_token)
            {
                let is_listed_as_peer = !self
                    .client_ids_awaiting_reconnect
                    .remove(&previous_client_id);
                is_taking_over_waiting_record = !is_listed_as_peer;
                is_taking_over_attached_record = is_listed_as_peer;
                taken_over_typist_pane_ids = self
                    .last_typist_client_id_by_pane_id
                    .iter()
                    .filter(|(_, typist_client_id)| **typist_client_id == previous_client_id)
                    .map(|(pane_id, _)| *pane_id)
                    .collect();
                taken_over_operator_pane_ids = self
                    .last_operator_by_pane_id
                    .iter()
                    .filter(|(_, operator)| operator.client_id == previous_client_id)
                    .map(|(pane_id, _)| *pane_id)
                    .collect();
                self.save_client_view(previous_client_id, attached_at);
                // The attach below reflows the tab and the floating panes
                // once, with the new client counted.
                self.remove_client_record(
                    previous_client_id,
                    is_listed_as_peer,
                    is_listed_as_peer.then_some(PresenceChange::Disconnected),
                );
            }
        }
        let saved_view = resume_token.as_ref().and_then(|resume_token| {
            self.saved_view_store
                .take_saved_view(resume_token, attached_at)
        });
        let minted_client_unannounced_arrival = match &saved_view {
            Some(saved_view) if is_taking_over_waiting_record => saved_view.unannounced_arrival,
            Some(saved_view) => Some(
                saved_view
                    .unannounced_arrival
                    .unwrap_or(ArrivalNotice::Reconnected),
            ),
            None => Some(ArrivalNotice::Joined),
        };
        let last_taken_request_id = match (claimed_client_view, &saved_view) {
            (Some((claimed_client_id, _)), _) => self
                .get_client_mut(claimed_client_id)
                .map(|client| client.get_last_taken_request_id()),
            (None, Some(saved_view)) => Some(saved_view.last_taken_request_id),
            (None, None) => None,
        };
        let held_presented_token =
            resume_token.filter(|_| claimed_client_view.is_some() || saved_view.is_some());
        let (client_id, active_tab_id) = match claimed_client_view {
            Some(claimed_client_view) => claimed_client_view,
            None => {
                let session = self
                    .session_by_id
                    .get(&session_id)
                    .expect("session located above");
                let active_tab_id = saved_view
                    .as_ref()
                    .map(|saved_view| saved_view.active_tab_id)
                    .filter(|tab_id| session.tabs.contains_key(tab_id))
                    .unwrap_or(starting_tab_id);
                // A client taken over while attached is replaced by a client
                // with a fresh id. Every other view that comes back keeps the
                // id of the client that left it.
                let client_id = match &saved_view {
                    Some(saved_view) if !is_taking_over_attached_record => saved_view.client_id,
                    _ => ClientId::new(),
                };
                (client_id, active_tab_id)
            }
        };
        self.client_ids_awaiting_reconnect.remove(&client_id);

        emitted_events.extend(self.handle_client_attach(
            session_id,
            client_id,
            viewport_size,
            pane_area,
            can_pan_panes,
            active_tab_id,
            cell_size,
            supports_native_images,
            attached_at,
            client_origin,
            granted_identity,
            saved_view.as_ref(),
        ));
        if let (Some(last_taken_request_id), Some(client)) =
            (last_taken_request_id, self.get_client_mut(client_id))
        {
            client.set_last_taken_request_id(last_taken_request_id);
        }
        if let Some(saved_view) = saved_view {
            self.move_returned_client_offers(saved_view.client_id, client_id);
        }
        for taken_over_pane_id in taken_over_typist_pane_ids {
            self.last_typist_client_id_by_pane_id
                .insert(taken_over_pane_id, client_id);
        }
        let attached_client_label = self
            .session_by_id
            .get(&session_id)
            .and_then(|session| session.clients.get_client_by_id(client_id))
            .map(|client| client.get_label().to_owned())
            .unwrap_or_default();
        for taken_over_pane_id in taken_over_operator_pane_ids {
            self.last_operator_by_pane_id.insert(
                taken_over_pane_id,
                crate::resume::PaneOperator {
                    client_id,
                    client_label: attached_client_label.clone(),
                },
            );
        }
        if claimed_client_view.is_none() {
            if let Some(client) = self
                .session_by_id
                .get_mut(&session_id)
                .and_then(|session| session.clients.get_client_mut_by_id(client_id))
            {
                client.set_unannounced_arrival(minted_client_unannounced_arrival);
            }
        }
        if let Some(held_presented_token) = held_presented_token {
            self.saved_view_store
                .hold_presented_token(client_id, &held_presented_token);
        }
        self.publish_events(&emitted_events);
        self.set_pane_placement_preview(client_id, placement_preview_target);
        self.set_viewer_local_input_mode(client_id, is_viewer_local_input_mode_on);

        let (deliveries, writer_handoff) =
            self.subscribe(client_id, max_frames_per_second, painted_input_view);
        let resume_token = self.saved_view_store.mint_resume_token(client_id);
        let session = self
            .session_by_id
            .get(&session_id)
            .expect("session located above");
        Some(AttachAccepted {
            client_id,
            session_id,
            notification_queue: session.notification_queue.clone(),
            held_panes: session.list_held_panes(),
            deliveries,
            writer_handoff,
            ending_notice: Arc::clone(self.event_bus.get_ending_notice()),
            resume_token,
            pane_area,
            last_taken_request_id,
        })
    }

    /// The label of the attached client whose transfer ticket is
    /// `transfer_ticket`, or `None` when no client holds it. Every filed
    /// ticket is compared, each through its last byte
    /// ([`ConnectionToken`]'s `==`).
    pub(crate) fn find_transfer_ticket_client_label(
        &self,
        transfer_ticket: &ConnectionToken,
    ) -> Option<String> {
        let mut matched_client_id = None;
        for (&client_id, remote_attachment) in &self.remote_attachment_by_client_id {
            if remote_attachment.transfer_ticket.as_ref() == Some(transfer_ticket) {
                matched_client_id = Some(client_id);
            }
        }
        let matched_client_id = matched_client_id?;
        let session = self.session_by_id.values().find(|session| {
            session
                .clients
                .get_client_by_id(matched_client_id)
                .is_some()
        })?;
        session
            .clients
            .get_client_by_id(matched_client_id)
            .map(|client| client.get_label().to_string())
    }

    /// Record whether the viewer of `client_id` keeps its keys in one of its
    /// local input modes
    /// ([`Session::set_client_viewer_local_input_mode`](koshi_session::session::state::Session::set_client_viewer_local_input_mode)).
    /// The pane a keystroke from the client types into
    /// ([`find_typed_pane`](Self::find_typed_pane)) does not change. A client
    /// no session holds changes nothing.
    ///
    /// Example: client `2` types in pane 5 and opens its notification center.
    /// The next frame of client `1` names no pane for client `2`; a key that
    /// client `2` sends after it closes the center still reaches pane 5.
    pub(crate) fn set_viewer_local_input_mode(
        &mut self,
        client_id: ClientId,
        is_viewer_local_input_mode_on: bool,
    ) {
        if let Some(session) = self.get_session_for_client_mut(client_id) {
            session.set_client_viewer_local_input_mode(client_id, is_viewer_local_input_mode_on);
        }
    }

    /// Put `saved_view` back on `client_id` in `session_id`. It solves
    /// nothing and resizes nothing: the caller reflows after it.
    ///
    /// Applies the focus history of each tab first, oldest pane first, so the
    /// saved newest pane ends up focused and the panes the attach focused come
    /// after the saved ones. Then the zoomed pane of each tab, then the scroll
    /// offset of each pane, then the floating view
    /// ([`Client::replace_floating_view`]). Saved `[a, b]` over an attach
    /// focus `[c]` gives `[a, b, c]`.
    /// [`Client::update_focused_pane`] moves an existing zoom onto the pane it
    /// focuses; the zoom pass runs after it, and leaves each tab zoomed on the
    /// pane `saved_view` names.
    ///
    /// A focus history pane or a zoom entry naming a tab the session does not
    /// hold, or a pane that tab's layout does not hold, is dropped instead of
    /// applied: with none of a tab's saved panes applied, that tab keeps the
    /// focus the attach gave it and stays tiled. A scroll
    /// entry naming a pane the session does not hold is dropped, and that
    /// pane sits at the live bottom. A floating view entry naming a floating
    /// pane the session does not hold is dropped, and the newest floating pane
    /// still shown takes the floating focus. A floating pane the saved view
    /// holds no entry for is minimized at the default placement. Inside each
    /// floating pane, a saved focus history pane or zoom that its tree does not
    /// hold is dropped, and a history left empty holds the floating pane's
    /// first pane in layout order. A
    /// scroll offset past the lines its pane still retains is cut down to that
    /// count — an offset of 500 onto a pane retaining 120 lines restores 120,
    /// and onto a pane whose scrollback was erased restores 0, the live
    /// bottom.
    ///
    /// A restore that moves the client's input off the pane it was on appends
    /// one [`Event::PaneFocused`] naming the pane that takes the input after
    /// the restore ([`build_pane_focused_event`]), with `tab_id: None` for a
    /// floating pane. A session or a client that is gone changes nothing.
    fn restore_saved_view(
        &mut self,
        session_id: SessionId,
        client_id: ClientId,
        saved_view: &SavedView,
        emitted_events: &mut Vec<Event>,
    ) {
        let Some(session) = self.session_by_id.get_mut(&session_id) else {
            return;
        };
        let floating_set = &session.floating_set;
        let tab_by_id = &session.tabs;
        let pane_registry = &session.panes;
        let Some(client) = session.clients.get_client_mut_by_id(client_id) else {
            return;
        };
        let previous_focused_pane_id = client.get_active_focused_pane_id();
        let is_pane_in_tab_layout = |tab_id: TabId, pane_id: PaneId| {
            tab_by_id
                .get(&tab_id)
                .is_some_and(|tab| tab.get_layout_tree().has_pane(pane_id))
        };
        for (&tab_id, saved_focus_history) in &saved_view.focus_history_by_tab_id {
            for &pane_id in saved_focus_history.iter().rev() {
                if is_pane_in_tab_layout(tab_id, pane_id) {
                    client.update_focused_pane(tab_id, pane_id);
                }
            }
        }
        for (&tab_id, &pane_id) in &saved_view.zoomed_pane_id_by_tab_id {
            if is_pane_in_tab_layout(tab_id, pane_id) {
                client.zoom_pane(tab_id, pane_id);
            }
        }
        for (&pane_id, &scroll_offset) in &saved_view.scroll_offset_by_pane_id {
            if pane_registry.get_pane_record_by_id(pane_id).is_some() {
                let retained_line_count =
                    self.terminal_engine_by_pane_id
                        .get(&pane_id)
                        .map_or(0, |terminal_engine| {
                            terminal_engine
                                .get_terminal_state()
                                .get_scrollback()
                                .get_retained_line_count()
                        });
                client.set_scroll_offset(pane_id, scroll_offset.min(retained_line_count));
            }
        }
        client.replace_floating_view(
            &saved_view.floating_pane_view_by_floating_pane_id,
            &saved_view.shown_floating_pane_ids,
            floating_set,
        );
        emitted_events.extend(build_pane_focused_event(client, previous_focused_pane_id));
    }

    /// Attach a client to `session_id` viewing `active_tab_id`, then reconcile the
    /// affected tabs' PTY sizes. The client's entry in every other client's
    /// peer list is marked changed
    /// ([`Session::mark_client_presence_changed`]): the next frame of every
    /// other client of the session lists it.
    ///
    /// With a `saved_view`, the rest of that view goes back on the client
    /// (`Self::restore_saved_view`) before any tab reflows: each pane of the
    /// tab is resized at most once.
    ///
    /// An id that `session_id` already holds is a re-attach: its view updates in place, keeping its per-tab
    /// focus, zoom, scrollback offsets, selections, floating view, lock mode,
    /// mouse selection mode, label and `color_index`, and the tab it moves off of
    /// reflows too. A fresh id is registered anew with a label and a
    /// `color_index` that no attached client holds. A label is held when it
    /// shows the same text as the label of an attached client
    /// ([`is_same_shown_label`]):
    ///
    /// - the label is the label of `saved_view` while no attached client holds
    ///   it, else the label [`resolve_client_label`] gives for `client_origin`
    ///   and `granted_identity`;
    /// - the index is the `color_index` of `saved_view` while no attached
    ///   client holds it, else the lowest index no attached client holds.
    ///
    /// Example: with indexes `0` and `2` held and no saved view, the fresh id
    /// takes `1`; with `0` to `11` held, it takes `12`; with a saved view
    /// holding `5` and `bob-2`, and both free, it takes `5` and `bob-2`. With
    /// `bob-2` held, a remote client whose grant is `bob` takes `bob-3`.
    ///
    /// A fresh id also takes the session's starting lock: a session seeded from
    /// a profile carrying `lock` registers its first client in
    /// [`LockMode::Locked`] and emits [`Event::InputModeChanged`] for it. The
    /// flag is spent by that attach, so every client after it starts in
    /// [`LockMode::Normal`].
    ///
    /// A fresh id that takes the session's starting tab
    /// ([`Session::take_starting_tab_id`]) focuses, in every tab, the newest
    /// pane of that tab's focus history
    /// ([`Tab::list_focus_mru`](koshi_session::session::state::Tab::list_focus_mru)).
    /// Only the tab it views emits an [`Event::PaneFocused`]. A tab with an
    /// empty history is left to the landing pane. Example: in a session seeded
    /// from a profile whose first tab marks its second pane `focus`, the first
    /// client focuses that second pane, and a second client focuses the first
    /// pane.
    ///
    /// `client_origin` is where the connection carrying this attach came from,
    /// recorded as the client's [`ClientOrigin`]. A re-attach overwrites the
    /// origin the client already carried and keeps its label. Example: the
    /// first terminal of the host account is `host` and the second `host-2`;
    /// a remote client whose grant is `bob` is `bob`.
    ///
    /// Records `pane_area` and `cell_size` on the client, `None` included: a re-attach that reports
    /// none replaces an earlier report. `cell_size` and `supports_native_images`, whether the
    /// client's terminal paints native images, are recorded before the tab reflows. The viewer
    /// joins each affected tab's size ([`Session::get_tab_size`], the per-axis
    /// minimum of every viewing client's pane area; a client reporting [`PaneArea::Starving`]
    /// contributes none), so a smaller client shrinks a tab and a departing one lets it grow: the
    /// tab's live panes reflow to the new size, one [`Event::PtyResized`] each. A tab with no
    /// tab size keeps its sizes. After the tabs, the session's floating panes reflow to their
    /// floating viewports ([`Session::compute_floating_pane_viewport`]). An attach naming an unknown session, or a tab the session
    /// does not hold, is dropped. `attached_at` is supplied by the producer; the handler never
    /// reads the clock itself.
    // Carries the whole of one attach: where it lands (`session_id`,
    // `client_id`, `active_tab_id`), the view it arrives with (`viewport_size`,
    // `pane_area`, `cell_size`), where it came from (`attached_at`,
    // `client_origin`, `granted_identity`), and the view it left behind
    // (`saved_view`).
    #[allow(clippy::too_many_arguments)]
    pub fn handle_client_attach(
        &mut self,
        session_id: SessionId,
        client_id: ClientId,
        viewport_size: Size,
        pane_area: Option<PaneArea>,
        can_pan_panes: bool,
        active_tab_id: TabId,
        cell_size: Option<PixelCellSize>,
        supports_native_images: bool,
        attached_at: SystemTime,
        client_origin: ClientOrigin,
        granted_identity: Option<&str>,
        saved_view: Option<&SavedView>,
    ) -> Vec<Event> {
        let pty_backend = Arc::clone(self.get_pty_backend());
        let mut emitted_events = Vec::new();

        // Validate the target: an attach naming an unknown session, or a tab the
        // session does not hold, is dropped.
        match self.session_by_id.get(&session_id) {
            Some(session) if session.tabs.contains_key(&active_tab_id) => {}
            _ => return Vec::new(),
        }
        let session = self
            .session_by_id
            .get_mut(&session_id)
            .expect("target session validated above");

        // A same-session re-attach updates the view in place, preserving the
        // client's accumulated state and yielding the tab it moved off of; a
        // fresh id is registered anew and has no prior tab.
        let previous_solve = session
            .clients
            .get_client_by_id(client_id)
            .filter(|client| client.get_active_tab_id() == active_tab_id)
            .and_then(|client| session.compute_client_solve(client, active_tab_id))
            .map(|solve| solve.into_owned());
        let previous_tab_id = if let Some(client) = session.clients.get_client_mut_by_id(client_id)
        {
            let previous_tab_id = client.get_active_tab_id();
            client.update_viewport_size(viewport_size);
            client.update_pane_area(pane_area);
            client.update_can_pan_panes(can_pan_panes);
            client.update_active_tab_id(active_tab_id);
            client.update_cell_size(cell_size);
            client.update_native_image_support(supports_native_images);
            client.update_origin(client_origin);
            Some(previous_tab_id)
        } else {
            let held_labels: Vec<&str> = session
                .clients
                .list_attached_clients()
                .map(Client::get_label)
                .collect();
            let is_label_held = |candidate_label: &str| {
                held_labels
                    .iter()
                    .any(|held_label| is_same_shown_label(held_label, candidate_label))
            };
            let label = match saved_view {
                Some(saved_view) if !is_label_held(&saved_view.label) => saved_view.label.clone(),
                _ => resolve_client_label(client_origin, granted_identity, is_label_held),
            };
            let held_color_indexes: HashSet<u32> = session
                .clients
                .list_attached_clients()
                .map(|client| client.get_color_index())
                .collect();
            let color_index = match saved_view {
                Some(saved_view) if !held_color_indexes.contains(&saved_view.color_index) => {
                    saved_view.color_index
                }
                _ => (0..)
                    .find(|candidate_color_index| {
                        !held_color_indexes.contains(candidate_color_index)
                    })
                    .expect("n attached clients hold at most n of the indexes 0 to n"),
            };
            let mut client = Client::from_attachment(
                client_id,
                session_id,
                attached_at,
                viewport_size,
                pane_area,
                active_tab_id,
                client_origin,
                label,
                color_index,
            );
            client.update_can_pan_panes(can_pan_panes);
            client.update_cell_size(cell_size);
            client.update_native_image_support(supports_native_images);
            // A profile carrying `lock` hands its starting mode to the first
            // client that attaches, and the flag is spent there.
            if session.take_start_lock() {
                client.update_lock_mode(LockMode::Locked);
                emitted_events.push(Event::InputModeChanged(InputModeChanged {
                    client_id,
                    lock_mode: LockMode::Locked,
                }));
            }
            session.attach_client(client);
            // The first client of a session seeded from a profile focuses, in
            // each tab, the newest pane of that tab's focus history.
            if session.take_starting_tab_id().is_some() {
                let tab_active_pane_ids: Vec<(TabId, PaneId)> = session
                    .tabs
                    .values()
                    .filter_map(|tab| Some((tab.get_tab_id(), *tab.list_focus_mru().first()?)))
                    .collect();
                for (tab_id, tab_active_pane_id) in tab_active_pane_ids {
                    if tab_id == active_tab_id {
                        emitted_events.extend(update_client_tab_focus(
                            session,
                            client_id,
                            tab_id,
                            tab_active_pane_id,
                        ));
                    } else if let Some(client) = session.clients.get_client_mut_by_id(client_id) {
                        let _ = client.update_focused_pane(tab_id, tab_active_pane_id);
                    }
                }
            }
            None
        };

        // A client with no focus in the tab it now views lands on that tab's
        // landing pane. A client that already focused a pane here keeps it.
        tab_ops::land_focus(session, client_id, active_tab_id, &mut emitted_events);
        if let Some(saved_view) = saved_view {
            self.restore_saved_view(session_id, client_id, saved_view, &mut emitted_events);
        }

        // Reflow the tab the client now views, plus — on a same-session move —
        // the one it left.
        self.reflow_tab_after_client_view_change(
            pty_backend.as_ref(),
            session_id,
            active_tab_id,
            client_id,
            previous_solve,
            &mut emitted_events,
        );
        if let Some(previous_tab_id) = previous_tab_id {
            if previous_tab_id != active_tab_id {
                self.reflow_tab_if_viewed(
                    pty_backend.as_ref(),
                    session_id,
                    previous_tab_id,
                    &mut emitted_events,
                );
            }
        }
        self.reflow_floating_panes(pty_backend.as_ref(), session_id, &mut emitted_events);
        self.session_by_id
            .get_mut(&session_id)
            .expect("target session validated above")
            .mark_client_presence_changed(client_id);

        emitted_events
    }

    /// Update one client's full terminal viewport, reconcile the active tab's
    /// pane region and PTYs, then reflow the session's floating panes to their
    /// floating viewports ([`Session::compute_floating_pane_viewport`]). A changed viewport marks
    /// the client's own view changed. A tab solved again at a new size marks
    /// the view of every client viewing it, and a floating pane solved again
    /// marks the view of every client of the session.
    ///
    /// `pane_area`, `can_pan_panes` and `cell_size` replace the client's
    /// reports, `None` included. A changed `can_pan_panes` changes which
    /// clients size a pane ([`koshi_session::client::SmallestViewerSize`]). A
    /// resize reporting [`PaneArea::Starving`] from the tab's only viewer
    /// resizes no PTY of that tab; that client's next frame carries every pane
    /// suppressed.
    pub fn handle_client_resize(
        &mut self,
        client_id: ClientId,
        viewport_size: Size,
        pane_area: Option<PaneArea>,
        can_pan_panes: bool,
        cell_size: Option<PixelCellSize>,
    ) -> Vec<Event> {
        let pty_backend = Arc::clone(self.get_pty_backend());
        let Some(session_id) = self
            .get_session_for_client(client_id)
            .map(|session| session.session_id)
        else {
            return Vec::new();
        };
        let session = self
            .session_by_id
            .get_mut(&session_id)
            .expect("session located above");
        let Some(client) = session.clients.get_client_by_id(client_id) else {
            return Vec::new();
        };
        let active_tab_id = client.get_active_tab_id();
        let previous_solve = session
            .compute_client_solve(client, active_tab_id)
            .map(|solve| solve.into_owned());
        let Some(client) = session.clients.get_client_mut_by_id(client_id) else {
            return Vec::new();
        };
        client.update_viewport_size(viewport_size);
        client.update_pane_area(pane_area);
        client.update_can_pan_panes(can_pan_panes);
        client.update_cell_size(cell_size);

        let mut emitted_events = Vec::new();
        self.reflow_tab_after_client_view_change(
            pty_backend.as_ref(),
            session_id,
            active_tab_id,
            client_id,
            previous_solve,
            &mut emitted_events,
        );
        self.reflow_floating_panes(pty_backend.as_ref(), session_id, &mut emitted_events);
        emitted_events
    }

    /// File the view `client_id` is leaving behind ([`SavedView`]), under the
    /// token that client's attach minted. The record stands for 24 hours
    /// from `detached_at`, and presenting the minted token within that time
    /// hands the view back once.
    ///
    /// `detached_at` is when the producer saw the connection end, supplied by
    /// the producer; the handler never reads the clock itself.
    ///
    /// Files nothing in three cases. A client that is still awaiting reconnect
    /// files nothing and keeps the hash that stands against its id, so only
    /// the attach that presents its token claims its record. A client no
    /// session holds files nothing and its minted hash is dropped, so the
    /// token it was handed takes back nothing. A client whose attach minted no
    /// token files nothing.
    ///
    /// Reads the client's record: call it before that record is removed by
    /// [`handle_client_detach`](Self::handle_client_detach),
    /// [`handle_returning_client_detach`](Self::handle_returning_client_detach),
    /// or an attach that takes the client over.
    pub(crate) fn save_client_view(&mut self, client_id: ClientId, detached_at: SystemTime) {
        if self.client_ids_awaiting_reconnect.contains(&client_id) {
            return;
        }
        let Some(session_id) = self
            .get_session_for_client(client_id)
            .map(|session| session.session_id)
        else {
            self.saved_view_store.forget_client_resume_token(client_id);
            return;
        };
        let Some(client) = self
            .session_by_id
            .get(&session_id)
            .and_then(|session| session.clients.get_client_by_id(client_id))
        else {
            self.saved_view_store.forget_client_resume_token(client_id);
            return;
        };
        self.saved_view_store.save_client_view(client, detached_at);
    }

    /// Take the proof that `client_id`'s viewer holds its attach answer: every
    /// subscriber that views `client_id` starts taking deliveries
    /// ([`EventBus::release_attach_answer_hold`](crate::runtime::bus::EventBus::release_attach_answer_hold)),
    /// the token its attach presented stops standing for it
    /// ([`SavedViewStore::release_presented_token`](crate::runtime::saved_view::SavedViewStore::release_presented_token)),
    /// and the arrival notice it owes the other clients
    /// ([`Client::get_unannounced_arrival`]) posts once, against the client
    /// records the session holds then, when [`build_presence_notice`] gives
    /// one. A client no session holds, and a client that owes no notice, post
    /// nothing.
    ///
    /// Example: remote `bob` attaches as client `2` and its viewer reads the
    /// answer; every other client gets `bob (2) joined remotely`.
    pub(crate) fn handle_attach_answer_received(&mut self, client_id: ClientId) {
        for frame_subscription in &self.subscriptions {
            if frame_subscription.client_id == client_id {
                self.event_bus
                    .release_attach_answer_hold(frame_subscription.subscriber_id);
            }
        }
        self.saved_view_store.release_presented_token(client_id);
        let Some(session) = self.get_session_for_client_mut(client_id) else {
            return;
        };
        let session_id = session.session_id;
        let Some(arrival_notice) = session
            .clients
            .get_client_mut_by_id(client_id)
            .and_then(Client::take_unannounced_arrival)
        else {
            return;
        };
        let presence_change = match arrival_notice {
            ArrivalNotice::Joined => PresenceChange::Joined,
            ArrivalNotice::Reconnected => PresenceChange::Reconnected,
        };
        let Some(session) = self.session_by_id.get(&session_id) else {
            return;
        };
        let Some(client) = session.clients.get_client_by_id(client_id) else {
            return;
        };
        let Some(arrival_text) = build_presence_notice(
            client,
            session.clients.list_attached_clients(),
            presence_change,
        ) else {
            return;
        };
        let replaced_text =
            presence_change
                .find_replaced_presence_change()
                .map(|replaced_presence_change| {
                    format_presence_notice(client, replaced_presence_change)
                });
        self.post_session_notification(
            session_id,
            NotificationSeverity::Info,
            &arrival_text,
            Some(NotificationSubject::Client(client_id)),
            replaced_text.as_deref(),
        );
    }

    /// Detach the client `client_id`, then reconcile the PTY sizes of the tab it
    /// was viewing and of the session's floating panes. The client's entry in
    /// every other client's peer list is marked gone
    /// ([`Session::mark_client_presence_changed`]): the next frame of every
    /// other client of the session leaves it out.
    ///
    /// Removing the client hands back its record, whose active tab names the
    /// tab whose viewer set shrank. The departing viewer is dropped from that
    /// tab's size, so if larger viewers remain the tab grows back: its
    /// live panes reflow to the new [`Session::get_tab_size`], one
    /// [`Event::PtyResized`] each. When it was the last viewer the tab has no
    /// tab size and keeps its sizes. The session's floating panes then reflow
    /// to their floating viewports ([`Session::compute_floating_pane_viewport`]):
    /// a floating pane grows when the departing client was the smallest that
    /// counted for it, and every floating pane keeps its size when no client
    /// is left.
    ///
    /// Every mouse button the client holds is released first
    /// (`release_client_mouse_buttons`). A detach for a client this runtime
    /// does not hold releases those buttons and changes nothing else.
    ///
    /// Every subscription registered as viewing this client is dropped with the
    /// record, closing the sending end of each one's queue. The session then
    /// posts the client's leave notice `PresenceChange::Left`, `bob (2) left`,
    /// to the clients still subscribed, when the session announced the
    /// client's arrival and `build_presence_notice` gives one.
    ///
    /// Runs for a connection whose `Leaving` request says that the client does
    /// not attach again, and for the [`Command::Detach`] /
    /// [`Command::DetachAll`] / [`Command::Quit`] execution arms. A connection
    /// that ends with no `Leaving`, for a client that does not attach again,
    /// detaches the same way through `detach_client`, with the leave notice
    /// `PresenceChange::Disconnected`: `bob (2) disconnected`. Target
    /// resolution happens at command resolution before this is reached. With
    /// `auto-close-session` on, a detach that leaves the session with no
    /// client requests a graceful quit. A client that may attach again goes
    /// through `handle_returning_client_detach`.
    ///
    /// A detach for a client that is still awaiting reconnect is dropped.
    /// `handle_drop_unclaimed_clients` removes that client from the set and
    /// detaches it when the grace window closes.
    pub fn handle_client_detach(&mut self, client_id: ClientId) -> Vec<Event> {
        self.detach_client(client_id, PresenceChange::Left)
    }

    /// Detach the client `client_id` as
    /// [`handle_client_detach`](Self::handle_client_detach) states, with
    /// `departure` as the client's leave notice: [`PresenceChange::Left`] or
    /// [`PresenceChange::Disconnected`].
    pub(crate) fn detach_client(
        &mut self,
        client_id: ClientId,
        departure: PresenceChange,
    ) -> Vec<Event> {
        if self.client_ids_awaiting_reconnect.contains(&client_id) {
            return Vec::new();
        }

        let Some((session_id, left_tab_id)) =
            self.remove_client_record(client_id, true, Some(departure))
        else {
            return Vec::new();
        };
        let emitted_events = self.reflow_left_tabs(&[(session_id, left_tab_id)]);
        self.end_session_with_no_client(session_id);
        emitted_events
    }

    /// Detach every client of `client_ids`, the attached clients of the session
    /// `session_id`, as [`handle_client_detach`](Self::handle_client_detach)
    /// detaches one. Every tab keeps its pane sizes: no client views one. The
    /// session's floating panes reflow once, after the last client is removed.
    pub(super) fn detach_every_client(
        &mut self,
        session_id: SessionId,
        client_ids: &[ClientId],
    ) -> Vec<Event> {
        let mut left_tabs = Vec::new();
        for client_id in client_ids {
            left_tabs.extend(self.remove_client_record(
                *client_id,
                true,
                Some(PresenceChange::Left),
            ));
        }
        let emitted_events = self.reflow_left_tabs(&left_tabs);
        self.end_session_with_no_client(session_id);
        emitted_events
    }

    /// Request a graceful quit when `auto-close-session` is on and the session
    /// `session_id` holds no client. Each pane's child is asked to stop and given
    /// the graceful window before it is killed; a stop request that cannot be
    /// delivered goes straight to the kill.
    fn end_session_with_no_client(&mut self, session_id: SessionId) {
        let has_no_client = self
            .session_by_id
            .get(&session_id)
            .is_some_and(|session| !session.clients.has_clients());
        if has_no_client && self.config.should_auto_close_session {
            self.request_graceful_quit();
        }
    }

    /// Reflow each tab of `left_tabs` that a client still views, then the
    /// floating panes of each session named there. Each entry is a tab that a
    /// removed client viewed, with its session; a repeated entry reflows once.
    ///
    /// Returns one [`Event::PtyResized`] per pane whose PTY size changed.
    fn reflow_left_tabs(&mut self, left_tabs: &[(SessionId, TabId)]) -> Vec<Event> {
        let pty_backend = Arc::clone(self.get_pty_backend());
        let mut emitted_events = Vec::new();
        let mut reflowed_tabs = HashSet::new();
        for (session_id, tab_id) in left_tabs {
            if reflowed_tabs.insert(*tab_id) {
                self.reflow_tab_if_viewed(
                    pty_backend.as_ref(),
                    *session_id,
                    *tab_id,
                    &mut emitted_events,
                );
            }
        }
        let mut reflowed_sessions = HashSet::new();
        for (session_id, _) in left_tabs {
            if reflowed_sessions.insert(*session_id) {
                self.reflow_floating_panes(pty_backend.as_ref(), *session_id, &mut emitted_events);
            }
        }
        emitted_events
    }

    /// Detach the client `client_id`, which may attach again with the resume
    /// token its attach minted: release every mouse button it holds, remove
    /// its record, reflow the tab it was viewing and the session's floating
    /// panes, and mark its entry in every other client's peer list gone, as
    /// [`handle_client_detach`](Self::handle_client_detach) does. The leave
    /// notice reads [`PresenceChange::Disconnected`]: `bob (2) disconnected`,
    /// and posts only when the session announced the client's arrival.
    /// Requests no quit: with `auto-close-session` on, a session this leaves
    /// with no client keeps running.
    ///
    /// Returns one [`Event::PtyResized`] per reflowed pane. A detach for a
    /// client that is still awaiting reconnect, or that no session holds, is
    /// dropped and returns no event.
    ///
    /// Example: a client on another machine whose link dropped is removed,
    /// and the session keeps running for that client to attach again.
    pub(crate) fn handle_returning_client_detach(&mut self, client_id: ClientId) -> Vec<Event> {
        if self.client_ids_awaiting_reconnect.contains(&client_id) {
            return Vec::new();
        }
        let left_tab =
            self.remove_client_record(client_id, true, Some(PresenceChange::Disconnected));
        self.reflow_left_tabs(left_tab.as_slice())
    }

    /// Set what the server may do on the machine of the terminal `client_id`
    /// runs in. A client with no consent record keeps no value and ignores
    /// the change.
    pub(crate) fn set_viewer_consent(
        &mut self,
        client_id: ClientId,
        viewer_consent: ViewerConsent,
    ) {
        let is_port_detection_eligible_before_change =
            self.is_client_eligible_for_port_detection(client_id);
        let previous_can_act_on_viewer = self
            .viewer_consent_by_client_id
            .get(&client_id)
            .map(|previous_consent| previous_consent.can_server_act_on_viewer);
        if let Some(consent_slot) = self.viewer_consent_by_client_id.get_mut(&client_id) {
            *consent_slot = viewer_consent;
        }
        if previous_can_act_on_viewer == Some(true) && !viewer_consent.can_server_act_on_viewer {
            self.close_viewer_socket_streams_for_client(client_id);
        }
        self.note_client_port_detection_eligibility_change(
            client_id,
            is_port_detection_eligible_before_change,
        );
    }

    /// Release every mouse button the client `client_id` holds
    /// ([`release_client_mouse_buttons`](Self::release_client_mouse_buttons)),
    /// drop the transfer ticket and grant filed for it, answer every viewer action
    /// request that waits for it
    /// ([`answer_departed_client_actions`](Self::answer_departed_client_actions)),
    /// then remove its record. Resizes no pane and requests no quit: the caller
    /// reflows the tab that the client viewed ([`Self::reflow_left_tabs`]).
    ///
    /// `is_listed_as_peer` is `true` for a client whose entry other clients'
    /// frames list: its entry is marked gone
    /// ([`Session::mark_client_presence_changed`]). It is `false` for a record
    /// restored after a restart that no viewer claimed, which no frame lists,
    /// and that marks nothing.
    ///
    /// `departure` is the change the client's leave notice reports,
    /// [`PresenceChange::Left`] or [`PresenceChange::Disconnected`], or
    /// `None` for a removal that posts no notice. A client that left,
    /// [`PresenceChange::Left`], ends every pane download offered to it with
    /// `ReceiverLeft` ([`end_departed_client_offers`](Self::end_departed_client_offers)).
    /// Any other removal keeps those offers, and each one that can wait for
    /// the client tells its `koshi download` `ReceiverAway`
    /// ([`note_departed_client_offers_away`](Self::note_departed_client_offers_away)).
    /// The client that takes back the client's view takes them, and they end
    /// once no view of the client stands or its grant ends
    /// ([`end_unreturned_client_offers`](Self::end_unreturned_client_offers)).
    /// The notice posts after the
    /// client's subscriptions are dropped, only for a client whose arrival the
    /// session announced ([`Client::get_unannounced_arrival`] is `None`), and
    /// only when [`build_presence_notice`] gives one for the client records
    /// the session still holds. The removed client gets none of it.
    ///
    /// The session that held the client and the tab the client viewed, once its
    /// record is removed.
    /// `None` for a client no session holds, which changes nothing but the
    /// release and the answers.
    fn remove_client_record(
        &mut self,
        client_id: ClientId,
        is_listed_as_peer: bool,
        departure: Option<PresenceChange>,
    ) -> Option<(SessionId, TabId)> {
        let is_port_detection_eligible_before_change =
            self.is_client_eligible_for_port_detection(client_id);
        self.release_client_mouse_buttons(client_id);
        self.answer_departed_client_actions(client_id);
        self.note_forward_start_client_departed(client_id);
        self.note_viewer_request_client_departed(client_id);
        if departure == Some(PresenceChange::Left) {
            self.end_departed_client_offers(client_id);
        } else {
            self.note_departed_client_offers_away(client_id, SystemTime::now());
        }
        self.remote_attachment_by_client_id.remove(&client_id);
        self.viewer_consent_by_client_id.remove(&client_id);
        self.last_typist_client_id_by_pane_id
            .retain(|_, typist_client_id| *typist_client_id != client_id);
        // A detach for a client no session holds is dropped.
        let session = self.get_session_for_client_mut(client_id)?;
        let session_id = session.session_id;
        let removed_client = session
            .detach_client(client_id)
            .expect("the session found for the client holds it");
        if is_listed_as_peer {
            session.mark_client_presence_changed(client_id);
        }
        let active_tab_id = removed_client.get_active_tab_id();
        self.unsubscribe_client(client_id);
        if is_port_detection_eligible_before_change {
            self.note_port_detection_eligible_client_lost();
        }

        let is_arrival_announced = removed_client.get_unannounced_arrival().is_none();
        let departure_notice =
            departure
                .filter(|_| is_arrival_announced)
                .and_then(|presence_change| {
                    let session = self.session_by_id.get(&session_id)?;
                    let departure_text = build_presence_notice(
                        &removed_client,
                        session.clients.list_attached_clients(),
                        presence_change,
                    )?;
                    let replaced_text = presence_change.find_replaced_presence_change().map(
                        |replaced_presence_change| {
                            format_presence_notice(&removed_client, replaced_presence_change)
                        },
                    );
                    Some((departure_text, replaced_text))
                });

        if let Some((departure_text, replaced_text)) = departure_notice {
            self.post_session_notification(
                session_id,
                NotificationSeverity::Info,
                &departure_text,
                Some(NotificationSubject::Client(client_id)),
                replaced_text.as_deref(),
            );
        }

        Some((session_id, active_tab_id))
    }

    /// Detach every client whose record came across an image swap and has not
    /// attached again by `unclaimed_client_deadline`.
    ///
    /// Each one's view is filed under the token its last attach minted, and
    /// under the token that attach presented while it still stands for the
    /// client, as [`save_client_view`](Self::save_client_view) files one with
    /// `unclaimed_client_deadline` as the detach time: either token takes the
    /// view back within 24 hours. A client carried with neither hash files
    /// nothing. Each one's record is then removed as
    /// [`handle_client_detach`](Self::handle_client_detach) removes one. After the
    /// last removal, each tab that they viewed and the session's floating panes
    /// reflow once. Each removal of a client whose arrival the session
    /// announced posts the leave notice [`PresenceChange::Disconnected`],
    /// `bob (2) disconnected`, against the client records the session holds
    /// then: a client of the set not yet removed still counts. No quit is
    /// requested: a session these removals leave with no client keeps running,
    /// with `auto-close-session` on or off. A client that attached again is no
    /// longer in the set: in the usual case no client is removed and no event
    /// is emitted. The removals of the host account's clients run first, then
    /// the others, each group in client-id order. Example: `host` and remote
    /// `bob` both did not come back, and nobody else is attached:
    /// `host (1) disconnected`, then `bob (2) disconnected`.
    ///
    /// `unclaimed_client_deadline` is when the grace window closed, supplied by the producer;
    /// the handler never reads the clock to decide anything.
    pub(crate) fn handle_drop_unclaimed_clients(
        &mut self,
        unclaimed_client_deadline: SystemTime,
    ) -> Vec<Event> {
        if self.client_ids_awaiting_reconnect.is_empty() {
            return Vec::new();
        }
        let mut unclaimed_client_ids: Vec<ClientId> =
            self.client_ids_awaiting_reconnect.iter().copied().collect();
        unclaimed_client_ids.sort_by_key(|client_id| {
            let is_host_account_client = self
                .get_session_for_client(*client_id)
                .and_then(|session| session.clients.get_client_by_id(*client_id))
                .is_some_and(|client| {
                    client.get_origin() == (ClientOrigin::Local { is_same_user: true })
                });
            (!is_host_account_client, *client_id)
        });
        tracing::info!(
            unclaimed_client_count = unclaimed_client_ids.len(),
            waited_ms = SystemTime::now()
                .duration_since(unclaimed_client_deadline)
                .unwrap_or_default()
                .as_millis(),
            "detaching the clients that did not attach again after the restart"
        );
        let mut left_tabs = Vec::new();
        for client_id in unclaimed_client_ids {
            self.client_ids_awaiting_reconnect.remove(&client_id);
            self.save_client_view(client_id, unclaimed_client_deadline);
            left_tabs.extend(self.remove_client_record(
                client_id,
                false,
                Some(PresenceChange::Disconnected),
            ));
        }
        self.reflow_left_tabs(&left_tabs)
    }

    /// Handle [`Command::ToggleLockMode`]: flip the target client between
    /// pass-through [`LockMode::Locked`] and [`LockMode::Normal`].
    ///
    /// A client already locked unlocks; a client in any other mode locks. The
    /// toggle always changes the mode, so it always emits.
    pub(super) fn handle_toggle_lock_mode(
        &mut self,
        command_id: CommandId,
        command_source: &CommandSource,
        command_args: &ToggleLockModeArgs,
    ) -> Result<CommandResult, Rejection> {
        self.set_lock_mode(
            command_id,
            command_source,
            command_args.client_id,
            |current_lock_mode| match current_lock_mode {
                LockMode::Locked => LockMode::Normal,
                _ => LockMode::Locked,
            },
        )
    }

    /// Handle [`Command::SetLockMode`]: set the target client to
    /// [`LockMode::Locked`] when `command_args.locked`, else [`LockMode::Normal`].
    ///
    /// Setting the mode the client already holds leaves the mode as it is:
    /// applied, zero events.
    pub(super) fn handle_set_lock_mode(
        &mut self,
        command_id: CommandId,
        command_source: &CommandSource,
        command_args: &LockModeArgs,
    ) -> Result<CommandResult, Rejection> {
        let requested_lock_mode = if command_args.is_locked {
            LockMode::Locked
        } else {
            LockMode::Normal
        };
        self.set_lock_mode(
            command_id,
            command_source,
            command_args.client_id,
            move |_| requested_lock_mode,
        )
    }

    /// Set the target client's [`LockMode`], emitting [`Event::InputModeChanged`]
    /// only when it changes. `resolve_lock_mode` maps the client's current mode to the
    /// next one. The toggle and the explicit set both run through here.
    ///
    /// Lock mode targets a client alone — the explicit `client` argument when
    /// set, else the acting client — no pane is resolved, so a client with no
    /// focused pane still locks. Nothing in the layout, focus, or any PTY
    /// changes.
    ///
    /// A command whose source is [`CommandSource::KeyBinding`] naming the
    /// target client came from that client's own connection: the client
    /// records `command_id` as its last settled lock command, also when the
    /// mode stays as it was. A command from any other source changes only the
    /// mode.
    fn set_lock_mode(
        &mut self,
        command_id: CommandId,
        command_source: &CommandSource,
        explicit_client_id: Option<ClientId>,
        resolve_lock_mode: impl FnOnce(LockMode) -> LockMode,
    ) -> Result<CommandResult, Rejection> {
        let (client_id, client) =
            self.resolve_acting_client_mut(command_source, explicit_client_id)?;

        if *command_source == CommandSource::from_key_binding(client_id) {
            client.set_last_settled_lock_command_id(command_id);
        }
        let current_lock_mode = client.get_lock_mode();
        let next_lock_mode = resolve_lock_mode(current_lock_mode);
        let mut transaction_scope = TransactionScope::new();
        if next_lock_mode != current_lock_mode {
            client.update_lock_mode(next_lock_mode);
            transaction_scope.emit(Event::InputModeChanged(InputModeChanged {
                client_id,
                lock_mode: next_lock_mode,
            }));
        }
        Ok(transaction_scope.commit(command_id, &mut self.event_bus, &self.recent_event_ring))
    }

    /// The target client's mutable record, for commands that act on one
    /// client alone (the lock and mouse-select commands). The client is the
    /// one [`Self::resolve_view_client`] picks — the explicit target when
    /// given, else the acting client — so the record mutated here is the same
    /// one [`Self::validate_command`] admitted the command against.
    fn resolve_acting_client_mut(
        &mut self,
        command_source: &CommandSource,
        explicit_client_id: Option<ClientId>,
    ) -> Result<(ClientId, &mut Client), Rejection> {
        let acting_session = Self::require_session(self.resolve_acting_session(command_source)?)?;
        let session_id = acting_session.session_id;
        let client_id =
            Self::resolve_view_client(explicit_client_id, command_source, acting_session)?;
        let session = self
            .session_by_id
            .get_mut(&session_id)
            .ok_or_else(|| Rejection::from_reason(RejectReason::TargetNotFound))?;
        let client = Self::require_client_mut(session, client_id)?;
        Ok((client_id, client))
    }

    /// Handle [`Command::ToggleMouseSelect`]: flip whether one client grabs
    /// the mouse for text selection and emit [`Event::MouseSelectChanged`]
    /// carrying the new value.
    ///
    /// The client is the one the source names
    /// ([`CommandSource::get_target_client_id`]), else the acting client
    /// ([`Self::resolve_view_client`]); no pane is resolved. With clients A
    /// and B attached, `koshi actions run core:mouse-select --client <B>`
    /// flips B's mode and leaves A's. It changes only how the client's mouse
    /// gestures route — koshi selection versus the program — never the layout,
    /// focus, or any PTY. The event is what carries the new value to the
    /// viewer, which routes its own mouse events against its own copy.
    pub(super) fn handle_toggle_mouse_select(
        &mut self,
        command_id: CommandId,
        command_source: &CommandSource,
    ) -> Result<CommandResult, Rejection> {
        let (client_id, client) =
            self.resolve_acting_client_mut(command_source, command_source.get_target_client_id())?;
        let is_mouse_selection_enabled = client.toggle_mouse_selection();
        let mut transaction_scope = TransactionScope::new();
        transaction_scope.emit(Event::MouseSelectChanged(MouseSelectChanged {
            client_id,
            is_enabled: is_mouse_selection_enabled,
        }));
        Ok(transaction_scope.commit(command_id, &mut self.event_bus, &self.recent_event_ring))
    }

    /// Handle [`Command::MoveFloatingPane`]: store `Moved(top_left_cell)` as
    /// the acting client's position of the floating pane
    /// ([`Self::resolve_move_floating_pane_target`]).
    ///
    /// A changed position emits one [`Event::FloatingPaneMoved`]. A client
    /// that already stores `Moved(top_left_cell)` changes nothing and emits
    /// nothing. The pane's size and every other client's view stay as they
    /// are.
    ///
    /// A command whose source is [`CommandSource::Mouse`] or
    /// [`CommandSource::KeyBinding`] naming the acting client came from that
    /// client's own connection: the client records `command_id` as its last
    /// applied floating pane move, also when the position stays as it was.
    pub(super) fn handle_move_floating_pane(
        &mut self,
        command_id: CommandId,
        command_source: &CommandSource,
        command_args: &MoveFloatingPaneArgs,
    ) -> Result<CommandResult, Rejection> {
        let acting_session = self.resolve_acting_session(command_source)?;
        let FloatingPaneViewTarget {
            session_id,
            client_id,
            floating_pane_id,
            ..
        } = self.resolve_move_floating_pane_target(command_args, command_source, acting_session)?;
        let session = self
            .session_by_id
            .get_mut(&session_id)
            .ok_or_else(|| Rejection::from_reason(RejectReason::TargetGone))?;
        let pane_ids =
            Self::require_floating_pane_by_id(session, floating_pane_id)?.list_pane_ids();
        let client = Self::require_client(session, client_id)?;
        let is_position_changed = Self::require_floating_pane_view(client, floating_pane_id)?
            .position
            != FloatingPanePosition::Moved(command_args.top_left_cell);
        let client = Self::require_client_mut(session, client_id)?;
        if *command_source == CommandSource::from_mouse(client_id)
            || *command_source == CommandSource::from_key_binding(client_id)
        {
            client.set_last_applied_floating_pane_move_command_id(command_id);
        }
        if !is_position_changed {
            return Ok(self.commit_events(command_id, Vec::new()));
        }
        let _ = client.set_floating_pane_position(floating_pane_id, command_args.top_left_cell);
        Ok(self.commit_events(
            command_id,
            vec![Event::FloatingPaneMoved(FloatingPaneMoved {
                client_id,
                pane_ids,
                top_left_cell: command_args.top_left_cell,
            })],
        ))
    }

    /// Handle [`Command::SetFloatingPanePinned`] and [`Command::ToggleFloatingPanePinned`]:
    /// pin or unpin the floating pane that holds `pane_id` in the acting
    /// client's view, as `pin_change` asks ([`Self::resolve_pane_pin_target`]).
    ///
    /// A pin stores `Pinned` at the cell where the client draws the floating
    /// pane, or would draw it, and an unpin stores `Moved` at the pinned cell.
    /// Either change emits one [`Event::FloatingPanePinChanged`] that names
    /// every pane of the floating pane. A view that already has the asked
    /// state changes nothing and emits nothing. Every other client's
    /// view stays as it is.
    pub(super) fn handle_pane_pin_change(
        &mut self,
        command_id: CommandId,
        command_source: &CommandSource,
        pane_id: Option<PaneId>,
        pin_change: ViewFlagChange,
    ) -> Result<CommandResult, Rejection> {
        let acting_session = self.resolve_acting_session(command_source)?;
        let Some((
            FloatingPaneViewTarget {
                session_id,
                client_id,
                floating_pane_id,
                ..
            },
            pane_pin_change,
        )) = self.resolve_pane_pin_target(pane_id, pin_change, command_source, acting_session)?
        else {
            return Ok(self.commit_events(command_id, Vec::new()));
        };
        let session = self
            .session_by_id
            .get_mut(&session_id)
            .ok_or_else(|| Rejection::from_reason(RejectReason::TargetGone))?;
        let pane_ids =
            Self::require_floating_pane_by_id(session, floating_pane_id)?.list_pane_ids();
        let client = Self::require_client_mut(session, client_id)?;
        let is_pinned = match pane_pin_change {
            PanePinChange::Pin(top_left_cell) => {
                client.pin_floating_pane(floating_pane_id, top_left_cell);
                true
            }
            PanePinChange::Unpin => {
                client.unpin_floating_pane(floating_pane_id);
                false
            }
        };
        Ok(self.commit_events(
            command_id,
            vec![Event::FloatingPanePinChanged(FloatingPanePinChanged {
                client_id,
                pane_ids,
                is_pinned,
            })],
        ))
    }

    /// Handle [`Command::SetFloatingPaneMinimized`] and
    /// [`Command::ToggleFloatingPaneMinimized`]: minimize or restore the floating
    /// pane that holds `pane_id` in the acting client's view, as
    /// `minimize_change` asks ([`Self::resolve_pane_minimize_target`]).
    ///
    /// A minimize stops the client drawing the floating pane
    /// ([`Client::minimize_floating_pane`]); a focus on it moves to the newest
    /// floating pane the client still shows, else to its active tab's focused
    /// pane. A restore shows the floating pane above the client's other
    /// floating panes and focuses it ([`Client::focus_floating_pane`]). Either
    /// change emits one [`Event::FloatingPaneMinimizedChanged`] that names
    /// every pane of the floating pane, then one [`Event::PaneFocused`] when
    /// the client's input moved to a pane, then one [`Event::PtyResized`] per
    /// pane whose PTY size the client's change moved
    /// ([`Self::reflow_floating_panes`]). A view that already has the asked
    /// state changes nothing and emits nothing. Every other client's view
    /// stays as it is.
    pub(super) fn handle_pane_minimize_change(
        &mut self,
        command_id: CommandId,
        command_source: &CommandSource,
        pane_id: Option<PaneId>,
        minimize_change: ViewFlagChange,
    ) -> Result<CommandResult, Rejection> {
        let acting_session = self.resolve_acting_session(command_source)?;
        let Some((
            FloatingPaneViewTarget {
                session_id,
                client_id,
                floating_pane_id,
                ..
            },
            is_minimized,
        )) = self.resolve_pane_minimize_target(
            pane_id,
            minimize_change,
            command_source,
            acting_session,
        )?
        else {
            return Ok(self.commit_events(command_id, Vec::new()));
        };
        let session = self
            .session_by_id
            .get_mut(&session_id)
            .ok_or_else(|| Rejection::from_reason(RejectReason::TargetGone))?;
        let mut emitted_events: Vec<Event> = build_floating_pane_minimized_changed_events(
            client_id,
            &session.floating_set,
            &[floating_pane_id],
            is_minimized,
        )
        .collect();
        let client = Self::require_client_mut(session, client_id)?;
        let previous_focused_pane_id = client.get_active_focused_pane_id();
        if is_minimized {
            let _ = client.minimize_floating_pane(floating_pane_id);
        } else {
            let _ = client.focus_floating_pane(floating_pane_id);
        }
        emitted_events.extend(build_pane_focused_event(client, previous_focused_pane_id));
        Ok(self.commit_events(command_id, emitted_events))
    }

    /// Handle [`Command::SetAllFloatingPanesMinimized`] and
    /// [`Command::ToggleAllFloatingPanesMinimized`]: minimize every floating
    /// pane the acting client shows, oldest shown first, or restore every
    /// floating pane it minimized, in the order the floating panes were
    /// created.
    /// `minimize_change` asks for the minimize with `Set(true)`, the restore
    /// with `Set(false)`, and with `Toggle` the restore while the client shows
    /// no floating pane, else the minimize.
    ///
    /// The acting client is the target client the command source names
    /// ([`CommandSource::get_target_client_id`]), else the issuer while it is
    /// attached, else, for a CLI source, the session's sole attached client
    /// ([`Self::resolve_view_client`]). After a minimize, the client's input
    /// returns to its active tab's focused pane
    /// ([`Client::minimize_shown_floating_panes`]). After a restore, each
    /// floating pane is shown and focused in turn
    /// ([`Client::focus_floating_pane`]), so the last floating pane restored
    /// is drawn on top and focused: floats `a`, `b`, `c` created in that
    /// order, with `a` and `c` minimized and `b` shown, restore `a`, then `c`,
    /// giving `[b, a, c]` with `c` focused.
    ///
    /// A restore by a client that cannot draw floating panes
    /// ([`Session::can_client_draw_floating_panes`]) is
    /// [`RejectReason::InvalidState`] `no floating pane can be drawn on this
    /// client`, changing nothing.
    ///
    /// A change emits one [`Event::FloatingPaneMinimizedChanged`] per changed
    /// floating pane, in that order, then one [`Event::PaneFocused`] when the
    /// client's input moved to a pane, then one [`Event::PtyResized`] per pane
    /// whose PTY size the client's change moved
    /// ([`Self::reflow_floating_panes`]). With no floating pane to change,
    /// nothing changes and nothing is emitted.
    /// Every other client's view stays as it is.
    pub(super) fn handle_all_floating_panes_minimize_change(
        &mut self,
        command_id: CommandId,
        command_source: &CommandSource,
        minimize_change: ViewFlagChange,
    ) -> Result<CommandResult, Rejection> {
        let acting_session = Self::require_session(self.resolve_acting_session(command_source)?)?;
        let session_id = acting_session.session_id;
        let client_id = Self::resolve_view_client(
            command_source.get_target_client_id(),
            command_source,
            acting_session,
        )?;
        let session = self
            .session_by_id
            .get_mut(&session_id)
            .ok_or_else(|| Rejection::from_reason(RejectReason::TargetGone))?;
        let client = Self::require_client(session, client_id)?;
        let is_minimized =
            minimize_change.is_flag_on_after(client.list_shown_floating_pane_ids().is_empty());
        let changing_floating_pane_ids: Vec<FloatingPaneId> = if is_minimized {
            client.list_shown_floating_pane_ids().to_vec()
        } else {
            session
                .floating_set
                .list_floating_panes()
                .iter()
                .map(FloatingPane::get_floating_pane_id)
                .filter(|&floating_pane_id| !client.is_floating_pane_shown(floating_pane_id))
                .collect()
        };
        if changing_floating_pane_ids.is_empty() {
            return Ok(self.commit_events(command_id, Vec::new()));
        }
        if !is_minimized {
            Self::require_client_drawing_floating_panes(
                session,
                client,
                "no floating pane can be drawn on this client",
            )?;
        }
        let mut emitted_events: Vec<Event> = build_floating_pane_minimized_changed_events(
            client_id,
            &session.floating_set,
            &changing_floating_pane_ids,
            is_minimized,
        )
        .collect();
        let client = Self::require_client_mut(session, client_id)?;
        let previous_focused_pane_id = client.get_active_focused_pane_id();
        if is_minimized {
            let _ = client.minimize_shown_floating_panes();
        } else {
            for &floating_pane_id in &changing_floating_pane_ids {
                let _ = client.focus_floating_pane(floating_pane_id);
            }
        }
        emitted_events.extend(build_pane_focused_event(client, previous_focused_pane_id));
        Ok(self.commit_events(command_id, emitted_events))
    }
}
