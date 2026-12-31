//! Client lock mode: the modal input state of one attached client.
//!
//! [`LockMode`] is the interaction mode a single client is in — whether
//! keystrokes drive the focused pane, are held verbatim for the pane, or are
//! interpreted by one of Koshi's modal layers (pane placement, the pane move
//! chooser, floating pane move, the floating pane tray, the notification
//! center, the prompt cards, the keybinding hint popup).
//! It is client-scoped: two clients attached to the same session hold
//! independent modes. The command layer's `SetLockMode` carries a `bool` and
//! moves a client only into or out of [`LockMode::Locked`].

use serde::{Deserialize, Serialize};

/// The modal input state of one client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum LockMode {
    /// Default mode: keys the `normal` keymap binds fire; every other key goes
    /// to the focused pane.
    #[default]
    Normal,
    /// Keys the `locked` keymap binds fire; every other key passes verbatim to
    /// the focused pane.
    Locked,
    /// Pane placement mode, opened by `core:begin-pane-placement`.
    ///
    /// - The placement actions own the keyboard. The viewer overlays the mode
    ///   on Normal or Locked without changing the stored base mode.
    /// - Picking a target changes only this viewer's preview. A mouse pickup
    ///   also sends `FocusPane` for the picked pane.
    /// - Enter or a mouse drop sends
    ///   [`Command::PlacePane`](crate::command::Command::PlacePane), the only
    ///   command that changes the layout. Esc sends nothing.
    PanePlacement,
    /// The pane move chooser, opened by `core:begin-pane-placement` while the
    /// viewer draws at least one floating pane that it did not pin.
    ///
    /// - The viewer overlays the mode on Normal or Locked without changing the
    ///   stored base mode, as it does pane placement mode.
    /// - `core:begin-tiled-pane-placement` opens pane placement mode,
    ///   `core:begin-floating-pane-move` opens floating pane move mode, and
    ///   `core:confirm-pane-move-choice` opens the one for the kind of the
    ///   focused pane. `core:cancel-pane-move-choice` returns to the base mode.
    /// - Opening floating pane move mode sends `FocusPane` for the pane that
    ///   mode selects. Opening pane placement mode reads its preview. The
    ///   chooser itself sends no command.
    PaneMoveChoice,
    /// Floating pane move mode, opened by `core:begin-floating-pane-move`.
    ///
    /// - The viewer overlays the mode on Normal or Locked without changing the
    ///   stored base mode.
    /// - Moving and selecting a floating pane changes only this viewer's
    ///   drawing. Selecting a pane also sends `FocusPane` for it.
    /// - `core:confirm-floating-pane-move` or a mouse release sends
    ///   [`Command::MoveFloatingPane`](crate::command::Command::MoveFloatingPane),
    ///   the only command that moves the pane. Esc sends nothing.
    FloatingPaneMove,
    /// The floating pane tray, opened by `core:toggle-floating-pane-tray` or a
    /// click on the tabline's tray button `⧉`.
    ///
    /// - The viewer overlays the mode on Normal or Locked without changing the
    ///   stored base mode. Opening and closing the tray sends no command.
    /// - `core:activate-selected-tray-tile` sends
    ///   [`Command::ToggleFloatingPaneMinimized`](crate::command::Command::ToggleFloatingPaneMinimized)
    ///   for the selected tile's pane, and
    ///   `core:toggle-minimize-all-floating-panes` sends
    ///   [`Command::ToggleAllFloatingPanesMinimized`](crate::command::Command::ToggleAllFloatingPanesMinimized).
    ///   The tray stays open after each. On the `+ new` tile,
    ///   `core:activate-selected-tray-tile` ends the mode and sends the
    ///   [`Command::NewPane`](crate::command::Command::NewPane) that creates a
    ///   floating pane.
    /// - `core:close-floating-pane-tray` sends nothing and ends the mode.
    FloatingPaneTray,
    /// The notification center, opened by `core:toggle-notification-center`
    /// or a click on the tabline's notification button `●`, while it is
    /// open.
    ///
    /// - The viewer overlays the mode on Normal or Locked without changing the
    ///   stored base mode. The center's actions send no command, except
    ///   `core:open-selected-notification`, which closes the center and
    ///   focuses the selected card's pane. On a card about no pane the session
    ///   holds, it does nothing.
    /// - `core:select-newer-notification` and
    ///   `core:select-older-notification` select the card above or below the
    ///   selected one. `core:dismiss-selected-notification` removes the
    ///   selected card's entry, and does nothing on a card that asks a
    ///   question. `core:accept-selected-question` gives the first answer of
    ///   the question the selected card asks, and
    ///   `core:deny-selected-question` its last answer.
    ///   `core:save-selected-download` and `core:deny-selected-download`
    ///   answer the download offer the selected card asks about. Each answer
    ///   removes the card's entry; on a card that does not ask, these four
    ///   do nothing. `core:clear-notifications` removes every entry but the
    ///   entries that ask a question from this viewer's center.
    ///   `core:undo-notification-clear` puts back what the last clear removed.
    /// - `core:close-notification-center` and
    ///   `core:toggle-notification-center` close the center and end the mode.
    /// - A press outside the center closes it and ends the mode.
    NotificationCenter,
    /// The list of the sessions of every machine, opened by
    /// `core:toggle-session-list` or a click on the tabline's session name,
    /// while it is open.
    ///
    /// - The viewer overlays the mode on Normal or Locked without changing the
    ///   stored base mode. Opening the list and reading it send the session
    ///   nothing.
    /// - `core:select-previous-session-list-row` and
    ///   `core:select-next-session-list-row` move the selection.
    ///   `core:open-selected-session-list-row` moves this terminal to the
    ///   selected session or tab, or starts a session on the machine of a
    ///   selected `+ new session` row.
    ///   `core:start-session-from-list` starts a session on the machine of the
    ///   selected row. `core:reload-session-list` reads every machine again.
    /// - `core:find-in-session-list` starts the find: each character typed
    ///   after it filters the rows, `Backspace` removes one, and `Esc` clears
    ///   the text and ends the find.
    /// - `core:close-session-list` and `core:toggle-session-list` close the
    ///   list and end the mode.
    /// - A key that no binding of this mode starts does nothing, and no pane
    ///   gets it. A press outside the list closes it, then acts as it does
    ///   with no list.
    SessionList,
    /// The file upload question card, shown when a drop of files is pasted
    /// with `ask-before-upload #true`, or when the paste cannot be classified
    /// in time.
    ///
    /// - The viewer overlays the mode on Normal or Locked without changing the
    ///   stored base mode.
    /// - `core:upload-pasted-files` uploads the files and pastes their paths
    ///   on the session machine. `core:paste-pasted-text` pastes the text as
    ///   it was pasted and ends the mode.
    /// - Every other key, binding and paste is held, and reaches the pane after
    ///   the paste that ends the card.
    FileUploadQuestion,
    /// The file upload progress card, shown while an upload's bytes move.
    ///
    /// - The viewer overlays the mode on Normal or Locked without changing the
    ///   stored base mode.
    /// - `core:stop-file-upload` stops the upload, pastes nothing, drops the
    ///   held input and ends the mode.
    /// - Every other key, binding and paste is held, and reaches the pane after
    ///   the rewritten paste.
    FileUploadProgress,
    /// The send-Enter question card, shown when an Enter or a paste with a line
    /// break is typed after typed input did not reach the session.
    ///
    /// - The viewer overlays the mode on Normal or Locked without changing the
    ///   stored base mode.
    /// - `core:send-enter` sends the withheld Enter or paste to the pane, and
    ///   `core:cancel-enter` drops it. Each one ends the mode.
    /// - Every other key, binding and paste drops the withheld input, ends the
    ///   mode, and then acts as it does in the base mode.
    SendEnterQuestion,
    /// The keybinding hint popup, opened by `core:toggle-keybinding-hint-popup`
    /// from every mode, while it is open.
    ///
    /// - The viewer overlays the mode on every other mode without changing it.
    ///   Closing the popup gives the keyboard back to that mode. The popup's
    ///   actions send no command.
    /// - `core:scroll-keybinding-hint-popup-up`, `-down`, `-page-up` and
    ///   `-page-down` scroll the popup.
    /// - `core:close-keybinding-hint-popup` and
    ///   `core:toggle-keybinding-hint-popup` close the popup and end the mode.
    /// - A key that no binding of this mode starts closes the popup, and no
    ///   pane gets it: `q` closes the popup and types nothing. A paste closes
    ///   it the same way, and no pane gets the text.
    /// - A press outside the popup closes it, then acts as it does with no
    ///   popup.
    KeybindingHintPopup,
}

impl LockMode {
    /// Whether input that binds nothing reaches the pane in this mode.
    /// `Normal` and `Locked` pass what they do not bind; the modal layers
    /// (`PanePlacement`, `PaneMoveChoice`, `FloatingPaneMove`,
    /// `FloatingPaneTray`, `NotificationCenter`, `SessionList`, `FileUploadQuestion`,
    /// `FileUploadProgress`, `SendEnterQuestion`,
    /// `KeybindingHintPopup`) own the keyboard while they are held and pass it
    /// to no pane.
    #[must_use]
    pub fn should_pass_unbound_input_to_pane(self) -> bool {
        matches!(self, LockMode::Normal | LockMode::Locked)
    }

    /// Every built-in mode, in declaration order.
    pub const ALL: [LockMode; 12] = [
        LockMode::Normal,
        LockMode::Locked,
        LockMode::PanePlacement,
        LockMode::PaneMoveChoice,
        LockMode::FloatingPaneMove,
        LockMode::FloatingPaneTray,
        LockMode::NotificationCenter,
        LockMode::SessionList,
        LockMode::FileUploadQuestion,
        LockMode::FileUploadProgress,
        LockMode::SendEnterQuestion,
        LockMode::KeybindingHintPopup,
    ];

    /// The mode's canonical keymap name — the string the keybinding config
    /// groups a mode's bindings under (`modes.normal`, `modes.locked`, …).
    #[must_use]
    pub fn get_keymap_name(self) -> &'static str {
        match self {
            LockMode::Normal => "normal",
            LockMode::Locked => "locked",
            LockMode::PanePlacement => "pane-placement",
            LockMode::PaneMoveChoice => "pane-move-choice",
            LockMode::FloatingPaneMove => "floating-pane-move",
            LockMode::FloatingPaneTray => "floating-pane-tray",
            LockMode::NotificationCenter => "notification-center",
            LockMode::SessionList => "session-list",
            LockMode::FileUploadQuestion => "file-upload-question",
            LockMode::FileUploadProgress => "file-upload-progress",
            LockMode::SendEnterQuestion => "send-enter-question",
            LockMode::KeybindingHintPopup => "keybinding-hint-popup",
        }
    }
}

#[cfg(test)]
mod tests;
