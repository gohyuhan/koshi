//! Target resolution and admission checks for [`Server`] command dispatch.
//!
//! Every command names — or implies — the session, client, tab, or pane it acts
//! on. The methods here turn that into a concrete, validated target, or a
//! [`Rejection`] saying why it cannot: no such pane, several clients with none
//! named, a session shutting down. [`Server::validate_command`] runs them as
//! the last gate before a handler mutates state, so a handler always receives a target it
//! can trust.

use super::*;

use std::borrow::Cow;
use std::collections::HashSet;

use koshi_core::event::{
    format_member_not_in_session_help, SessionMemberId, SEVERAL_CLIENTS_ATTACHED_HELP,
};
use koshi_session::session::state::Tab;

impl Server {
    /// Check a command against live state before it reaches a handler. Runs the
    /// universal checks in fixed precedence: command source admission, session
    /// resolution, session admission, the in-session issuing pane's liveness,
    /// then target resolution. Returns the first failure, or `Ok(())` when the
    /// command is well-formed against current state.
    ///
    /// [`Server::dispatch_reporting_moved_cells`] is the only caller and runs this
    /// before any handler, so every command crosses this gate.
    pub(super) fn validate_command(&self, envelope: &CommandEnvelope) -> Result<(), Rejection> {
        // 1. Source admission: a command source may submit only the commands
        //    `is_command_allowed_from_source` lists for it.
        if !Self::is_command_allowed_from_source(&envelope.command, &envelope.command_source) {
            let refusal_help = match envelope.command_source {
                CommandSource::ExternalCli { .. } | CommandSource::InSessionCli { .. } => {
                    "command cannot be issued from the CLI"
                }
                CommandSource::KeyBinding { .. } | CommandSource::Mouse { .. } => {
                    "command cannot be issued from a key or the mouse"
                }
            };
            return Err(Rejection::from_reason_and_help(
                RejectReason::Unauthorized,
                refusal_help,
            ));
        }

        // 2. The session this command acts in (and, for a keybinding or mouse
        //    command source, the client's liveness — the session is located by it).
        let session = self.resolve_acting_session(&envelope.command_source)?;

        // 3. Session admission: a winding-down session takes no mutations.
        if let Some(session) = session {
            if Self::is_winding_down(session) {
                return Err(Rejection::from_reason_and_help(
                    RejectReason::InvalidState,
                    "session is stopping",
                ));
            }
        }

        // 4. The pane an in-session CLI command was issued from must still be
        //    alive. A pane- or session-scoped command stays valid when the
        //    client that spawned the pane is gone — the pane outlives it.
        if let CommandSource::InSessionCli { pane_id, .. } = &envelope.command_source {
            Self::require_live_source_pane(Self::require_session(session)?, *pane_id)?;
        }

        // 5. Target resolution: the pane/tab/session/client the command names
        //    must resolve.
        self.resolve_target(&envelope.command, &envelope.command_source, session)
    }

    /// `command_source` naming the client its command acts for. An in-session
    /// CLI acts for the last attached client that typed in its pane
    /// (`last_typist_client_id_by_pane_id`), else for the client the CLI sent:
    /// the one that opened the pane. Every other source stays as it is.
    ///
    /// Example: alice opened pane `5`, and bob typed `koshi next-tab` in it.
    /// The command switches bob's tab. Once bob left the session, a program in
    /// pane `5` acts for alice.
    pub(super) fn resolve_command_source(
        &self,
        mut command_source: CommandSource,
    ) -> CommandSource {
        if let CommandSource::InSessionCli {
            client_id, pane_id, ..
        } = &mut command_source
        {
            if let Some(last_typist_client_id) = self.last_typist_client_id_by_pane_id.get(pane_id)
            {
                *client_id = Some(*last_typist_client_id);
            }
        }
        command_source
    }

    /// The client a client-scoped command acts on.
    ///
    /// The command source's own client wins while it is attached to `session`.
    /// A keybinding or mouse source whose client is not attached to `session`
    /// is [`RejectReason::TargetNotFound`] `the issuing client is not attached
    /// to the session`. For an in-session CLI whose client is gone — or was
    /// never named, which a pane spawned with no designated client sends — and
    /// for an external CLI, the session's sole attached client stands in.
    /// Several attached clients give [`RejectReason::TargetAmbiguous`]. No
    /// attached client gives [`RejectReason::NoClientAttached`] with no help.
    ///
    /// On a session whose sole client is `A`, a `koshi lock` issued from a pane
    /// whose own client has since detached resolves to `A`. Attach a second
    /// client and the same command is `TargetAmbiguous`. A keybinding of a
    /// client attached to session `S1` resolved against session `S2` is
    /// `TargetNotFound`, whatever clients `S2` holds.
    pub(super) fn resolve_acting_client(
        command_source: &CommandSource,
        session: &Session,
    ) -> Result<ClientId, Rejection> {
        if let Some(client_id) = command_source.get_client_id() {
            if session.clients.get_client_by_id(client_id).is_some() {
                return Ok(client_id);
            }
            if matches!(
                command_source,
                CommandSource::KeyBinding { .. } | CommandSource::Mouse { .. }
            ) {
                return Err(Rejection::from_reason_and_help(
                    RejectReason::TargetNotFound,
                    "the issuing client is not attached to the session",
                ));
            }
        }
        let mut attached_clients = session.clients.list_attached_clients();
        match (attached_clients.next(), attached_clients.next()) {
            (Some(sole_client), None) => Ok(sole_client.get_client_id()),
            (Some(_), Some(_)) => Err(Rejection::from_reason_and_help(
                RejectReason::TargetAmbiguous,
                SEVERAL_CLIENTS_ATTACHED_HELP,
            )),
            (None, _) => Err(Rejection::from_reason(RejectReason::NoClientAttached)),
        }
    }

    /// Whether `command` may arrive from `command_source`.
    ///
    /// A CLI source may send only the commands this function lists.
    /// [`Command::KillSession`] arrives from an external CLI alone.
    /// [`Command::Visual`] and [`Command::ToggleFloatingPaneMinimized`] are refused
    /// from every CLI source before any state is read. A keybinding or mouse
    /// source may send every command but [`Command::KillSession`].
    pub(super) fn is_command_allowed_from_source(
        command: &Command,
        command_source: &CommandSource,
    ) -> bool {
        let is_cli_command_allowed = matches!(
            command,
            Command::NewPane(_)
                | Command::ClosePane(_)
                | Command::CloseFloatingPane(_)
                | Command::ResizePane(_)
                | Command::MovePane(_)
                | Command::PlacePane(_)
                | Command::TogglePaneFloating
                | Command::DockFloatingPane(_)
                | Command::ScrollPane(_)
                | Command::MoveFloatingPane(_)
                | Command::SetFloatingPanePinned(_)
                | Command::ToggleFloatingPanePinned(_)
                | Command::SetFloatingPaneMinimized(_)
                | Command::SetAllFloatingPanesMinimized(_)
                | Command::ToggleAllFloatingPanesMinimized
                | Command::TogglePaneFullscreen(_)
                | Command::ToggleMouseSelect
                | Command::WriteToPane(_)
                | Command::NewTab(_)
                | Command::CloseTab(_)
                | Command::MoveTab(_)
                | Command::FocusTab(_)
                | Command::FocusPane(_)
                | Command::SetLockMode(_)
                | Command::ToggleLockMode(_)
                | Command::Quit(_)
                | Command::Detach(_)
                | Command::DetachAll
                | Command::SwitchSession(_)
        );
        match command_source {
            CommandSource::InSessionCli { .. } => is_cli_command_allowed,
            CommandSource::ExternalCli { .. } => {
                is_cli_command_allowed || matches!(command, Command::KillSession)
            }
            CommandSource::KeyBinding { .. } | CommandSource::Mouse { .. } => {
                !matches!(command, Command::KillSession)
            }
        }
    }

    /// Confirm the pane an in-session CLI command was issued from is still a
    /// valid command source: registered in `session`. A pane absent from the
    /// registry rejects with [`RejectReason::TargetGone`] `source pane no
    /// longer exists`.
    pub(super) fn require_live_source_pane(
        session: &Session,
        pane_id: PaneId,
    ) -> Result<(), Rejection> {
        if session.panes.get_pane_record_by_id(pane_id).is_some() {
            Ok(())
        } else {
            Err(Rejection::from_reason_and_help(
                RejectReason::TargetGone,
                "source pane no longer exists",
            ))
        }
    }

    /// Resolve the session a command acts in from its command source.
    ///
    /// An in-session CLI's own `session_id` is authoritative — the session is
    /// looked up by it; whether its client must still be attached depends on
    /// the command's scope class, checked in [`Self::validate_command`], not here. A
    /// keybinding/mouse names only a client and is located by it — a client
    /// with no session is [`RejectReason::SourceClientStale`]. An external
    /// CLI naming a session must match one. A missing
    /// session is [`RejectReason::TargetNotFound`]. An external CLI naming no
    /// session resolves to `None`.
    pub(super) fn resolve_acting_session(
        &self,
        command_source: &CommandSource,
    ) -> Result<Option<&Session>, Rejection> {
        match command_source {
            CommandSource::InSessionCli { session_id, .. }
            | CommandSource::ExternalCli {
                session_id: Some(session_id),
                ..
            } => self
                .list_sessions()
                .get(session_id)
                .map(Some)
                .ok_or_else(|| Rejection::from_reason(RejectReason::TargetNotFound)),
            CommandSource::KeyBinding { client_id } | CommandSource::Mouse { client_id } => self
                .get_session_for_client(*client_id)
                .map(Some)
                .ok_or_else(|| Rejection::from_reason(RejectReason::SourceClientStale)),
            CommandSource::ExternalCli {
                session_id: None, ..
            } => Ok(None),
        }
    }

    /// Resolve the pane, tab, or session context a command needs, each at its
    /// correct scope. Pane-addressed commands go through
    /// [`Self::resolve_pane_target`] — the same resolver their handlers use, so
    /// validation and application cannot disagree about the pane: an explicit
    /// `--pane` is global, a focused-pane default is the client's active tab
    /// ([`Self::require_pane_in_active_tab`]), and an in-session-CLI default is
    /// the issuing pane within the acting session
    /// ([`Self::require_live_source_pane`]). Tab targets are the acting
    /// session's tabs; session-level commands need a resolved session. The
    /// match is exhaustive so a new `Command` variant must declare its scope.
    pub(super) fn resolve_target(
        &self,
        command: &Command,
        command_source: &CommandSource,
        session: Option<&Session>,
    ) -> Result<(), Rejection> {
        match command {
            Command::FocusPane(command_args) => {
                Self::resolve_focus_target(command_args, command_source, session).map(drop)
            }
            Command::ClosePane(command_args) => self
                .resolve_pane_target(
                    command_args.pane_id,
                    command_source.get_target_client_id(),
                    command_source,
                    session,
                )
                .map(drop),
            Command::CloseFloatingPane(command_args) => self
                .resolve_close_floating_pane_target(command_args, command_source, session)
                .map(drop),
            Command::ResizePane(command_args) => {
                let pane_target = self.resolve_pane_target(
                    command_args.pane_id,
                    command_source.get_target_client_id(),
                    command_source,
                    session,
                )?;
                if command_args.resize_amount_cells == 0 {
                    return Err(Rejection::from_reason_and_help(
                        RejectReason::InvalidState,
                        "resize size must be non-zero",
                    ));
                }
                // A resize changes every client's layout alike and drops the
                // zoom of the client it names, which must still be attached.
                // At a floating pane's edge, the handler resolves the floating
                // pane's own resize ([`Self::resolve_floating_pane_resize`]).
                match command_source.get_target_client_id() {
                    Some(target_client_id) => Self::resolve_view_client(
                        Some(target_client_id),
                        command_source,
                        self.session_by_id
                            .get(&pane_target.session_id)
                            .ok_or_else(|| Rejection::from_reason(RejectReason::TargetGone))?,
                    )
                    .map(drop),
                    None => Ok(()),
                }
            }
            Command::MovePane(command_args) => self
                .resolve_move_pane_target(command_args, command_source, session)
                .map(drop),
            Command::PlacePane(command_args) => match &command_args.placement_target {
                PanePlacementTarget::Tiled(tiled_placement_target) => self
                    .resolve_tiled_placement_target(
                        command_args,
                        tiled_placement_target,
                        command_source,
                        session,
                    )
                    .map(drop),
                PanePlacementTarget::TabSide {
                    tab_reference,
                    direction,
                } => self
                    .resolve_tab_side(tab_reference.as_ref(), *direction, command_source, session)
                    .and_then(|tiled_placement_target| {
                        self.resolve_tiled_placement_target(
                            command_args,
                            &tiled_placement_target,
                            command_source,
                            session,
                        )
                    })
                    .map(drop),
                PanePlacementTarget::Floating { .. } => self
                    .resolve_undock_pane_target(command_args, command_source, session)
                    .map(drop),
            },
            // A toggle checks its pane here. Its handler checks the undock or
            // the dock it runs as a `PlacePane` does.
            Command::TogglePaneFloating => self
                .resolve_pane_target(
                    None,
                    command_source.get_target_client_id(),
                    command_source,
                    session,
                )
                .map(drop),
            // A dock of a whole floating pane checks its pane here. Its
            // handler checks the destination as a dock does.
            Command::DockFloatingPane(command_args) => {
                let pane_target = self.resolve_pane_target(
                    command_args.pane_id,
                    command_source.get_target_client_id(),
                    command_source,
                    session,
                )?;
                Self::require_floating_pane_id(&pane_target).map(drop)
            }
            Command::ScrollPane(command_args) => self
                .resolve_scroll_pane_target(command_args, command_source, session)
                .map(drop),
            Command::MoveFloatingPane(command_args) => self
                .resolve_move_floating_pane_target(command_args, command_source, session)
                .map(drop),
            Command::SetFloatingPanePinned(command_args) => self
                .resolve_pane_pin_target(
                    command_args.pane_id,
                    ViewFlagChange::Set(command_args.is_pinned),
                    command_source,
                    session,
                )
                .map(drop),
            Command::ToggleFloatingPanePinned(command_args) => self
                .resolve_pane_pin_target(
                    command_args.pane_id,
                    ViewFlagChange::Toggle,
                    command_source,
                    session,
                )
                .map(drop),
            Command::SetFloatingPaneMinimized(command_args) => self
                .resolve_pane_minimize_target(
                    command_args.pane_id,
                    ViewFlagChange::Set(command_args.is_minimized),
                    command_source,
                    session,
                )
                .map(drop),
            Command::ToggleFloatingPaneMinimized(command_args) => self
                .resolve_pane_minimize_target(
                    command_args.pane_id,
                    ViewFlagChange::Toggle,
                    command_source,
                    session,
                )
                .map(drop),
            Command::SetAllFloatingPanesMinimized(_) | Command::ToggleAllFloatingPanesMinimized => {
                Self::resolve_view_client(
                    command_source.get_target_client_id(),
                    command_source,
                    Self::require_session(session)?,
                )
                .map(drop)
            }
            Command::WriteToPane(command_args) => self
                .resolve_pane_target(
                    command_args.pane_id,
                    command_source.get_target_client_id(),
                    command_source,
                    session,
                )
                .map(drop),
            Command::NewPane(command_args) => match &command_args.placement {
                NewPanePlacement::Split {
                    source_pane_id,
                    tab_reference,
                    ..
                }
                | NewPanePlacement::Stacked {
                    source_pane_id,
                    tab_reference,
                } => self
                    .resolve_new_pane_source(
                        *source_pane_id,
                        tab_reference.as_ref(),
                        command_args.client_id,
                        command_source,
                        session,
                    )
                    .map(drop),
                NewPanePlacement::Floating {
                    size,
                    top_left_cell,
                    is_pinned,
                } => self
                    .resolve_new_floating_pane_target(
                        command_args.client_id,
                        *size,
                        *top_left_cell,
                        *is_pinned,
                        command_source,
                        session,
                    )
                    .map(drop),
            },
            // Lock mode targets a client alone: the explicit `client` argument
            // when set, else the acting client — no pane or tab to resolve.
            Command::SetLockMode(command_args) => Self::resolve_view_client(
                command_args.client_id,
                command_source,
                Self::require_session(session)?,
            )
            .map(drop),
            Command::ToggleLockMode(command_args) => Self::resolve_view_client(
                command_args.client_id,
                command_source,
                Self::require_session(session)?,
            )
            .map(drop),
            // Mouse select flips one client's own mode: the client the source
            // names, else the acting client.
            Command::ToggleMouseSelect => Self::resolve_view_client(
                command_source.get_target_client_id(),
                command_source,
                Self::require_session(session)?,
            )
            .map(drop),
            // A highlight command acts on the pane it names, never on the
            // focused pane, and its handler confirms that pane still exists.
            // The client checked is the issuing client alone.
            Command::Visual(
                VisualCommand::SetSelection(_)
                | VisualCommand::ClearSelection(_)
                | VisualCommand::Copy(_),
            ) => Self::resolve_issuing_client_id(command_source).map(drop),
            // A zoom flips one client's own view of the pane that client is
            // looking at. The pane and the client resolve together through one
            // helper the handler shares.
            Command::TogglePaneFullscreen(command_args) => self
                .resolve_fullscreen_target(command_args.pane_id, command_source, session)
                .map(drop),
            Command::CloseTab(command_args) => self
                .resolve_tab_or_active(command_args.tab_reference.as_ref(), command_source, session)
                .map(drop),
            Command::MoveTab(command_args) => {
                self.resolve_tab_or_active(
                    command_args.tab_reference.as_ref(),
                    command_source,
                    session,
                )?;
                Self::require_tab_index(
                    Self::require_session(session)?,
                    command_args.target_tab_index,
                )
            }
            Command::FocusTab(command_args) => {
                Self::resolve_focus_tab_target(command_args, command_source, session).map(drop)
            }
            Command::NewTab(command_args) => {
                Self::resolve_new_tab_target(command_args, command_source, session).map(drop)
            }
            // Detach acts on one attached client, which
            // `resolve_target_client` resolves.
            Command::Detach(command_args) => self
                .resolve_target_client(
                    command_args.client_id,
                    command_source,
                    Self::require_session(session)?,
                )
                .map(drop),
            // The switch names one client the same way a detach does, and the
            // handler resolves it again through the same helper.
            Command::SwitchSession(command_args) => self
                .resolve_target_client(
                    command_args.client_id,
                    command_source,
                    Self::require_session(session)?,
                )
                .map(drop),
            // A quit removes one client, resolved as a detach resolves it.
            Command::Quit(command_args) => self
                .resolve_target_client(
                    command_args.client_id,
                    command_source,
                    Self::require_session(session)?,
                )
                .map(drop),
            // A detach of every client is refused while one of them is
            // reconnecting, and then detaches no client.
            Command::DetachAll => Self::require_session(session)?
                .clients
                .list_attached_clients()
                .try_for_each(|client| {
                    self.require_client_not_awaiting_reconnect(client.get_client_id())
                }),
            Command::KillSession => Ok(()),
        }
    }

    /// Resolve a move target and the client view used to choose its neighbor:
    /// a tiled pane in that client's active tab
    /// ([`Self::require_pane_in_active_tab`]), or a pane inside a floating
    /// pane that client shows ([`Self::require_floating_pane_shown`]).
    pub(super) fn resolve_move_pane_target(
        &self,
        command_args: &MovePaneArgs,
        command_source: &CommandSource,
        session: Option<&Session>,
    ) -> Result<ClientViewPaneTarget, Rejection> {
        let session = Self::require_session(session)?;
        let client_id = Self::resolve_view_client(None, command_source, session)?;
        let pane_target = self.resolve_pane_target(
            command_args.pane_id,
            command_source.get_target_client_id(),
            command_source,
            Some(session),
        )?;
        match pane_target.layout_area_id {
            LayoutAreaId::Tab(tab_id) => {
                Self::require_pane_in_active_tab(session, client_id, pane_target.pane_id)?;
                Ok(ClientViewPaneTarget::Tiled(ClientPaneTarget {
                    session_id: pane_target.session_id,
                    client_id,
                    tab_id,
                    pane_id: pane_target.pane_id,
                }))
            }
            LayoutAreaId::FloatingPane(floating_pane_id) => {
                Self::require_floating_pane_shown(session, client_id, pane_target.pane_id)?;
                Ok(ClientViewPaneTarget::Floating(FloatingPaneViewTarget {
                    session_id: pane_target.session_id,
                    client_id,
                    floating_pane_id,
                    pane_id: pane_target.pane_id,
                }))
            }
        }
    }

    /// Resolve a [`Command::CloseFloatingPane`]: the floating pane that holds
    /// the pane [`Self::resolve_pane_target`] gives for `command_args.pane_id`.
    /// Shared by validation and [`Self::handle_close_floating_pane`].
    ///
    /// A tiled pane is [`RejectReason::InvalidState`] `<pane-id> is not in a
    /// floating pane`, changing nothing.
    pub(super) fn resolve_close_floating_pane_target(
        &self,
        command_args: &CloseFloatingPaneArgs,
        command_source: &CommandSource,
        session: Option<&Session>,
    ) -> Result<CloseFloatingPaneTarget, Rejection> {
        let pane_target = self.resolve_pane_target(
            command_args.pane_id,
            command_source.get_target_client_id(),
            command_source,
            session,
        )?;
        Ok(CloseFloatingPaneTarget {
            session_id: pane_target.session_id,
            floating_pane_id: Self::require_floating_pane_id(&pane_target)?,
        })
    }

    /// The floating pane that holds `pane_target`'s pane, for a command that
    /// acts on a whole floating pane. A pane of a tab is
    /// [`RejectReason::InvalidState`] `<pane-id> is not in a floating pane`.
    pub(super) fn require_floating_pane_id(
        pane_target: &PaneTarget,
    ) -> Result<FloatingPaneId, Rejection> {
        match pane_target.layout_area_id {
            LayoutAreaId::FloatingPane(floating_pane_id) => Ok(floating_pane_id),
            LayoutAreaId::Tab(_) => Err(Rejection::from_reason_and_help(
                RejectReason::InvalidState,
                &format!("{} is not in a floating pane", pane_target.pane_id),
            )),
        }
    }

    /// Resolve a [`Command::DockFloatingPane`]: the floating pane that holds
    /// the pane [`Self::resolve_pane_target`] gives for `command_args.pane_id`
    /// ([`Self::require_floating_pane_id`]), the acting client
    /// ([`Self::resolve_view_client`]), and where the floating pane's tree
    /// goes. [`Self::handle_dock_floating_pane`] calls it.
    ///
    /// With no `placement_target`, the tree goes beside the span nearest the
    /// center of the rect the acting client draws the floating pane in
    /// ([`find_nearest_floating_pane_dock_target`]), else to the right edge of
    /// that client's active tab. The destination is checked as a dock's
    /// ([`Self::resolve_placement_destination`]).
    ///
    /// Each refusal changes nothing: a tiled pane is
    /// [`Self::require_floating_pane_id`]'s, and a swap, a stack onto a
    /// floating pane and a bad destination are
    /// [`Self::resolve_placement_destination`]'s.
    pub(super) fn resolve_dock_floating_pane_target(
        &self,
        command_args: &DockFloatingPaneArgs,
        command_source: &CommandSource,
        session: Option<&Session>,
    ) -> Result<DockFloatingPaneTarget, Rejection> {
        let pane_target = self.resolve_pane_target(
            command_args.pane_id,
            command_source.get_target_client_id(),
            command_source,
            session,
        )?;
        let floating_pane_id = Self::require_floating_pane_id(&pane_target)?;
        let owner_session = self
            .session_by_id
            .get(&pane_target.session_id)
            .ok_or_else(|| Rejection::from_reason(RejectReason::TargetGone))?;
        let tiled_placement_target = match &command_args.dock_destination {
            DockDestination::Tiled(tiled_placement_target) => tiled_placement_target.clone(),
            DockDestination::TabSide {
                tab_reference,
                direction,
            } => {
                self.resolve_tab_side(tab_reference.as_ref(), *direction, command_source, session)?
            }
            DockDestination::Nearest => {
                let client_id = Self::resolve_view_client(
                    command_source.get_target_client_id(),
                    command_source,
                    owner_session,
                )?;
                let client = Self::require_client(owner_session, client_id)?;
                find_nearest_floating_pane_dock_target(owner_session, client, floating_pane_id)
                    .unwrap_or(TiledPlacementTarget::Split {
                        destination_tab_id: client.get_active_tab_id(),
                        anchor: PanePlacementAnchor::Tab,
                        direction: Direction::Right,
                    })
            }
        };
        let (destination_tab_id, client_id) = self.resolve_placement_destination(
            &pane_target,
            &tiled_placement_target,
            command_source,
        )?;
        Ok(DockFloatingPaneTarget {
            dock_target: DockPaneTarget {
                session_id: pane_target.session_id,
                source_pane_id: pane_target.pane_id,
                destination_tab_id,
                client_id,
            },
            floating_pane_id,
            tiled_placement_target,
        })
    }

    /// Resolve the source pane, destination tab, and acting client of a checked
    /// placement into a tab's tiled layout, `tiled_placement_target`
    /// ([`Self::resolve_placement_destination`]).
    ///
    /// A source pane inside a floating pane resolves to a dock of that pane
    /// alone ([`ResolvedTiledPlacement::FloatingSource`]). Each refusal is
    /// [`Self::resolve_pane_target`]'s or
    /// [`Self::resolve_placement_destination`]'s, and changes nothing.
    pub(super) fn resolve_tiled_placement_target(
        &self,
        command_args: &PlacePaneArgs,
        tiled_placement_target: &TiledPlacementTarget,
        command_source: &CommandSource,
        session: Option<&Session>,
    ) -> Result<ResolvedTiledPlacement, Rejection> {
        let source_pane_target = self.resolve_pane_target(
            command_args.source_pane_id,
            command_source.get_target_client_id(),
            command_source,
            session,
        )?;
        let (destination_tab_id, client_id) = self.resolve_placement_destination(
            &source_pane_target,
            tiled_placement_target,
            command_source,
        )?;
        let resolved_tiled_placement = match source_pane_target.layout_area_id {
            LayoutAreaId::Tab(source_tab_id) => {
                ResolvedTiledPlacement::TiledSource(PlacePaneTarget {
                    session_id: source_pane_target.session_id,
                    source_pane_id: source_pane_target.pane_id,
                    source_tab_id,
                    destination_tab_id,
                    client_id,
                })
            }
            LayoutAreaId::FloatingPane(_) => {
                ResolvedTiledPlacement::FloatingSource(DockPaneTarget {
                    session_id: source_pane_target.session_id,
                    source_pane_id: source_pane_target.pane_id,
                    destination_tab_id,
                    client_id,
                })
            }
        };
        Ok(resolved_tiled_placement)
    }

    /// The destination tab and the acting client of a placement of
    /// `source_pane_target`'s pane at `tiled_placement_target`. A swap's and a
    /// stack's destination tab is the tab of its target pane, which may be the
    /// source tab. The destination target must stay inside the source pane's
    /// session. The acting client is the target client the command source
    /// names, else the issuing client while it is attached there, else, for a
    /// CLI source, the sole attached client ([`Self::resolve_view_client`]).
    ///
    /// Each refusal is [`RejectReason::InvalidState`] and changes nothing,
    /// checked in this order:
    /// - a swap from a pane inside a floating pane, or onto one: `<pane-id> is
    ///   floating; a swap exchanges tiled slots`;
    /// - a stack onto a pane inside a floating pane: `<pane-id> is floating; a
    ///   stack holds tiled panes`;
    /// - a target pane in another session, with no help.
    pub(super) fn resolve_placement_destination(
        &self,
        source_pane_target: &PaneTarget,
        tiled_placement_target: &TiledPlacementTarget,
        command_source: &CommandSource,
    ) -> Result<(TabId, ClientId), Rejection> {
        if matches!(
            source_pane_target.layout_area_id,
            LayoutAreaId::FloatingPane(_)
        ) && matches!(tiled_placement_target, TiledPlacementTarget::Swap { .. })
        {
            return Err(Rejection::from_reason_and_help(
                RejectReason::InvalidState,
                &format!(
                    "{} is floating; a swap exchanges tiled slots",
                    source_pane_target.pane_id
                ),
            ));
        }
        let owner_session = self
            .session_by_id
            .get(&source_pane_target.session_id)
            .ok_or_else(|| Rejection::from_reason(RejectReason::TargetGone))?;
        // The tab holding `target_pane_id`, a pane of the source pane's
        // session. A floating target is refused with `<pane-id> is floating;
        // <floating_target_help>`.
        let resolve_target_pane_tab_id =
            |target_pane_id: PaneId, floating_target_help: &str| -> Result<TabId, Rejection> {
                let destination_pane_target = self.resolve_pane_target(
                    Some(target_pane_id),
                    command_source.get_target_client_id(),
                    command_source,
                    Some(owner_session),
                )?;
                if destination_pane_target.session_id != source_pane_target.session_id {
                    return Err(Rejection::from_reason(RejectReason::InvalidState));
                }
                match destination_pane_target.layout_area_id {
                    LayoutAreaId::Tab(tab_id) => Ok(tab_id),
                    LayoutAreaId::FloatingPane(_) => Err(Rejection::from_reason_and_help(
                        RejectReason::InvalidState,
                        &format!("{target_pane_id} is floating; {floating_target_help}"),
                    )),
                }
            };
        let destination_tab_id = match tiled_placement_target {
            TiledPlacementTarget::Swap { target_pane_id } => {
                resolve_target_pane_tab_id(*target_pane_id, "a swap exchanges tiled slots")?
            }
            TiledPlacementTarget::Stack { target_pane_id } => {
                resolve_target_pane_tab_id(*target_pane_id, "a stack holds tiled panes")?
            }
            TiledPlacementTarget::Split {
                destination_tab_id,
                anchor,
                ..
            } => {
                Self::require_tab(owner_session, *destination_tab_id)?;
                validate_placement_anchor(owner_session, *destination_tab_id, anchor)?;
                *destination_tab_id
            }
        };
        let client_id = Self::resolve_view_client(
            command_source.get_target_client_id(),
            command_source,
            owner_session,
        )?;
        Ok((destination_tab_id, client_id))
    }

    /// The [`PlacePaneArgs`] that a [`Command::TogglePaneFloating`] runs as,
    /// for the pane the command source acts on ([`Self::resolve_pane_target`]
    /// with no pane id):
    /// - a tiled or stacked pane gets [`PanePlacementTarget::Floating`] with
    ///   no `top_left_cell`;
    /// - a floating pane gets [`find_nearest_dock_target`] for the acting
    ///   client ([`Self::resolve_view_client`]), else the insertion at the
    ///   right edge of that client's active tab.
    ///
    /// The refusals are those of [`Self::resolve_pane_target`],
    /// [`Self::resolve_view_client`] and [`Self::require_client`], and change
    /// nothing.
    pub(super) fn resolve_toggle_pane_floating_args(
        &self,
        command_source: &CommandSource,
        session: Option<&Session>,
    ) -> Result<PlacePaneArgs, Rejection> {
        let pane_target = self.resolve_pane_target(
            None,
            command_source.get_target_client_id(),
            command_source,
            session,
        )?;
        let placement_target = if matches!(pane_target.layout_area_id, LayoutAreaId::Tab(_)) {
            PanePlacementTarget::Floating {
                top_left_cell: None,
            }
        } else {
            let owner_session = self
                .session_by_id
                .get(&pane_target.session_id)
                .ok_or_else(|| Rejection::from_reason(RejectReason::TargetGone))?;
            let client_id = Self::resolve_view_client(
                command_source.get_target_client_id(),
                command_source,
                owner_session,
            )?;
            let client = Self::require_client(owner_session, client_id)?;
            let dock_target = find_nearest_dock_target(owner_session, client, pane_target.pane_id)
                .unwrap_or(TiledPlacementTarget::Split {
                    destination_tab_id: client.get_active_tab_id(),
                    anchor: PanePlacementAnchor::Tab,
                    direction: Direction::Right,
                });
            PanePlacementTarget::Tiled(dock_target)
        };
        Ok(PlacePaneArgs {
            source_pane_id: Some(pane_target.pane_id),
            placement_target,
        })
    }

    /// Resolve the source pane, the tab or the floating pane that holds it,
    /// and the acting client of an undock: a [`Command::PlacePane`] whose
    /// target is [`PanePlacementTarget::Floating`]. A source inside a floating
    /// pane of 2 or more panes moves out into a floating pane of its own.
    ///
    /// Each refusal is [`RejectReason::InvalidState`] and changes nothing,
    /// checked in this order:
    /// - a source that is the only pane of its floating pane: `<pane-id> is
    ///   already alone in its floating pane`;
    /// - a source that is the only pane of the session's only tab: `the last
    ///   pane of the last tab cannot be undocked; a session needs one tiled
    ///   pane`. Floating panes do not count;
    /// - a session that holds
    ///   [`MAX_FLOATING_PANES_PER_SESSION`](koshi_core::constant::MAX_FLOATING_PANES_PER_SESSION)
    ///   floating panes: `a session holds at most 12 floating panes`.
    ///
    /// The acting client is [`Self::resolve_view_client`]'s, as in
    /// [`Self::resolve_tiled_placement_target`].
    pub(super) fn resolve_undock_pane_target(
        &self,
        command_args: &PlacePaneArgs,
        command_source: &CommandSource,
        session: Option<&Session>,
    ) -> Result<UndockPaneTarget, Rejection> {
        let source_pane_target = self.resolve_pane_target(
            command_args.source_pane_id,
            command_source.get_target_client_id(),
            command_source,
            session,
        )?;
        let owner_session = self
            .session_by_id
            .get(&source_pane_target.session_id)
            .ok_or_else(|| Rejection::from_reason(RejectReason::TargetGone))?;
        let source_pane_ids = [source_pane_target.pane_id];
        match source_pane_target.layout_area_id {
            LayoutAreaId::Tab(source_tab_id) => {
                let source_tab = owner_session
                    .tabs
                    .get(&source_tab_id)
                    .ok_or_else(|| Rejection::from_reason(RejectReason::TargetNotFound))?;
                if owner_session.tabs.len() == 1
                    && source_tab.get_layout_tree().list_leaf_pane_ids() == source_pane_ids
                {
                    return Err(Rejection::from_reason_and_help(
                        RejectReason::InvalidState,
                        &PlacementCommitError::LastTiledPane.to_string(),
                    ));
                }
            }
            LayoutAreaId::FloatingPane(source_floating_pane_id) => {
                let (_, source_floating_pane) = owner_session
                    .floating_set
                    .find_floating_pane_by_id(source_floating_pane_id)
                    .ok_or_else(|| Rejection::from_reason(RejectReason::TargetNotFound))?;
                if source_floating_pane.list_pane_ids() == source_pane_ids {
                    return Err(Rejection::from_reason_and_help(
                        RejectReason::InvalidState,
                        &PlacementCommitError::AloneInFloatingPane {
                            pane_id: source_pane_target.pane_id,
                        }
                        .to_string(),
                    ));
                }
            }
        }
        if owner_session.floating_set.is_full() {
            return Err(Rejection::from_reason_and_help(
                RejectReason::InvalidState,
                &FloatingSetError::TooManyPanes.to_string(),
            ));
        }
        let client_id = Self::resolve_view_client(
            command_source.get_target_client_id(),
            command_source,
            owner_session,
        )?;
        Ok(UndockPaneTarget {
            session_id: source_pane_target.session_id,
            source_pane_id: source_pane_target.pane_id,
            source_layout_area_id: source_pane_target.layout_area_id,
            client_id,
        })
    }

    /// Resolve the client and the pane a scroll command changes: a tiled pane
    /// in that client's active tab ([`Self::require_pane_in_active_tab`]), or
    /// a floating pane that client shows ([`Self::require_floating_pane_shown`]).
    pub(super) fn resolve_scroll_pane_target(
        &self,
        command_args: &ScrollPaneArgs,
        command_source: &CommandSource,
        session: Option<&Session>,
    ) -> Result<ScrollPaneTarget, Rejection> {
        let session = Self::require_session(session)?;
        let client_id = Self::resolve_view_client(
            command_source.get_target_client_id(),
            command_source,
            session,
        )?;
        let pane_target = self.resolve_pane_target(
            command_args.pane_id,
            command_source.get_target_client_id(),
            command_source,
            Some(session),
        )?;
        match pane_target.layout_area_id {
            LayoutAreaId::Tab(_) => {
                Self::require_pane_in_active_tab(session, client_id, pane_target.pane_id)?
            }
            LayoutAreaId::FloatingPane(_) => {
                Self::require_floating_pane_shown(session, client_id, pane_target.pane_id)?
            }
        }
        Ok(ScrollPaneTarget {
            client_id,
            pane_id: pane_target.pane_id,
        })
    }

    /// Confirm that `client_id` shows the floating pane that holds `pane_id`:
    /// its view of that floating pane is not minimized
    /// ([`Client::is_floating_pane_shown`]).
    ///
    /// A client that does not show it is [`RejectReason::InvalidState`]:
    /// `<pane> is minimized; restore it first` when the client holds a
    /// minimized view of it, else `<pane> is not shown on this client`. A
    /// `pane_id` that no floating pane of `session` holds is
    /// [`RejectReason::TargetNotFound`].
    pub(super) fn require_floating_pane_shown(
        session: &Session,
        client_id: ClientId,
        pane_id: PaneId,
    ) -> Result<(), Rejection> {
        let client = Self::require_client(session, client_id)?;
        let (_, floating_pane) = Self::require_floating_pane_by_pane_id(session, pane_id)?;
        let floating_pane_id = floating_pane.get_floating_pane_id();
        if client.is_floating_pane_shown(floating_pane_id) {
            return Ok(());
        }
        let is_minimized = client
            .get_floating_pane_view(floating_pane_id)
            .is_some_and(|floating_pane_view| floating_pane_view.is_minimized);
        let refusal_help = if is_minimized {
            format!("{pane_id} is minimized; restore it first")
        } else {
            format!("{pane_id} is not shown on this client")
        };
        Err(Rejection::from_reason_and_help(
            RejectReason::InvalidState,
            &refusal_help,
        ))
    }

    /// Resolve the floating pane a command that changes one client's own view
    /// acts on, and that client. Shared by
    /// [`Self::resolve_move_floating_pane_target`],
    /// [`Self::resolve_pane_pin_target`] and
    /// [`Self::resolve_pane_minimize_target`].
    ///
    /// The pane is `requested_pane_id` when set, looked up in every session
    /// ([`Self::resolve_pane_target`]). With none, an in-session CLI takes its
    /// issuing pane, and every other source takes the pane that holds the
    /// acting client's input inside its focused floating pane
    /// ([`Client::find_focused_floating_pane_input_pane_id`]). The floating
    /// pane is the one that holds that pane. The acting client is the target client the command source
    /// names ([`CommandSource::get_target_client_id`]), else the issuer while it
    /// is attached to the pane's session, else, for a CLI source, the sole
    /// attached client of that session ([`Self::resolve_view_client`]). A
    /// keybinding or mouse source whose client is not attached to the pane's
    /// session is [`RejectReason::TargetNotFound`].
    ///
    /// Refusals, each changing nothing:
    /// - no pane named, and no focused floating pane:
    ///   [`RejectReason::InvalidState`] `no floating pane is focused`;
    /// - a tiled pane: [`RejectReason::InvalidState`] `<pane> is tiled; only a
    ///   floating pane <tiled_refusal_verb_phrase>`. `moves this way` gives
    ///   `<pane> is tiled; only a floating pane moves this way`.
    pub(super) fn resolve_floating_pane_view_target(
        &self,
        requested_pane_id: Option<PaneId>,
        command_source: &CommandSource,
        session: Option<&Session>,
        tiled_refusal_verb_phrase: &str,
    ) -> Result<FloatingPaneViewTarget, Rejection> {
        let is_issuing_pane_source = matches!(command_source, CommandSource::InSessionCli { .. });
        if requested_pane_id.is_none() && !is_issuing_pane_source {
            let session = Self::require_session(session)?;
            let client_id = Self::resolve_view_client(
                command_source.get_target_client_id(),
                command_source,
                session,
            )?;
            let client = Self::require_client(session, client_id)?;
            let (Some(floating_pane_id), Some(pane_id)) = (
                client.get_focused_floating_pane_id(),
                client.find_focused_floating_pane_input_pane_id(),
            ) else {
                return Err(Rejection::from_reason_and_help(
                    RejectReason::InvalidState,
                    "no floating pane is focused",
                ));
            };
            return Ok(FloatingPaneViewTarget {
                session_id: session.session_id,
                client_id,
                floating_pane_id,
                pane_id,
            });
        }
        let pane_target = self.resolve_pane_target(
            requested_pane_id,
            command_source.get_target_client_id(),
            command_source,
            session,
        )?;
        let LayoutAreaId::FloatingPane(floating_pane_id) = pane_target.layout_area_id else {
            return Err(Rejection::from_reason_and_help(
                RejectReason::InvalidState,
                &format!(
                    "{} is tiled; only a floating pane {tiled_refusal_verb_phrase}",
                    pane_target.pane_id
                ),
            ));
        };
        let pane_session = self
            .session_by_id
            .get(&pane_target.session_id)
            .ok_or_else(|| Rejection::from_reason(RejectReason::TargetGone))?;
        let client_id = Self::resolve_view_client(
            command_source.get_target_client_id(),
            command_source,
            pane_session,
        )?;
        Ok(FloatingPaneViewTarget {
            session_id: pane_target.session_id,
            client_id,
            floating_pane_id,
            pane_id: pane_target.pane_id,
        })
    }

    /// Resolve a [`Command::MoveFloatingPane`]: the pane and the acting client
    /// ([`Self::resolve_floating_pane_view_target`]). Shared by validation and
    /// [`Self::handle_move_floating_pane`].
    ///
    /// A pane the acting client minimized, and a pane that client does not
    /// show, both resolve. A pane the acting client pinned is
    /// [`RejectReason::InvalidState`] `<pane> is pinned; unpin it to move it`.
    pub(super) fn resolve_move_floating_pane_target(
        &self,
        command_args: &MoveFloatingPaneArgs,
        command_source: &CommandSource,
        session: Option<&Session>,
    ) -> Result<FloatingPaneViewTarget, Rejection> {
        let floating_pane_view_target = self.resolve_floating_pane_view_target(
            Some(command_args.pane_id),
            command_source,
            session,
            "moves this way",
        )?;
        let pane_session = self
            .session_by_id
            .get(&floating_pane_view_target.session_id)
            .ok_or_else(|| Rejection::from_reason(RejectReason::TargetGone))?;
        let client = Self::require_client(pane_session, floating_pane_view_target.client_id)?;
        let client_position =
            Self::require_floating_pane_view(client, floating_pane_view_target.floating_pane_id)?
                .position;
        if let FloatingPanePosition::Pinned(_) = client_position {
            return Err(Rejection::from_reason_and_help(
                RejectReason::InvalidState,
                &format!(
                    "{} is pinned; unpin it to move it",
                    floating_pane_view_target.pane_id
                ),
            ));
        }
        Ok(floating_pane_view_target)
    }

    /// Resolve a [`Command::SetFloatingPanePinned`] or a [`Command::ToggleFloatingPanePinned`]
    /// of `pane_id`: the pane and the acting client
    /// ([`Self::resolve_floating_pane_view_target`]), and the change the
    /// command makes to that client's view of the pane. `pin_change` asks for
    /// a pin with `Set(true)`, an unpin with `Set(false)`, and with `Toggle`
    /// an unpin of a pane the client pinned, else a pin. Shared by validation
    /// and [`Self::handle_pane_pin_change`].
    ///
    /// `None` when the view already has the asked state: a pin of a pane the
    /// client pinned, or an unpin of a pane it did not pin. An unpin of a
    /// pinned pane is [`PanePinChange::Unpin`]. A pin is
    /// [`PanePinChange::Pin`] at the top-left cell where the client draws the
    /// pane ([`Session::find_client_floating_pane_rect`]), or would draw it
    /// when the client minimized it or does not show it: a `20x10` pane at
    /// `Moved((70, 2))` on an `80x22` pane area pins at `(60, 2)`.
    ///
    /// A pin for a client with no floating viewport
    /// ([`Client::get_floating_viewport`]) is [`RejectReason::InvalidState`]
    /// `<pane> is not drawn on the client's screen, so it has no position to
    /// pin`, changing nothing.
    pub(super) fn resolve_pane_pin_target(
        &self,
        pane_id: Option<PaneId>,
        pin_change: ViewFlagChange,
        command_source: &CommandSource,
        session: Option<&Session>,
    ) -> Result<Option<(FloatingPaneViewTarget, PanePinChange)>, Rejection> {
        let floating_pane_view_target =
            self.resolve_floating_pane_view_target(pane_id, command_source, session, "pins")?;
        let pane_id = floating_pane_view_target.pane_id;
        let floating_pane_id = floating_pane_view_target.floating_pane_id;
        let pane_session = self
            .session_by_id
            .get(&floating_pane_view_target.session_id)
            .ok_or_else(|| Rejection::from_reason(RejectReason::TargetGone))?;
        let client = Self::require_client(pane_session, floating_pane_view_target.client_id)?;
        let client_position = Self::require_floating_pane_view(client, floating_pane_id)?.position;
        let is_pinned =
            pin_change.is_flag_on_after(matches!(client_position, FloatingPanePosition::Pinned(_)));
        let pane_pin_change = match (is_pinned, client_position) {
            (true, FloatingPanePosition::Pinned(_))
            | (false, FloatingPanePosition::Default | FloatingPanePosition::Moved(_)) => {
                return Ok(None);
            }
            (false, FloatingPanePosition::Pinned(_)) => PanePinChange::Unpin,
            (true, FloatingPanePosition::Default | FloatingPanePosition::Moved(_)) => {
                let Some(drawn_rect) =
                    pane_session.find_client_floating_pane_rect(client, floating_pane_id)
                else {
                    return Err(Rejection::from_reason_and_help(
                        RejectReason::InvalidState,
                        &format!(
                            "{pane_id} is not drawn on the client's screen, so it has no \
                             position to pin"
                        ),
                    ));
                };
                PanePinChange::Pin(drawn_rect.origin)
            }
        };
        Ok(Some((floating_pane_view_target, pane_pin_change)))
    }

    /// Resolve a [`Command::SetFloatingPaneMinimized`] or a
    /// [`Command::ToggleFloatingPaneMinimized`] of `pane_id`: the pane and the acting
    /// client ([`Self::resolve_floating_pane_view_target`]), and `true` for a
    /// minimize or `false` for a restore. `minimize_change` asks for a
    /// minimize with `Set(true)`, a restore with `Set(false)`, and with
    /// `Toggle` a restore of a pane the client minimized, else a minimize.
    /// Shared by validation and [`Self::handle_pane_minimize_change`].
    ///
    /// `None` when the view already has the asked state: a minimize of a pane
    /// the acting client does not show ([`Client::is_floating_pane_shown`]),
    /// or a restore of a pane it shows. A tiled pane is
    /// [`RejectReason::InvalidState`] `<pane> is tiled; only a floating pane
    /// minimizes`. A restore by a client that cannot draw floating panes
    /// ([`Session::can_client_draw_floating_panes`]) is
    /// [`RejectReason::InvalidState`] `<pane> cannot be drawn on this client`.
    pub(super) fn resolve_pane_minimize_target(
        &self,
        pane_id: Option<PaneId>,
        minimize_change: ViewFlagChange,
        command_source: &CommandSource,
        session: Option<&Session>,
    ) -> Result<Option<(FloatingPaneViewTarget, bool)>, Rejection> {
        let floating_pane_view_target =
            self.resolve_floating_pane_view_target(pane_id, command_source, session, "minimizes")?;
        let pane_session = self
            .session_by_id
            .get(&floating_pane_view_target.session_id)
            .ok_or_else(|| Rejection::from_reason(RejectReason::TargetGone))?;
        let client = Self::require_client(pane_session, floating_pane_view_target.client_id)?;
        let is_floating_pane_shown =
            client.is_floating_pane_shown(floating_pane_view_target.floating_pane_id);
        let is_minimized = minimize_change.is_flag_on_after(!is_floating_pane_shown);
        let is_view_in_asked_state = if is_minimized {
            !is_floating_pane_shown
        } else {
            is_floating_pane_shown
        };
        if is_view_in_asked_state {
            return Ok(None);
        }
        if !is_minimized {
            Self::require_client_drawing_floating_panes(
                pane_session,
                client,
                &format!(
                    "{} cannot be drawn on this client",
                    floating_pane_view_target.pane_id
                ),
            )?;
        }
        Ok(Some((floating_pane_view_target, is_minimized)))
    }

    /// The client a command names in its own `client` argument, resolved by
    /// [`Self::resolve_view_client`]. A [`RejectReason::TargetAmbiguous`] hint
    /// from that call is replaced with one listing every attached client id to
    /// choose from. A client whose record came across a restart and has not
    /// attached again is [`Self::require_client_not_awaiting_reconnect`]'s
    /// refusal.
    ///
    /// Shared by [`Command::Detach`] and [`Command::Quit`], which remove the
    /// client it resolves, and [`Command::SwitchSession`], which moves it to
    /// another session. Validation and the handler both call it.
    pub(super) fn resolve_target_client(
        &self,
        explicit_client_id: Option<ClientId>,
        command_source: &CommandSource,
        session: &Session,
    ) -> Result<ClientId, Rejection> {
        let client_id = Self::resolve_view_client(explicit_client_id, command_source, session)
            .map_err(|rejection| {
                if rejection.reason == RejectReason::TargetAmbiguous {
                    let client_id_strings: Vec<String> = session
                        .clients
                        .list_attached_clients()
                        .map(|client| client.get_client_id().to_string())
                        .collect();
                    Rejection::from_reason_and_help(
                        RejectReason::TargetAmbiguous,
                        &format!(
                            "several clients are attached; specify the client: {}",
                            client_id_strings.join(", ")
                        ),
                    )
                } else {
                    rejection
                }
            })?;
        self.require_client_not_awaiting_reconnect(client_id)?;
        Ok(client_id)
    }

    /// Refuse `client_id` while its record came across a restart and it has
    /// not attached again: [`RejectReason::InvalidState`] `client <id> is
    /// reconnecting`.
    pub(super) fn require_client_not_awaiting_reconnect(
        &self,
        client_id: ClientId,
    ) -> Result<(), Rejection> {
        if self.client_ids_awaiting_reconnect.contains(&client_id) {
            return Err(Rejection::from_reason_and_help(
                RejectReason::InvalidState,
                &format!("client {client_id} is reconnecting"),
            ));
        }
        Ok(())
    }

    /// Resolve a [`Command::NewPane`] to its concrete target: the session and
    /// tab the new pane joins, the command source pane it splits from, and the client to
    /// auto-focus it for. [`Self::validate_command`] calls it and drops the value;
    /// [`Self::handle_new_pane`] calls it and uses the value.
    ///
    /// An explicit `--pane` is global: the new pane joins whatever session owns
    /// that pane. An explicit `--tab` (with no `--pane`) picks the tab
    /// within the acting session and anchors the split on that tab's most
    /// recently focused pane ([`Self::resolve_tab_anchor_pane_id`]). With neither, the
    /// command source defaults within the acting session — an in-session CLI's
    /// captured pane, else the pane that takes the input of the client
    /// `explicit_client_id` names, else of the acting client
    /// ([`Self::resolve_pane_target`]).
    ///
    /// The focus client is the client whose input the default pane takes, when
    /// that client's focus picked the source pane (`focusing_client_id` of
    /// [`Self::resolve_pane_target`]). Else it is `explicit_client_id` when
    /// set, else the issuer while it is attached to the session the new pane
    /// joins, else none ([`Self::resolve_new_pane_focus_client_id`]).
    ///
    /// With clients A and B attached and B named, an external CLI naming no
    /// pane and no tab splits the pane that takes B's input, and B focuses the
    /// new pane. With neither named, it is [`RejectReason::TargetAmbiguous`].
    /// With A alone attached and no client named, it splits the pane that
    /// takes A's input, and A focuses the new pane, as A's own key does.
    /// With no client attached and none named, it splits the pane that
    /// [`Self::resolve_unattended_pane_id`] gives, and no client focuses it.
    ///
    /// A source pane inside a floating pane divides that floating pane's tree.
    /// An `explicit_client_id` that is not attached to the session the new
    /// pane joins is [`Self::resolve_view_client`]'s refusal.
    pub(super) fn resolve_new_pane_source(
        &self,
        source_pane_id: Option<PaneId>,
        tab_reference: Option<&TabReference>,
        explicit_client_id: Option<ClientId>,
        command_source: &CommandSource,
        session: Option<&Session>,
    ) -> Result<NewPaneTarget, Rejection> {
        match (source_pane_id, tab_reference) {
            // An explicit tab picks where the pane lands; the split anchors on
            // that tab's most recently focused pane.
            (None, Some(tab_reference)) => {
                let session = Self::require_session(session)?;
                let tab_id = Self::resolve_tab_reference(session, tab_reference)?;
                let source_pane_id = Self::resolve_tab_anchor_pane_id(session, tab_id)?;
                let focus_client_id = Self::resolve_new_pane_focus_client_id(
                    explicit_client_id,
                    command_source,
                    session,
                )?;
                Ok(NewPaneTarget {
                    session_id: session.session_id,
                    source_pane_id,
                    layout_area_id: LayoutAreaId::Tab(tab_id),
                    focus_client_id,
                    command_source_client_id: command_source.get_client_id(),
                })
            }
            // An explicit command source pane wins outright, and with none the default
            // pane stands in — the in-session CLI's captured pane, else the
            // pane that takes the named or acting client's input. Both resolve
            // through [`Self::resolve_pane_target`], so the pane's own tab or
            // floating pane receives the new pane. The client whose input the
            // default pane takes
            // focuses the new pane. An in-session CLI whose client is gone
            // still splits its pane, and focuses the new pane for no client.
            (None, None)
                if explicit_client_id.is_none()
                    && matches!(command_source, CommandSource::ExternalCli { .. })
                    && session.is_some_and(|session| !session.clients.has_clients()) =>
            {
                let session = Self::require_session(session)?;
                let (starting_tab_id, source_pane_id) = Self::resolve_unattended_pane_id(session)?;
                Ok(NewPaneTarget {
                    session_id: session.session_id,
                    source_pane_id,
                    layout_area_id: LayoutAreaId::Tab(starting_tab_id),
                    focus_client_id: None,
                    command_source_client_id: None,
                })
            }
            (source_pane_id, _) => {
                let pane_target = self.resolve_pane_target(
                    source_pane_id,
                    explicit_client_id,
                    command_source,
                    session,
                )?;
                let focus_client_id = match pane_target.focusing_client_id {
                    Some(focusing_client_id) => Some(focusing_client_id),
                    None => {
                        let owner_session = self
                            .session_by_id
                            .get(&pane_target.session_id)
                            .ok_or_else(|| Rejection::from_reason(RejectReason::TargetGone))?;
                        Self::resolve_new_pane_focus_client_id(
                            explicit_client_id,
                            command_source,
                            owner_session,
                        )?
                    }
                };
                Ok(NewPaneTarget {
                    session_id: pane_target.session_id,
                    source_pane_id: pane_target.pane_id,
                    layout_area_id: pane_target.layout_area_id,
                    focus_client_id,
                    command_source_client_id: command_source.get_client_id(),
                })
            }
        }
    }

    /// The client that shows and focuses a new split or stacked pane in
    /// `session`: `explicit_client_id` when set, else the issuer of
    /// `command_source` while it is attached to `session`, else `None`.
    ///
    /// An `explicit_client_id` that is not attached to `session` is
    /// [`Self::resolve_view_client`]'s refusal, also when the issuer is
    /// attached.
    fn resolve_new_pane_focus_client_id(
        explicit_client_id: Option<ClientId>,
        command_source: &CommandSource,
        session: &Session,
    ) -> Result<Option<ClientId>, Rejection> {
        match explicit_client_id {
            Some(client_id) => {
                Self::resolve_view_client(Some(client_id), command_source, session).map(Some)
            }
            None => Ok(command_source
                .get_client_id()
                .filter(|client_id| session.clients.get_client_by_id(*client_id).is_some())),
        }
    }

    /// Resolve a [`Command::NewPane`] with a [`NewPanePlacement::Floating`]
    /// placement: everything [`Self::handle_new_floating_pane`] spawns and
    /// commits. Shared by validation and that handler.
    ///
    /// - The session is the acting session.
    /// - The session holds fewer than
    ///   [`MAX_FLOATING_PANES_PER_SESSION`](koshi_core::constant::MAX_FLOATING_PANES_PER_SESSION)
    ///   floating panes, else [`RejectReason::InvalidState`]
    ///   `a session holds at most 12 floating panes`.
    /// - The designated client is [`Self::resolve_designated_client`]'s.
    /// - The desired size is `size`, or [`DEFAULT_FLOATING_PANE_SIZE`], solved
    ///   by [`Session::compute_new_floating_pane_size`].
    /// - The PTY takes [`compute_one_pane_floating_content_size`] of the
    ///   solved outer size: `40x12` → `38x9`.
    /// - The designated client's position is `Moved(top_left_cell)`,
    ///   `Pinned(top_left_cell)` when `is_pinned`, the drawn default placement
    ///   pinned when `is_pinned` without `top_left_cell`, and
    ///   [`FloatingPanePosition::Default`] otherwise. A `top_left_cell` or
    ///   `is_pinned` with no designated client is [`RejectReason::InvalidState`]
    ///   `no client is attached to place or pin the new floating pane for`.
    ///   `is_pinned` without `top_left_cell` for a designated client with no
    ///   floating viewport ([`Client::get_floating_viewport`]) is
    ///   [`RejectReason::InvalidState`] `the new floating pane is not drawn on
    ///   the client's screen, so it has no position to pin`.
    /// - The working directory comes from the in-session CLI's own pane, else
    ///   from the pane that takes the designated client's input
    ///   ([`Client::get_active_focused_pane_id`]), else
    ///   [`Self::find_unattended_working_directory_pane_id`]'s.
    pub(super) fn resolve_new_floating_pane_target(
        &self,
        client_id: Option<ClientId>,
        size: Option<FloatingPaneSize>,
        top_left_cell: Option<Point>,
        is_pinned: bool,
        command_source: &CommandSource,
        session: Option<&Session>,
    ) -> Result<NewFloatingPaneTarget, Rejection> {
        let session = Self::require_session(session)?;
        if session.floating_set.is_full() {
            return Err(Rejection::from_reason_and_help(
                RejectReason::InvalidState,
                &FloatingSetError::TooManyPanes.to_string(),
            ));
        }
        let designated_client_id =
            Self::resolve_designated_client(client_id, command_source, session)?;
        let desired_size = size.unwrap_or(DEFAULT_FLOATING_PANE_SIZE);
        let solved_size =
            session.compute_new_floating_pane_size(desired_size, designated_client_id);
        let content_size = compute_one_pane_floating_content_size(solved_size);
        let designated_position = match (top_left_cell, is_pinned, designated_client_id) {
            (None, false, _) => FloatingPanePosition::Default,
            (Some(_), _, None) | (None, true, None) => {
                return Err(Rejection::from_reason_and_help(
                    RejectReason::InvalidState,
                    "no client is attached to place or pin the new floating pane for",
                ));
            }
            (Some(top_left_cell), false, Some(_)) => FloatingPanePosition::Moved(top_left_cell),
            (Some(top_left_cell), true, Some(_)) => FloatingPanePosition::Pinned(top_left_cell),
            (None, true, Some(client_id)) => {
                let client = Self::require_client(session, client_id)?;
                let Some(client_viewport) = client.get_floating_viewport() else {
                    return Err(Rejection::from_reason_and_help(
                        RejectReason::InvalidState,
                        "the new floating pane is not drawn on the client's screen, so it has \
                         no position to pin",
                    ));
                };
                let drawn_rect = place_floating_pane(
                    FloatingPanePosition::Default,
                    solved_size,
                    session.floating_set.list_floating_panes().len(),
                    client_viewport,
                );
                FloatingPanePosition::Pinned(drawn_rect.origin)
            }
        };
        let working_directory_pane_id = match (command_source, designated_client_id) {
            (CommandSource::InSessionCli { .. }, _) | (_, None) => {
                Self::find_unattended_working_directory_pane_id(command_source, session)
            }
            (_, Some(client_id)) => session
                .clients
                .get_client_by_id(client_id)
                .and_then(Client::get_active_focused_pane_id),
        };
        Ok(NewFloatingPaneTarget {
            session_id: session.session_id,
            designated_client_id,
            desired_size,
            solved_size,
            pty_size: compute_pty_size(Rect::from_size_at_origin(content_size)),
            designated_position,
            working_directory_pane_id,
        })
    }

    /// Resolve a [`Command::ResizePane`] on the floating pane `pane_target`
    /// names: the pane's desired size after the resize, and the acting client's
    /// top-left cell after it. Shared by validation and
    /// [`Self::handle_resize_pane`].
    ///
    /// The acting client is the target client the command source names, else
    /// the command source's client while it is attached to the pane's session,
    /// else, for a CLI source, the sole attached client of that session
    /// ([`Self::resolve_view_client`]). A keybinding or mouse source whose
    /// client is not attached to the pane's session is
    /// [`RejectReason::TargetNotFound`]. The resized axis is the width
    /// for `Left` and `Right` and the height for `Up` and `Down`: the solved
    /// outer size plus `resize_amount_cells`, kept between the floating pane's
    /// minimum ([`FloatingPane::compute_minimum_size`] with the session's pane
    /// sizing) and the shared floating
    /// viewport, and stored as cells. A growth also stops at the edge
    /// of the acting client's pane area on the moved side, so the edge
    /// opposite the moved border keeps its cell. A shrink never grows the axis
    /// and a growth never shrinks it, also for an axis outside that range. A
    /// `40`-column pane grown by `3` asks for `Cells(43)`; drawn at column
    /// `20` of an `80`-column pane area and grown right by `30`, it asks for
    /// `Cells(60)`.
    ///
    /// The acting client's top-left cell is the cell of the rectangle the
    /// session places the pane in for that client before the resize, minimized
    /// or not ([`Session::find_client_floating_pane_rect`]), moved left or up
    /// by the cells the pane grew for `Left` or `Up`: the edge opposite the
    /// moved border keeps its cell. A pane the acting client pinned keeps its
    /// pinned cell: a `40`-column pane pinned at column `20` and drawn at
    /// column `10` of a `50`-column pane area is drawn at column `13` once its
    /// width shrinks by `3`.
    /// A client with no floating viewport ([`Client::get_floating_viewport`])
    /// keeps its view, and only the shared floating viewport limits the
    /// growth.
    ///
    /// Refusals, each changing nothing:
    /// - no shared floating viewport (no attached client has a floating
    ///   viewport): [`RejectReason::InvalidState`] `no attached terminal has a
    ///   pane area to size floating panes in`;
    /// - `Left` or `Up` on a pane the acting client pinned:
    ///   [`RejectReason::InvalidState`] `<pane> is pinned; unpin it to move
    ///   its left or top edge`;
    /// - a shrink of an axis at the floating minimum:
    ///   [`RejectReason::MinimumSize`], unlogged, `<pane> cannot shrink from
    ///   the <side> here; it is at its minimum size`;
    /// - a growth of an axis at the floating cap, 90% of the shared floating
    ///   viewport rounding down ([`compute_floating_pane_size_cap`]):
    ///   [`RejectReason::InvalidState`] `<pane> already spans 90% of the
    ///   smallest attached pane area on that axis` (the pane area of the clients
    ///   that count, [`SmallestViewerSize`](koshi_session::client::SmallestViewerSize));
    /// - a growth of an axis below the floating cap whose moved edge already
    ///   reaches the acting client's pane area edge:
    ///   [`RejectReason::InvalidState`] `<pane> already reaches the <side>
    ///   edge of the pane area`, `<side>` being `right`, `bottom`, `left` or
    ///   `top`.
    pub(super) fn resolve_floating_pane_resize(
        &self,
        command_args: &ResizePaneArgs,
        command_source: &CommandSource,
        pane_target: &PaneTarget,
    ) -> Result<FloatingPaneResize, Rejection> {
        let pane_id = pane_target.pane_id;
        let session = self
            .session_by_id
            .get(&pane_target.session_id)
            .ok_or_else(|| Rejection::from_reason(RejectReason::TargetGone))?;
        let client_id = Self::resolve_view_client(
            command_source.get_target_client_id(),
            command_source,
            session,
        )?;
        let (_, floating_pane) = Self::require_floating_pane_by_pane_id(session, pane_id)?;
        let floating_pane_id = floating_pane.get_floating_pane_id();
        let mut desired_size = floating_pane.get_desired_size();
        let outer_size = floating_pane.get_solved_size();
        let Some(floating_viewport) = session.compute_floating_pane_viewport(floating_pane_id)
        else {
            return Err(Rejection::from_reason_and_help(
                RejectReason::InvalidState,
                "no attached terminal has a pane area to size floating panes in",
            ));
        };
        let floating_pane_minimum_size =
            floating_pane.compute_minimum_size(session.get_pane_sizing());
        let client = Self::require_client(session, client_id)?;
        let client_position = Self::require_floating_pane_view(client, floating_pane_id)?.position;
        let direction = command_args.direction;
        let is_left_or_top_edge = matches!(direction, Direction::Left | Direction::Up);
        if is_left_or_top_edge && matches!(client_position, FloatingPanePosition::Pinned(_)) {
            return Err(Rejection::from_reason_and_help(
                RejectReason::InvalidState,
                &format!("{pane_id} is pinned; unpin it to move its left or top edge"),
            ));
        }
        let is_width = matches!(direction, Direction::Left | Direction::Right);
        let floating_pane_size_cap = compute_floating_pane_size_cap(floating_viewport);
        let (current_cell_count, minimum_cell_count, cap_cell_count) = if is_width {
            (
                outer_size.column_count,
                floating_pane_minimum_size.column_count,
                floating_pane_size_cap.column_count,
            )
        } else {
            (
                outer_size.row_count,
                floating_pane_minimum_size.row_count,
                floating_pane_size_cap.row_count,
            )
        };
        let client_viewport = client.get_floating_viewport();
        let drawn_rect = session.find_client_floating_pane_rect(client, floating_pane_id);
        // The cells from the edge that stays to the acting client's pane area
        // edge on the moved side.
        let room_cell_count =
            client_viewport
                .zip(drawn_rect)
                .map(|(client_viewport, drawn_rect)| match direction {
                    Direction::Right => client_viewport.column_count - drawn_rect.origin.column,
                    Direction::Down => client_viewport.row_count - drawn_rect.origin.row,
                    Direction::Left => drawn_rect.origin.column + drawn_rect.size.column_count,
                    Direction::Up => drawn_rect.origin.row + drawn_rect.size.row_count,
                });
        let maximum_cell_count = room_cell_count
            .map_or(cap_cell_count, |room_cell_count| {
                cap_cell_count.min(room_cell_count)
            })
            .max(current_cell_count);
        let clamped_cell_count =
            (i32::from(current_cell_count) + i32::from(command_args.resize_amount_cells)).clamp(
                i32::from(minimum_cell_count.min(current_cell_count)),
                i32::from(maximum_cell_count),
            );
        if clamped_cell_count == i32::from(current_cell_count) {
            if command_args.resize_amount_cells < 0 {
                return Err(Rejection::from_unmovable_border(
                    RejectReason::MinimumSize,
                    Self::format_unmovable_border_help(
                        pane_id,
                        direction,
                        false,
                        "it is at its minimum size",
                    ),
                ));
            }
            if current_cell_count < cap_cell_count {
                let side_name = format_side_name(direction);
                return Err(Rejection::from_reason_and_help(
                    RejectReason::InvalidState,
                    &format!("{pane_id} already reaches the {side_name} edge of the pane area"),
                ));
            }
            return Err(Rejection::from_reason_and_help(
                RejectReason::InvalidState,
                &format!(
                    "{pane_id} already spans 90% of the smallest attached pane area on that axis"
                ),
            ));
        }
        let resized_cell_count = u16::try_from(clamped_cell_count)
            .ok()
            .and_then(NonZeroU16::new)
            .ok_or_else(|| Rejection::from_reason(RejectReason::InvalidState))?;
        if is_width {
            desired_size.width = FloatingPaneDimension::Cells(resized_cell_count);
        } else {
            desired_size.height = FloatingPaneDimension::Cells(resized_cell_count);
        }
        let top_left_cell = drawn_rect.map(|drawn_rect| match direction {
            Direction::Left => Point {
                column: drawn_rect.origin.column + drawn_rect.size.column_count
                    - resized_cell_count.get(),
                row: drawn_rect.origin.row,
            },
            Direction::Up => Point {
                column: drawn_rect.origin.column,
                row: drawn_rect.origin.row + drawn_rect.size.row_count - resized_cell_count.get(),
            },
            Direction::Right | Direction::Down => drawn_rect.origin,
        });
        Ok(FloatingPaneResize {
            session_id: pane_target.session_id,
            floating_pane_id,
            client_id,
            desired_size,
            top_left_cell,
        })
    }

    /// Resolve the pane a pane-addressed command acts on, and the session and
    /// the layout tree that own it: a tab's, or a floating pane's
    /// ([`Self::resolve_pane_layout_area_id`]).
    ///
    /// An explicit pane target is global: its owning session is found by
    /// registry membership, and a winding-down owning session rejects. A pane
    /// no session holds is [`RejectReason::TargetNotFound`] with the help
    /// ``pane pane-<uuid> is not in session `work` `` naming the acting
    /// session `session` ([`format_member_not_in_session_help`]), and with no
    /// help when `session` is `None`. Without one, the
    /// in-session CLI targets the pane it was issued from, whatever
    /// `explicit_client_id` names, and any other
    /// command source targets the pane that takes the target client's input
    /// ([`Client::get_active_focused_pane_id`]): the first pane of its focus
    /// history inside its focused floating pane, else its focused pane in its
    /// active tab. The target client is
    /// `explicit_client_id` when set, else the issuer while attached, else the
    /// session's sole attached client ([`Self::resolve_view_client`]).
    /// `explicit_client_id` is the client the command names: the one in its own
    /// arguments, else the one its source names
    /// ([`CommandSource::get_target_client_id`]). An `explicit_client_id` that
    /// is not attached to the session is [`Self::resolve_view_client`]'s
    /// refusal. An external CLI acts
    /// on the pane a keypress on that client acts on. A client with no such
    /// pane is [`RejectReason::TargetNotFound`] `no focused pane`. A stale
    /// tiled focus entry is rejected ([`Self::require_pane_in_active_tab`]).
    /// The target client is the result's `focusing_client_id`; an explicit
    /// pane and the in-session CLI's own pane give `None`.
    ///
    /// With clients A and B attached and B named as the target, the result is
    /// the pane that takes B's input; with neither named, it is
    /// [`RejectReason::TargetAmbiguous`]. With float `htop` focused, `<C-p> x`
    /// closes `htop`, not the tiled pane beneath it.
    pub(super) fn resolve_pane_target(
        &self,
        requested_pane_id: Option<PaneId>,
        explicit_client_id: Option<ClientId>,
        command_source: &CommandSource,
        session: Option<&Session>,
    ) -> Result<PaneTarget, Rejection> {
        match requested_pane_id {
            Some(pane_id) => {
                let owning_session =
                    self.get_session_for_pane(pane_id)
                        .ok_or_else(|| match session {
                            Some(session) => build_member_not_in_session_rejection(
                                session,
                                SessionMemberId::Pane(pane_id),
                            ),
                            None => Rejection::from_reason(RejectReason::TargetNotFound),
                        })?;
                if Self::is_winding_down(owning_session) {
                    return Err(Rejection::from_reason_and_help(
                        RejectReason::InvalidState,
                        "session is stopping",
                    ));
                }
                let layout_area_id = Self::resolve_pane_layout_area_id(owning_session, pane_id)?;
                Ok(PaneTarget {
                    session_id: owning_session.session_id,
                    layout_area_id,
                    pane_id,
                    focusing_client_id: None,
                })
            }
            None => {
                let session = Self::require_session(session)?;
                match command_source {
                    CommandSource::InSessionCli { pane_id, .. } => {
                        // The captured pane defines its own tab or floating
                        // pane; confirm it is still registered before acting
                        // on it.
                        Self::require_live_source_pane(session, *pane_id)?;
                        let layout_area_id = Self::resolve_pane_layout_area_id(session, *pane_id)?;
                        Ok(PaneTarget {
                            session_id: session.session_id,
                            layout_area_id,
                            pane_id: *pane_id,
                            focusing_client_id: None,
                        })
                    }
                    _ => {
                        let client_id =
                            Self::resolve_view_client(explicit_client_id, command_source, session)?;
                        let client = Self::require_client(session, client_id)?;
                        if let (Some(floating_pane_id), Some(pane_id)) = (
                            client.get_focused_floating_pane_id(),
                            client.find_focused_floating_pane_input_pane_id(),
                        ) {
                            return Ok(PaneTarget {
                                session_id: session.session_id,
                                layout_area_id: LayoutAreaId::FloatingPane(floating_pane_id),
                                pane_id,
                                focusing_client_id: Some(client_id),
                            });
                        }
                        Ok(PaneTarget {
                            session_id: session.session_id,
                            layout_area_id: LayoutAreaId::Tab(client.get_active_tab_id()),
                            pane_id: Self::resolve_active_tab_focused_pane(session, client_id)?,
                            focusing_client_id: Some(client_id),
                        })
                    }
                }
            }
        }
    }

    /// The layout tree in `session` that holds `pane_id` as a leaf
    /// ([`Session::find_layout_area_id_by_pane_id`]), or
    /// [`RejectReason::TargetNotFound`] when no tab and no floating pane holds
    /// it.
    pub(super) fn resolve_pane_layout_area_id(
        session: &Session,
        pane_id: PaneId,
    ) -> Result<LayoutAreaId, Rejection> {
        session
            .find_layout_area_id_by_pane_id(pane_id)
            .ok_or_else(|| Rejection::from_reason(RejectReason::TargetNotFound))
    }

    /// The pane a tab-addressed `new-pane` splits: the tab's most recently
    /// focused pane, or — until anything in the tab has been focused — its
    /// first pane in layout order. A tab `session` does not hold is
    /// [`Self::require_tab`]'s refusal.
    pub(super) fn resolve_tab_anchor_pane_id(
        session: &Session,
        tab_id: TabId,
    ) -> Result<PaneId, Rejection> {
        let tab = Self::require_tab(session, tab_id)?;
        if let Some(&pane_id) = tab.list_focus_mru().first() {
            return Ok(pane_id);
        }
        tab.get_layout_tree()
            .list_leaf_pane_ids()
            .first()
            .copied()
            .ok_or_else(|| Rejection::from_reason(RejectReason::TargetNotFound))
    }

    /// Confirm `pane_id` is in the client's **active tab** layout AND has a
    /// live registry record. The focused-pane default and a directional
    /// [`Command::FocusPane`] resolve through here. A pane in another tab,
    /// absent from the registry, or in a different session is rejected.
    pub(super) fn require_pane_in_active_tab(
        session: &Session,
        client_id: ClientId,
        pane_id: PaneId,
    ) -> Result<(), Rejection> {
        if session.panes.get_pane_record_by_id(pane_id).is_none() {
            return Err(Rejection::from_reason(RejectReason::TargetNotFound));
        }
        let client = Self::require_client(session, client_id)?;
        let tab = session
            .tabs
            .get(&client.get_active_tab_id())
            .ok_or_else(|| Rejection::from_reason(RejectReason::TargetNotFound))?;
        if tab.get_layout_tree().has_pane(pane_id) {
            Ok(())
        } else {
            Err(Rejection::from_reason_and_help(
                RejectReason::TargetNotFound,
                "pane not in the client's active tab",
            ))
        }
    }

    /// Resolve the [`Command::FocusPane`] target: the client whose focus moves
    /// and the pane, a tiled pane in any tab of the acting session or a
    /// floating pane of it. Validation and [`Self::handle_focus_pane`] both
    /// call this.
    ///
    /// The target client is the explicit `client` argument when set — it wins
    /// even over an in-session issuer, and one not attached to the acting
    /// session is [`RejectReason::TargetNotFound`], never a fallback to the
    /// issuer. With no explicit target the acting client decides
    /// ([`Self::resolve_acting_client`]).
    ///
    /// - [`FocusTarget::Pane`] naming a floating pane of the acting session
    ///   is [`ClientViewPaneTarget::Floating`], minimized for the client or not. A
    ///   client that cannot draw floating panes
    ///   ([`Session::can_client_draw_floating_panes`]) is
    ///   [`RejectReason::InvalidState`] `<pane> cannot be drawn on this
    ///   client`. A pane with no record in the session's registry is
    ///   [`RejectReason::TargetNotFound`] with the help ``pane pane-<uuid> is
    ///   not in session `work` `` ([`format_member_not_in_session_help`]).
    ///   Any other pane resolves to the tab whose layout holds it
    ///   ([`Session::find_tab_by_pane_id`]), the client's active tab or
    ///   another one. A pane that no tab holds is
    ///   [`RejectReason::TargetNotFound`] `pane is in no tab`.
    /// - [`FocusTarget::Direction`] with a floating pane focused resolves
    ///   geometrically from the pane that takes the client's input inside it,
    ///   over the client's view of that floating pane, and stays inside it.
    ///   With none focused, it resolves from the pane the client focused in
    ///   its active tab, over the client's view of the tab. Both go through
    ///   [`Self::find_directional_neighbor`]; no pane in that direction is
    ///   [`RejectReason::TargetNotFound`] `no pane in that direction`. No
    ///   focused pane in the active tab is [`RejectReason::TargetNotFound`]
    ///   `no focused pane`. In `[vim | htop]` with `htop` focused, `Left`
    ///   gives `vim`, and `Left` again is refused.
    /// - [`FocusTarget::NextFloatingPane`] and
    ///   [`FocusTarget::PreviousFloatingPane`] step through every floating pane
    ///   of the session, in the order the floating panes were created, from
    ///   the focused floating pane, wrapping at the ends. With no floating pane
    ///   focused, next is the first and previous the last. With floats `a`,
    ///   `b`, `c` created in that order and `c` focused, previous gives `b`,
    ///   then `a`, then `c`. The target pane is the first pane of the client's
    ///   focus history inside that floating pane
    ///   ([`Client::find_floating_pane_input_pane_id`]). No floating
    ///   pane is [`RejectReason::TargetNotFound`] `the session holds no
    ///   floating pane`; a client that cannot draw floating panes is
    ///   [`RejectReason::InvalidState`] `no floating pane can be drawn on this
    ///   client`.
    pub(super) fn resolve_focus_target(
        command_args: &FocusPaneArgs,
        command_source: &CommandSource,
        session: Option<&Session>,
    ) -> Result<ClientViewPaneTarget, Rejection> {
        let session = Self::require_session(session)?;
        let client_id = Self::resolve_view_client(command_args.client_id, command_source, session)?;
        let client = Self::require_client(session, client_id)?;
        let tiled_pane_id = match command_args.focus_target {
            FocusTarget::Pane(pane_id) if session.floating_set.has_pane(pane_id) => {
                Self::require_client_drawing_floating_panes(
                    session,
                    client,
                    &format!("{pane_id} cannot be drawn on this client"),
                )?;
                let (_, floating_pane) = Self::require_floating_pane_by_pane_id(session, pane_id)?;
                return Ok(ClientViewPaneTarget::Floating(FloatingPaneViewTarget {
                    session_id: session.session_id,
                    client_id,
                    floating_pane_id: floating_pane.get_floating_pane_id(),
                    pane_id,
                }));
            }
            FocusTarget::Pane(pane_id) => {
                if session.panes.get_pane_record_by_id(pane_id).is_none() {
                    return Err(build_member_not_in_session_rejection(
                        session,
                        SessionMemberId::Pane(pane_id),
                    ));
                }
                let pane_tab = session.find_tab_by_pane_id(pane_id).ok_or_else(|| {
                    Rejection::from_reason_and_help(
                        RejectReason::TargetNotFound,
                        "pane is in no tab",
                    )
                })?;
                return Ok(ClientViewPaneTarget::Tiled(ClientPaneTarget {
                    session_id: session.session_id,
                    client_id,
                    tab_id: pane_tab.get_tab_id(),
                    pane_id,
                }));
            }
            FocusTarget::Direction(direction) => {
                if let (Some(floating_pane_id), Some(input_pane_id)) = (
                    client.get_focused_floating_pane_id(),
                    client.find_focused_floating_pane_input_pane_id(),
                ) {
                    let neighbor_pane_id = Self::find_directional_neighbor(
                        session,
                        client_id,
                        LayoutAreaId::FloatingPane(floating_pane_id),
                        input_pane_id,
                        direction,
                    )?;
                    return Ok(ClientViewPaneTarget::Floating(FloatingPaneViewTarget {
                        session_id: session.session_id,
                        client_id,
                        floating_pane_id,
                        pane_id: neighbor_pane_id,
                    }));
                }
                let tab_focused_pane_id =
                    Self::resolve_active_tab_focused_pane(session, client_id)?;
                Self::find_directional_neighbor(
                    session,
                    client_id,
                    LayoutAreaId::Tab(client.get_active_tab_id()),
                    tab_focused_pane_id,
                    direction,
                )?
            }
            FocusTarget::NextFloatingPane | FocusTarget::PreviousFloatingPane => {
                let floating_panes = session.floating_set.list_floating_panes();
                let floating_pane_count = floating_panes.len();
                if floating_pane_count == 0 {
                    return Err(Rejection::from_reason_and_help(
                        RejectReason::TargetNotFound,
                        "the session holds no floating pane",
                    ));
                }
                Self::require_client_drawing_floating_panes(
                    session,
                    client,
                    "no floating pane can be drawn on this client",
                )?;
                let focused_floating_pane_index =
                    client
                        .get_focused_floating_pane_id()
                        .and_then(|focused_floating_pane_id| {
                            floating_panes.iter().position(|floating_pane| {
                                floating_pane.get_floating_pane_id() == focused_floating_pane_id
                            })
                        });
                let should_focus_next_floating_pane =
                    command_args.focus_target == FocusTarget::NextFloatingPane;
                let target_floating_pane_index =
                    match (focused_floating_pane_index, should_focus_next_floating_pane) {
                        (Some(focused_floating_pane_index), true) => {
                            (focused_floating_pane_index + 1) % floating_pane_count
                        }
                        (Some(focused_floating_pane_index), false) => {
                            (focused_floating_pane_index + floating_pane_count - 1)
                                % floating_pane_count
                        }
                        (None, true) => 0,
                        (None, false) => floating_pane_count - 1,
                    };
                let target_floating_pane_id =
                    floating_panes[target_floating_pane_index].get_floating_pane_id();
                let Some(target_pane_id) =
                    client.find_floating_pane_input_pane_id(target_floating_pane_id)
                else {
                    return Err(Rejection::from_reason(RejectReason::TargetGone));
                };
                return Ok(ClientViewPaneTarget::Floating(FloatingPaneViewTarget {
                    session_id: session.session_id,
                    client_id,
                    floating_pane_id: target_floating_pane_id,
                    pane_id: target_pane_id,
                }));
            }
        };
        Self::require_pane_in_active_tab(session, client_id, tiled_pane_id)?;
        Ok(ClientViewPaneTarget::Tiled(ClientPaneTarget {
            session_id: session.session_id,
            client_id,
            tab_id: client.get_active_tab_id(),
            pane_id: tiled_pane_id,
        }))
    }

    /// Confirm that `client` can draw floating panes
    /// ([`Session::can_client_draw_floating_panes`]). A client that cannot is
    /// [`RejectReason::InvalidState`] with `refusal_help`.
    pub(super) fn require_client_drawing_floating_panes(
        session: &Session,
        client: &Client,
        refusal_help: &str,
    ) -> Result<(), Rejection> {
        if session.can_client_draw_floating_panes(client) {
            return Ok(());
        }
        Err(Rejection::from_reason_and_help(
            RejectReason::InvalidState,
            refusal_help,
        ))
    }

    /// `client`'s view of the floating pane `floating_pane_id`. A client that
    /// holds no view of `floating_pane_id`, a floating pane that is not in its
    /// session, is [`RejectReason::TargetGone`].
    pub(super) fn require_floating_pane_view(
        client: &Client,
        floating_pane_id: FloatingPaneId,
    ) -> Result<&FloatingPaneView, Rejection> {
        client
            .get_floating_pane_view(floating_pane_id)
            .ok_or_else(|| Rejection::from_reason(RejectReason::TargetGone))
    }

    /// The nearest pane in `direction` from `source_pane_id`, over the
    /// client's own view of the layout tree `layout_area_id`: a tab
    /// ([`Session::compute_client_solve`]), or a floating pane
    /// ([`Session::compute_client_floating_pane_solve`]).
    ///
    /// A zoomed client's view holds one pane and yields no neighbor.
    /// Suppressed and zero-area panes are left out of the candidates; a
    /// collapsed stack member is a candidate at its header strip. Ranking is
    /// [`select_directional_neighbor`]: nearest facing edge, then largest
    /// perpendicular overlap, then screen position, then pane id. A tab no
    /// viewer contributes a pane area to is [`RejectReason::InvalidState`].
    /// No qualifying pane is [`RejectReason::TargetNotFound`].
    pub(super) fn find_directional_neighbor(
        session: &Session,
        client_id: ClientId,
        layout_area_id: LayoutAreaId,
        source_pane_id: PaneId,
        direction: Direction,
    ) -> Result<PaneId, Rejection> {
        let client = Self::require_client(session, client_id)?;
        let client_solve = match layout_area_id {
            LayoutAreaId::Tab(tab_id) => {
                if session.get_tab_size(tab_id).is_none() {
                    return Err(Rejection::from_reason(RejectReason::InvalidState));
                }
                session.compute_client_solve(client, tab_id)
            }
            LayoutAreaId::FloatingPane(floating_pane_id) => session
                .compute_client_floating_pane_solve(client, floating_pane_id)
                .map(Cow::Borrowed),
        }
        .ok_or_else(|| Rejection::from_reason(RejectReason::TargetNotFound))?;
        let source_pane_rect = client_solve
            .find_pane_rect(source_pane_id)
            .ok_or_else(|| Rejection::from_reason(RejectReason::TargetNotFound))?;
        let candidate_pane_rects: Vec<(PaneId, Rect)> = client_solve
            .pane_rects
            .iter()
            .copied()
            .filter(|&(pane_id, _)| {
                pane_id != source_pane_id && !client_solve.suppressed_pane_ids.contains(&pane_id)
            })
            .collect();
        select_directional_neighbor(source_pane_rect, &candidate_pane_rects, direction).ok_or_else(
            || {
                Rejection::from_reason_and_help(
                    RejectReason::TargetNotFound,
                    "no pane in that direction",
                )
            },
        )
    }

    /// Resolve the pane the client focused in its active tab. A client with no
    /// focused pane there is [`RejectReason::TargetNotFound`] `no focused
    /// pane`; a focus pointing outside the active tab is verified and rejected
    /// too, not assumed valid.
    pub(super) fn resolve_active_tab_focused_pane(
        session: &Session,
        client_id: ClientId,
    ) -> Result<PaneId, Rejection> {
        let client = Self::require_client(session, client_id)?;
        let focused_pane_id = client
            .get_focused_pane_id(client.get_active_tab_id())
            .ok_or_else(|| {
                Rejection::from_reason_and_help(RejectReason::TargetNotFound, "no focused pane")
            })?;
        Self::require_pane_in_active_tab(session, client_id, focused_pane_id)?;
        Ok(focused_pane_id)
    }

    /// Resolve an explicit tab target within the acting session, or the default
    /// tab when none is given. An in-session CLI defaults to the tab containing
    /// its command source `pane_id` (the command targets the command source pane's context, even
    /// if the client has since switched tabs); any other command source defaults to the
    /// live `active_tab_id` of the client the source names
    /// ([`CommandSource::get_target_client_id`]), else of the acting client
    /// ([`Self::resolve_view_client`]). With clients A and B attached,
    /// `koshi actions run core:close-tab --client <A>` closes A's active tab. Fails
    /// with [`RejectReason::TargetNotFound`] when there is no session context,
    /// with [`Self::resolve_tab_reference`]'s refusal of the named tab, and with
    /// [`RejectReason::InvalidState`]
    /// `<pane> is floating and belongs to no tab` when an in-session CLI's
    /// command source pane floats and no tab is named.
    pub(super) fn resolve_tab_or_active(
        &self,
        tab_reference: Option<&TabReference>,
        command_source: &CommandSource,
        session: Option<&Session>,
    ) -> Result<TabId, Rejection> {
        let session = Self::require_session(session)?;
        match tab_reference {
            Some(tab_reference) => Self::resolve_tab_reference(session, tab_reference),
            None => {
                if let CommandSource::InSessionCli { pane_id, .. } = command_source {
                    Self::require_live_source_pane(session, *pane_id)?;
                    return match Self::resolve_pane_layout_area_id(session, *pane_id) {
                        Ok(LayoutAreaId::Tab(tab_id)) => Ok(tab_id),
                        Ok(LayoutAreaId::FloatingPane(_)) => Err(Rejection::from_reason_and_help(
                            RejectReason::InvalidState,
                            &format!("{pane_id} is floating and belongs to no tab"),
                        )),
                        Err(_) => Err(Rejection::from_reason_and_help(
                            RejectReason::TargetNotFound,
                            "source pane not found in any tab",
                        )),
                    };
                }
                let client_id = Self::resolve_view_client(
                    command_source.get_target_client_id(),
                    command_source,
                    session,
                )?;
                let client = Self::require_client(session, client_id)?;
                let active_tab_id = client.get_active_tab_id();
                Self::require_tab(session, active_tab_id)?;
                Ok(active_tab_id)
            }
        }
    }

    /// The insertion at the `direction` side of the tab `tab_reference` names
    /// ([`Self::resolve_tab_reference`]), else of the tab a command acts in:
    /// the tab holding the issuing pane, for an in-session CLI in a tiled pane,
    /// else the active tab of the client the source names, else of the acting
    /// client ([`Self::resolve_view_client`]). The refusals of both pass
    /// through.
    pub(super) fn resolve_tab_side(
        &self,
        tab_reference: Option<&TabReference>,
        direction: Direction,
        command_source: &CommandSource,
        session: Option<&Session>,
    ) -> Result<TiledPlacementTarget, Rejection> {
        let session = Self::require_session(session)?;
        let issuing_tab_id = match command_source {
            CommandSource::InSessionCli { pane_id, .. } => session
                .find_tab_by_pane_id(*pane_id)
                .map(|tab| tab.get_tab_id()),
            _ => None,
        };
        let destination_tab_id = match (tab_reference, issuing_tab_id) {
            (Some(tab_reference), _) => Self::resolve_tab_reference(session, tab_reference)?,
            (None, Some(issuing_tab_id)) => issuing_tab_id,
            (None, None) => {
                let client_id = Self::resolve_view_client(
                    command_source.get_target_client_id(),
                    command_source,
                    session,
                )?;
                Self::require_client(session, client_id)?.get_active_tab_id()
            }
        };
        Ok(TiledPlacementTarget::Split {
            destination_tab_id,
            anchor: PanePlacementAnchor::Tab,
            direction,
        })
    }

    /// Resolve the client a new tab or a new pane is made for:
    /// `None` when the command names no client and no client is attached to
    /// `session`, else [`Self::resolve_view_client`].
    pub(super) fn resolve_designated_client(
        explicit_client_id: Option<ClientId>,
        command_source: &CommandSource,
        session: &Session,
    ) -> Result<Option<ClientId>, Rejection> {
        if explicit_client_id.is_none() && !session.clients.has_clients() {
            return Ok(None);
        }
        Self::resolve_view_client(explicit_client_id, command_source, session).map(Some)
    }

    /// The pane that stands in for a focused pane while no client is attached
    /// to `session`: the anchor pane ([`Self::resolve_tab_anchor_pane_id`]) of
    /// the tab the next client opens on ([`Session::find_starting_tab_id`]).
    /// [`RejectReason::TargetNotFound`] for a session with no tab.
    fn resolve_unattended_pane_id(session: &Session) -> Result<(TabId, PaneId), Rejection> {
        let starting_tab_id = session
            .find_starting_tab_id()
            .ok_or_else(|| Rejection::from_reason(RejectReason::TargetNotFound))?;
        let anchor_pane_id = Self::resolve_tab_anchor_pane_id(session, starting_tab_id)?;
        Ok((starting_tab_id, anchor_pane_id))
    }

    /// Resolve the client a tab-view command acts for: the explicit `client`
    /// argument when set — it wins even over an in-session issuer, and one not
    /// attached to the acting session is [`RejectReason::TargetNotFound`] with
    /// the help ``client client-<uuid> is not attached to session `work` ``
    /// ([`format_member_not_in_session_help`]), never a fallback to the
    /// issuer. With no explicit target the acting
    /// client decides ([`Self::resolve_acting_client`]).
    pub(super) fn resolve_view_client(
        explicit_client_id: Option<ClientId>,
        command_source: &CommandSource,
        session: &Session,
    ) -> Result<ClientId, Rejection> {
        match explicit_client_id {
            Some(client_id) => {
                if session.clients.get_client_by_id(client_id).is_none() {
                    return Err(build_member_not_in_session_rejection(
                        session,
                        SessionMemberId::Client(client_id),
                    ));
                }
                Ok(client_id)
            }
            None => Self::resolve_acting_client(command_source, session),
        }
    }

    /// Resolve the [`Command::NewTab`] target: the session the tab joins, the
    /// client that switches onto it ([`Self::resolve_designated_client`]), the
    /// pane area of that client, else the session's
    /// [`last_pane_area`](Session::last_pane_area), and the pane whose working
    /// directory the tab opens in. A client reporting [`PaneArea::Starving`]
    /// is [`Self::build_no_tab_room_rejection`]. Validation and
    /// [`Self::handle_new_tab`] both call it.
    pub(super) fn resolve_new_tab_target(
        command_args: &NewTabArgs,
        command_source: &CommandSource,
        session: Option<&Session>,
    ) -> Result<NewTabTarget, Rejection> {
        let session = Self::require_session(session)?;
        let client_id =
            Self::resolve_designated_client(command_args.client_id, command_source, session)?;
        let (pane_area, working_directory_pane_id) = match client_id {
            Some(client_id) => {
                let client = Self::require_client(session, client_id)?;
                let pane_area = client
                    .get_pane_area()
                    .ok_or_else(Self::build_no_tab_room_rejection)?;
                (pane_area, client.get_active_focused_pane_id())
            }
            None => (
                session.last_pane_area,
                Self::find_unattended_working_directory_pane_id(command_source, session),
            ),
        };
        Ok(NewTabTarget {
            session_id: session.session_id,
            client_id,
            pane_area,
            working_directory_pane_id,
        })
    }

    /// The refusal of a new tab whose pane area holds no pane.
    pub(super) fn build_no_tab_room_rejection() -> Rejection {
        Rejection::from_reason_and_help(RejectReason::MinimumSize, "not enough space for a new tab")
    }

    /// The pane whose working directory a new tab or a new floating pane opens
    /// in while no client is attached to `session`: the issuing pane of an
    /// in-session CLI, else the pane [`Self::resolve_unattended_pane_id`]
    /// gives.
    fn find_unattended_working_directory_pane_id(
        command_source: &CommandSource,
        session: &Session,
    ) -> Option<PaneId> {
        match command_source {
            CommandSource::InSessionCli { pane_id, .. } => Some(*pane_id),
            _ => Self::resolve_unattended_pane_id(session)
                .ok()
                .map(|(_, pane_id)| pane_id),
        }
    }

    /// Resolve the [`Command::TogglePaneFullscreen`] target: the pane the zoom
    /// fills the view with and the client whose own view flips. Validation and
    /// [`Self::handle_toggle_pane_fullscreen`] both call it.
    ///
    /// Both halves go through the target client the command source names
    /// ([`CommandSource::get_target_client_id`]), so the pane is the one that client
    /// is looking at. `requested_pane_id` names another pane in place of it.
    /// Against a session with clients A and B,
    /// `koshi toggle-pane-fullscreen --client <B>` zooms B's focused pane on
    /// B's screen and leaves A tiled. A named client not attached to the acting
    /// session is [`RejectReason::TargetNotFound`]. A pane inside a floating
    /// pane zooms inside that floating pane: the pane an in-session CLI was
    /// issued from there, else the pane that takes the client's input inside
    /// its focused floating pane. A client that cannot draw floating panes
    /// ([`Session::can_client_draw_floating_panes`]) is
    /// [`RejectReason::InvalidState`] `<pane> cannot be drawn on this client`.
    /// An in-session CLI issued from a tiled pane resolves that pane, also
    /// while its client's input is on a floating pane.
    pub(super) fn resolve_fullscreen_target(
        &self,
        requested_pane_id: Option<PaneId>,
        command_source: &CommandSource,
        session: Option<&Session>,
    ) -> Result<ClientViewPaneTarget, Rejection> {
        let pane_target = self.resolve_pane_target(
            requested_pane_id,
            command_source.get_target_client_id(),
            command_source,
            session,
        )?;
        let session = Self::require_session(session)?;
        let client_id = Self::resolve_view_client(
            command_source.get_target_client_id(),
            command_source,
            session,
        )?;
        match pane_target.layout_area_id {
            LayoutAreaId::Tab(tab_id) => Ok(ClientViewPaneTarget::Tiled(ClientPaneTarget {
                session_id: pane_target.session_id,
                client_id,
                tab_id,
                pane_id: pane_target.pane_id,
            })),
            LayoutAreaId::FloatingPane(floating_pane_id) => {
                let client = Self::require_client(session, client_id)?;
                Self::require_floating_pane_view(client, floating_pane_id)?;
                Self::require_client_drawing_floating_panes(
                    session,
                    client,
                    &format!("{} cannot be drawn on this client", pane_target.pane_id),
                )?;
                Ok(ClientViewPaneTarget::Floating(FloatingPaneViewTarget {
                    session_id: pane_target.session_id,
                    client_id,
                    floating_pane_id,
                    pane_id: pane_target.pane_id,
                }))
            }
        }
    }

    /// Resolve the [`Command::FocusTab`] target: the client whose view
    /// switches ([`Self::resolve_view_client`]) and the concrete tab the
    /// target names — an id or a name that names no tab of the session is
    /// [`Self::resolve_tab_reference`]'s refusal, an index past the last tab is
    /// [`Self::require_tab_index`]'s refusal, and `Next`/`Previous` step
    /// from the *target* client's active tab, wrapping at the ends. Validation
    /// and [`Self::handle_focus_tab`] both call it.
    pub(super) fn resolve_focus_tab_target(
        command_args: &FocusTabArgs,
        command_source: &CommandSource,
        session: Option<&Session>,
    ) -> Result<FocusTabTarget, Rejection> {
        let session = Self::require_session(session)?;
        let client_id = Self::resolve_view_client(command_args.client_id, command_source, session)?;
        let client = Self::require_client(session, client_id)?;
        let tab_target = match &command_args.focus_target {
            TabTarget::Tab(tab_reference) => {
                tab_ops::TabTarget::Id(Self::resolve_tab_reference(session, tab_reference)?)
            }
            TabTarget::Index(tab_index) => {
                Self::require_tab_index(session, *tab_index)?;
                tab_ops::TabTarget::Index(*tab_index)
            }
            TabTarget::Next => tab_ops::TabTarget::Next,
            TabTarget::Previous => tab_ops::TabTarget::Previous,
        };
        let tab_id = tab_ops::resolve_tab_target(session, client.get_active_tab_id(), tab_target)
            .ok_or_else(|| Rejection::from_reason(RejectReason::TargetNotFound))?;
        Ok(FocusTabTarget {
            session_id: session.session_id,
            client_id,
            tab_id,
        })
    }

    /// The acting session, or [`RejectReason::TargetNotFound`] when a
    /// session-scoped command has no session context to resolve within.
    pub(super) fn require_session(session: Option<&Session>) -> Result<&Session, Rejection> {
        session.ok_or_else(|| {
            Rejection::from_reason_and_help(RejectReason::TargetNotFound, "no session context")
        })
    }

    /// The client `client_id` names in `session`, or
    /// [`RejectReason::SourceClientStale`] when no client of that id is
    /// attached there.
    pub(super) fn require_client(
        session: &Session,
        client_id: ClientId,
    ) -> Result<&Client, Rejection> {
        session
            .clients
            .get_client_by_id(client_id)
            .ok_or_else(|| Rejection::from_reason(RejectReason::SourceClientStale))
    }

    /// The client `client_id` names in `session`, borrowed for a change, or
    /// [`RejectReason::SourceClientStale`] when no client of that id is
    /// attached there.
    pub(super) fn require_client_mut(
        session: &mut Session,
        client_id: ClientId,
    ) -> Result<&mut Client, Rejection> {
        session
            .clients
            .get_client_mut_by_id(client_id)
            .ok_or_else(|| Rejection::from_reason(RejectReason::SourceClientStale))
    }

    /// The floating pane `floating_pane_id` of `session`.
    /// [`RejectReason::TargetGone`] when `session` holds no
    /// `floating_pane_id`.
    pub(super) fn require_floating_pane_by_id(
        session: &Session,
        floating_pane_id: FloatingPaneId,
    ) -> Result<&FloatingPane, Rejection> {
        session
            .floating_set
            .find_floating_pane_by_id(floating_pane_id)
            .map(|(_, floating_pane)| floating_pane)
            .ok_or_else(|| Rejection::from_reason(RejectReason::TargetGone))
    }

    /// The floating pane of `session` that holds `pane_id`, with its index in
    /// the order the floating panes were created, which is its cascade index.
    /// [`RejectReason::TargetNotFound`] when no floating pane of `session`
    /// holds `pane_id`.
    pub(super) fn require_floating_pane_by_pane_id(
        session: &Session,
        pane_id: PaneId,
    ) -> Result<(usize, &FloatingPane), Rejection> {
        session
            .floating_set
            .find_floating_pane_by_pane_id(pane_id)
            .ok_or_else(|| Rejection::from_reason(RejectReason::TargetNotFound))
    }

    /// The tab `tab_id` of `session`. A tab `session` does not hold is
    /// [`RejectReason::TargetNotFound`] with the help
    /// [`format_member_not_in_session_help`] gives, such as ``tab tab-<uuid>
    /// is not in session `work` ``.
    pub(super) fn require_tab(session: &Session, tab_id: TabId) -> Result<&Tab, Rejection> {
        session.tabs.get(&tab_id).ok_or_else(|| {
            build_member_not_in_session_rejection(session, SessionMemberId::Tab(tab_id))
        })
    }

    /// The tab of `session` that `tab_reference` names: the id of a tab the
    /// session holds, or the display name of exactly one of its tabs.
    ///
    /// An id the session does not hold is [`Self::require_tab`]'s refusal. A
    /// name of no tab is [`RejectReason::TargetNotFound`] with the help ``no
    /// tab named `logs` in session `work` ``. A name of several tabs is
    /// [`RejectReason::TargetAmbiguous`], and its help lists their ids in tab
    /// order: ``several tabs are named `logs` in session `work`: tab-<uuid>,
    /// tab-<uuid>; use the tab id``.
    pub(super) fn resolve_tab_reference(
        session: &Session,
        tab_reference: &TabReference,
    ) -> Result<TabId, Rejection> {
        let tab_name = match tab_reference {
            TabReference::TabId(tab_id) => {
                return Self::require_tab(session, *tab_id).map(Tab::get_tab_id);
            }
            TabReference::TabName(tab_name) => tab_name,
        };
        let mut matching_tabs: Vec<&Tab> = session
            .tabs
            .values()
            .filter(|tab| tab.get_tab_name() == tab_name)
            .collect();
        matching_tabs.sort_by_key(|tab| tab.get_tab_index());
        let session_name = &session.session_name;
        match matching_tabs.as_slice() {
            [only_tab] => Ok(only_tab.get_tab_id()),
            [] => Err(Rejection::from_reason_and_help(
                RejectReason::TargetNotFound,
                &format!("no tab named `{tab_name}` in session `{session_name}`"),
            )),
            several_tabs => {
                let tab_ids_text = several_tabs
                    .iter()
                    .map(|tab| tab.get_tab_id().to_string())
                    .collect::<Vec<String>>()
                    .join(", ");
                Err(Rejection::from_reason_and_help(
                    RejectReason::TargetAmbiguous,
                    &format!(
                        "several tabs are named `{tab_name}` in session `{session_name}`: \
                         {tab_ids_text}; use the tab id"
                    ),
                ))
            }
        }
    }

    /// Confirm a tab sits at display position `tab_index` in `session`, whose
    /// tabs hold the positions `0` to `session.tabs.len() - 1`.
    ///
    /// [`RejectReason::TargetNotFound`] when `tab_index` is past the last tab,
    /// with a help naming the session's tab count and the `--index` values it
    /// takes. Session `work` with 3 tabs gives ``session `work` has 3 tabs;
    /// --index takes 0 to 2``, with 1 tab ``session `work` has 1 tab; --index
    /// takes 0``, and with no tab ``session `work` has no tab``.
    pub(super) fn require_tab_index(session: &Session, tab_index: usize) -> Result<(), Rejection> {
        let tab_count = session.tabs.len();
        if tab_index < tab_count {
            return Ok(());
        }
        let session_name = &session.session_name;
        let tab_index_help = match tab_count {
            0 => format!("session `{session_name}` has no tab"),
            1 => format!("session `{session_name}` has 1 tab; --index takes 0"),
            _ => format!(
                "session `{session_name}` has {tab_count} tabs; --index takes 0 to {}",
                tab_count - 1
            ),
        };
        Err(Rejection::from_reason_and_help(
            RejectReason::TargetNotFound,
            &tab_index_help,
        ))
    }

    /// Whether `session` is shutting down (`Stopping`/`Stopped`) and so accepts
    /// no mutations.
    pub(super) fn is_winding_down(session: &Session) -> bool {
        matches!(
            session.get_lifecycle(),
            SessionLifecycle::Stopping | SessionLifecycle::Stopped
        )
    }
}

/// [`RejectReason::TargetNotFound`] with the help
/// [`format_member_not_in_session_help`] gives for `member_id` and the name of
/// `session`: ``pane pane-<uuid> is not in session `work` `` for a pane that
/// session `work` does not hold.
fn build_member_not_in_session_rejection(
    session: &Session,
    member_id: SessionMemberId,
) -> Rejection {
    Rejection::from_reason_and_help(
        RejectReason::TargetNotFound,
        &format_member_not_in_session_help(member_id, &session.session_name),
    )
}

/// Confirm that every pane named by a placement anchor belongs to the selected
/// destination tab. The layout planner performs the complete group-shape check
/// before installation.
fn validate_placement_anchor(
    session: &Session,
    tab_id: TabId,
    anchor: &PanePlacementAnchor,
) -> Result<(), Rejection> {
    let tab = session
        .tabs
        .get(&tab_id)
        .ok_or_else(|| Rejection::from_reason(RejectReason::TargetNotFound))?;
    let layout_tree = tab.get_layout_tree();
    match anchor {
        PanePlacementAnchor::Pane(pane_id) => {
            if layout_tree.has_pane(*pane_id) {
                Ok(())
            } else {
                Err(Rejection::from_reason(RejectReason::TargetNotFound))
            }
        }
        PanePlacementAnchor::Group(pane_ids) => {
            let mut unique_pane_ids = HashSet::with_capacity(pane_ids.len());
            if pane_ids.is_empty()
                || pane_ids.iter().any(|pane_id| {
                    !unique_pane_ids.insert(*pane_id) || !layout_tree.has_pane(*pane_id)
                })
            {
                return Err(Rejection::from_reason(RejectReason::TargetNotFound));
            }
            Ok(())
        }
        PanePlacementAnchor::Tab => Ok(()),
    }
}
