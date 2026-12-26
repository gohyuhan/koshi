//! The viewer's keybinding hint popup: opening and closing it, the rows it
//! lists, its scroll, and the mouse events it takes.
//!
//! The popup is this viewer's alone. While it is open, the session hears only
//! that this viewer keeps its keys in a local input mode
//! (`SetViewerLocalInputMode`), so no other client shows this viewer typing
//! in a pane. It lists the keys of the mode under it first, then the keys of
//! every other mode ([`build_keybinding_hint_popup_content`]), in rows that
//! fit its text width. Opened while a key sequence is open, it shows the keys
//! that continue the sequence first. It stays open while the lock mode changes, the link to
//! the session drops, and the outer terminal loses focus. A key it binds
//! nothing to and a paste close it, and no pane gets them. A press outside it
//! closes it, and then acts in the mode under it.

use std::sync::Arc;

use koshi_core::action::KeybindingHintPopupScrollStep;
use koshi_core::lock::LockMode;
use koshi_core::mouse::{MouseButton, MouseInput, MouseKind, ScrollDirection};
use koshi_renderer::keybinding_hint_popup::{
    build_keybinding_hint_popup_content, compute_keybinding_hint_popup_text_column_count,
    find_keybinding_hint_popup_layout, KeybindingHintPopupContent, KeybindingHintPopupLayout,
};
use koshi_renderer::snapshot::{KeybindingHintPopup, KeymapHints, MouseFrame, RenderSnapshot};
use koshi_renderer::{resolve_hit_region, HitRegion};

use crate::mouse::MouseAction;
use crate::{is_focused_pane_floating, Client};

#[cfg(test)]
mod tests;

/// The open popup: its scroll, its rows, and the inputs it built them from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct KeybindingHintPopupState {
    /// The row of `content` that the popup asks to show on its first body
    /// row. A frame shows at most the row that puts the last row of
    /// `content` on the last body row
    /// ([`find_shown_keybinding_hint_popup`](Client::find_shown_keybinding_hint_popup)).
    first_shown_row_index: usize,
    /// The rows the popup lists, built for `hint_selection` in rows
    /// `text_column_count` cells wide.
    content: Arc<KeybindingHintPopupContent>,
    /// The text width `content` was built for: the widest text the popup takes
    /// on the viewport ([`compute_keybinding_hint_popup_text_column_count`]).
    text_column_count: u16,
    /// The inputs that selected the hint data `content` lists.
    hint_selection: PopupHintSelection,
}

/// The inputs that select the hint data the popup lists from the viewer's
/// keymap catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PopupHintSelection {
    /// The mode under the popup, listed first
    /// ([`get_input_mode_under_keybinding_hint_popup`](Client::get_input_mode_under_keybinding_hint_popup)).
    under_popup_lock_mode: LockMode,
    /// Whether mouse selection is on: `Mouse Select` then reads
    /// `Mouse Unselect`.
    is_mouse_selection_enabled: bool,
    /// Whether the focused pane is floating: `Move Pane` then reads
    /// `Move Floating Pane`.
    is_focused_pane_floating: bool,
}

impl Client {
    /// Close the popup when it is open, and open it
    /// ([`open_keybinding_hint_popup`](Self::open_keybinding_hint_popup))
    /// when it is closed. Sends nothing.
    pub(crate) fn toggle_keybinding_hint_popup(&mut self, is_focused_pane_floating: bool) {
        if self.keybinding_hint_popup.is_some() {
            self.close_keybinding_hint_popup();
        } else {
            self.open_keybinding_hint_popup(is_focused_pane_floating);
        }
    }

    /// Open the popup with the rows of every mode as the hint bar lists them
    /// while the focused pane is floating or not (`is_focused_pane_floating`),
    /// in the popup's text width on the viewport. It drops an open key
    /// sequence and every gesture a held button drives
    /// ([`end_held_mouse_gestures`](Self::end_held_mouse_gestures)).
    ///
    /// With a key sequence open, the popup opens scrolled to the section of
    /// the keys that continue the sequence in the mode that resolves it
    /// ([`resolve_key_sequence_mode`](Self::resolve_key_sequence_mode)), and
    /// else to its first row. Example: `<A-/>` after `<C-p>` in normal mode
    /// opens the popup on `Normal › Ctrl+p PANE`.
    ///
    /// Opens nothing when the viewport has no room for the popup
    /// ([`compute_keybinding_hint_popup_text_column_count`]): a `12x30`
    /// viewport opens nothing.
    pub(crate) fn open_keybinding_hint_popup(&mut self, is_focused_pane_floating: bool) {
        let Some(text_column_count) =
            compute_keybinding_hint_popup_text_column_count(self.viewport_size)
        else {
            return;
        };
        let hint_selection = self.build_popup_hint_selection(is_focused_pane_floating);
        let content = self.build_popup_content(hint_selection, text_column_count);
        let first_shown_row_index = self
            .pending_key_sequence
            .take()
            .and_then(|pending_key_sequence| {
                let held_chords = pending_key_sequence.sequence.list_chords();
                let key_resolution_mode = self.resolve_key_sequence_mode(held_chords[0]);
                content.find_prefix_section_row_index(
                    key_resolution_mode.get_keymap_name(),
                    held_chords,
                )
            })
            .unwrap_or(0);
        self.end_held_mouse_gestures();
        self.keybinding_hint_popup = Some(KeybindingHintPopupState {
            first_shown_row_index,
            content: Arc::new(content),
            text_column_count,
            hint_selection,
        });
    }

    /// Close the popup and drop an open key sequence, and return `true`.
    /// Returns `false`, changing nothing, while the popup is closed.
    pub(crate) fn close_keybinding_hint_popup(&mut self) -> bool {
        if self.keybinding_hint_popup.take().is_none() {
            return false;
        }
        self.pending_key_sequence = None;
        true
    }

    /// Fit the open popup to the viewport size `self.viewport_size`: close it
    /// when the viewport has no room for it, and build its rows again for the
    /// widest text the popup takes on the viewport
    /// ([`compute_keybinding_hint_popup_text_column_count`]) when they were
    /// built for another width. Does nothing while the popup is closed.
    ///
    /// Example: a resize from `80x24` to `20x24` builds the rows again in 12
    /// cells: the key column takes 4 cells, and `Ctrl+p` then takes two rows,
    /// `Ctrl` and `+p`.
    pub(crate) fn fit_keybinding_hint_popup_to_viewport(&mut self) {
        let Some(text_column_count) =
            compute_keybinding_hint_popup_text_column_count(self.viewport_size)
        else {
            self.close_keybinding_hint_popup();
            return;
        };
        let Some(hint_selection) = self
            .keybinding_hint_popup
            .as_ref()
            .filter(|keybinding_hint_popup| {
                keybinding_hint_popup.text_column_count != text_column_count
            })
            .map(|keybinding_hint_popup| keybinding_hint_popup.hint_selection)
        else {
            return;
        };
        let content = Arc::new(self.build_popup_content(hint_selection, text_column_count));
        if let Some(keybinding_hint_popup) = self.keybinding_hint_popup.as_mut() {
            keybinding_hint_popup.content = content;
            keybinding_hint_popup.text_column_count = text_column_count;
        }
    }

    /// Move the popup's first shown row by `scroll_step`: `RowUp` and
    /// `RowDown` by one row, `PageUp` and `PageDown` by the body's row count.
    /// Does nothing while the popup is closed.
    ///
    /// In a body of 6 rows over 20 rows, `PageDown` from row `0` shows row
    /// `6` first, a second `PageDown` shows row `12`, and a third shows row
    /// `14`, the last first row.
    pub(crate) fn scroll_keybinding_hint_popup(
        &mut self,
        scroll_step: KeybindingHintPopupScrollStep,
    ) {
        let Some(body_row_count) = self
            .find_keybinding_hint_popup_layout()
            .map(|popup_layout| usize::from(popup_layout.body_rect.size.row_count))
        else {
            return;
        };
        let (is_scrolling_down, scroll_row_count) = match scroll_step {
            KeybindingHintPopupScrollStep::RowUp => (false, 1),
            KeybindingHintPopupScrollStep::RowDown => (true, 1),
            KeybindingHintPopupScrollStep::PageUp => (false, body_row_count),
            KeybindingHintPopupScrollStep::PageDown => (true, body_row_count),
        };
        self.scroll_keybinding_hint_popup_rows(is_scrolling_down, scroll_row_count);
    }

    /// Move the popup's first shown row `scroll_row_count` rows down when
    /// `is_scrolling_down`, else up. The move starts from the first row a
    /// frame shows, and stops at row `0` and at the row that puts the last
    /// row on the last body row. Does nothing while the popup is closed or
    /// while the viewport has no room for it.
    fn scroll_keybinding_hint_popup_rows(
        &mut self,
        is_scrolling_down: bool,
        scroll_row_count: usize,
    ) {
        let Some(shown_keybinding_hint_popup) = self.find_shown_keybinding_hint_popup() else {
            return;
        };
        let Some(last_first_row_index) = self.find_last_first_row_index() else {
            return;
        };
        let Some(keybinding_hint_popup) = self.keybinding_hint_popup.as_mut() else {
            return;
        };
        let shown_first_row_index = shown_keybinding_hint_popup.first_shown_row_index;
        keybinding_hint_popup.first_shown_row_index = if is_scrolling_down {
            shown_first_row_index
                .saturating_add(scroll_row_count)
                .min(last_first_row_index)
        } else {
            shown_first_row_index.saturating_sub(scroll_row_count)
        };
    }

    /// Rebuild the popup's rows when an input that selects their hint data
    /// differs from the inputs they were built from: the mode under the
    /// popup, whether mouse selection is on, and whether the focused pane of
    /// the frame `render_snapshot` is floating ([`is_focused_pane_floating`]).
    /// Keeps the rows, and reads no hint data, when no input differs. Does
    /// nothing, and reads nothing of `render_snapshot`, while the popup is
    /// closed.
    ///
    /// Example: a `koshi lock --client` that locks this viewer under the open
    /// popup moves the `Locked` section first, its heading followed by `● current`.
    pub(crate) fn update_keybinding_hint_popup_content(
        &mut self,
        render_snapshot: &RenderSnapshot,
    ) {
        if self.keybinding_hint_popup.is_none() {
            return;
        }
        let hint_selection = self.build_popup_hint_selection(is_focused_pane_floating(
            &render_snapshot.session_snapshot,
            &render_snapshot.client_snapshot,
        ));
        let Some(text_column_count) = self
            .keybinding_hint_popup
            .as_ref()
            .filter(|keybinding_hint_popup| keybinding_hint_popup.hint_selection != hint_selection)
            .map(|keybinding_hint_popup| keybinding_hint_popup.text_column_count)
        else {
            return;
        };
        let content = Arc::new(self.build_popup_content(hint_selection, text_column_count));
        if let Some(keybinding_hint_popup) = self.keybinding_hint_popup.as_mut() {
            keybinding_hint_popup.content = content;
            keybinding_hint_popup.hint_selection = hint_selection;
        }
    }

    /// Build the rows of the open popup again from the running keymap, for the
    /// hint selection and the text width it was built for. Changes nothing
    /// while the popup is closed.
    pub(crate) fn rebuild_keybinding_hint_popup_content(&mut self) {
        let Some(keybinding_hint_popup) = self.keybinding_hint_popup.as_ref() else {
            return;
        };
        let content = Arc::new(self.build_popup_content(
            keybinding_hint_popup.hint_selection,
            keybinding_hint_popup.text_column_count,
        ));
        if let Some(keybinding_hint_popup) = self.keybinding_hint_popup.as_mut() {
            keybinding_hint_popup.content = content;
        }
    }

    /// The rows of the open popup, or `None` while it is closed.
    #[must_use]
    pub(crate) fn get_keybinding_hint_popup_content(
        &self,
    ) -> Option<&Arc<KeybindingHintPopupContent>> {
        self.keybinding_hint_popup
            .as_ref()
            .map(|keybinding_hint_popup| &keybinding_hint_popup.content)
    }

    /// The popup a frame shows: its first shown row, cut to the row that puts
    /// the last row on the last body row. `None` while the popup is closed, and
    /// while the viewport has no room for it.
    ///
    /// Example: a popup at row `30` over 20 rows in a body of 6 rows shows row
    /// `14` first.
    #[must_use]
    pub(crate) fn find_shown_keybinding_hint_popup(&self) -> Option<KeybindingHintPopup> {
        let keybinding_hint_popup = self.keybinding_hint_popup.as_ref()?;
        let last_first_row_index = self.find_last_first_row_index()?;
        Some(KeybindingHintPopup {
            first_shown_row_index: keybinding_hint_popup
                .first_shown_row_index
                .min(last_first_row_index),
            content_size: keybinding_hint_popup.content.get_content_size(),
        })
    }

    /// The row that puts the open popup's last row on its last body row, `0`
    /// when every row fits. `None` while the popup is closed, and while the
    /// viewport has no room for it.
    fn find_last_first_row_index(&self) -> Option<usize> {
        let keybinding_hint_popup = self.keybinding_hint_popup.as_ref()?;
        let popup_layout = self.find_keybinding_hint_popup_layout()?;
        Some(
            keybinding_hint_popup
                .content
                .rows
                .len()
                .saturating_sub(usize::from(popup_layout.body_rect.size.row_count)),
        )
    }

    /// The open popup's layout on the viewport, fitted to its rows
    /// ([`find_keybinding_hint_popup_layout`]). `None` while the popup is
    /// closed, and while the viewport has no room for it.
    fn find_keybinding_hint_popup_layout(&self) -> Option<KeybindingHintPopupLayout> {
        let keybinding_hint_popup = self.keybinding_hint_popup.as_ref()?;
        find_keybinding_hint_popup_layout(
            self.viewport_size,
            keybinding_hint_popup.content.get_content_size(),
        )
    }

    /// The inputs that select the popup's hint data now, with the focused
    /// pane floating or not (`is_focused_pane_floating`).
    fn build_popup_hint_selection(&self, is_focused_pane_floating: bool) -> PopupHintSelection {
        PopupHintSelection {
            under_popup_lock_mode: self.get_input_mode_under_keybinding_hint_popup(),
            is_mouse_selection_enabled: self.is_mouse_selection_enabled,
            is_focused_pane_floating,
        }
    }

    /// The popup's rows for `hint_selection` in rows `text_column_count`
    /// cells wide ([`build_keybinding_hint_popup_content`]): the hint data of
    /// every mode in `LockMode::ALL` from the keymap catalog, each mode named
    /// by its keymap name, the mode under the popup first, then the others in
    /// `LockMode::ALL` order.
    fn build_popup_content(
        &self,
        hint_selection: PopupHintSelection,
        text_column_count: u16,
    ) -> KeybindingHintPopupContent {
        let under_popup_lock_mode = hint_selection.under_popup_lock_mode;
        let mode_keymap_hints: Vec<(&str, KeymapHints)> = std::iter::once(under_popup_lock_mode)
            .chain(
                LockMode::ALL
                    .into_iter()
                    .filter(|lock_mode| *lock_mode != under_popup_lock_mode),
            )
            .map(|lock_mode| {
                (
                    lock_mode.get_keymap_name(),
                    self.keymap_catalog.build_frame_hints(
                        lock_mode,
                        hint_selection.is_mouse_selection_enabled,
                        hint_selection.is_focused_pane_floating,
                    ),
                )
            })
            .collect();
        let named_mode_keymap_hints: Vec<(&str, &KeymapHints)> = mode_keymap_hints
            .iter()
            .map(|(mode_keymap_name, keymap_hints)| (*mode_keymap_name, keymap_hints))
            .collect();
        build_keybinding_hint_popup_content(&named_mode_keymap_hints, text_column_count)
    }

    /// Answer `mouse_input` against `mouse_frame`, the frame this viewer last
    /// painted. Returns the actions to send, always none, or `None` when the
    /// event takes the normal mouse path.
    ///
    /// While the popup is closed, a left press on the statusline's button `[?]`
    /// opens the popup, in every mode: pane placement and floating pane move
    /// mode included. Every other event takes the normal mouse path.
    ///
    /// While the popup is open, the event is placed against the popup as this
    /// viewer holds it:
    ///
    /// - A wheel step up or down anywhere moves the popup's first shown row by
    ///   `mouse.scroll_line_count` rows. A sideways wheel step does nothing.
    /// - A left press on the close button `✕` closes the popup.
    /// - A press on the statusline's button `[?]` closes the popup and
    ///   returns no action.
    /// - A press elsewhere outside the popup closes it and returns `None`:
    ///   the press then acts as it does with no popup.
    /// - Every other event over the popup is consumed. Off the popup it
    ///   returns `None`.
    pub(crate) fn handle_keybinding_hint_popup_mouse(
        &mut self,
        mouse_input: MouseInput,
        mouse_frame: &MouseFrame,
    ) -> Option<Vec<MouseAction>> {
        let Some(shown_keybinding_hint_popup) = self.find_shown_keybinding_hint_popup() else {
            let is_left_press_on_button = mouse_input.mouse_kind
                == MouseKind::Press(MouseButton::Left)
                && resolve_hit_region(mouse_frame.build_frame_layout(), mouse_input.position)
                    == HitRegion::KeybindingHintPopupButton;
            if !is_left_press_on_button {
                return None;
            }
            self.open_keybinding_hint_popup(is_focused_pane_floating(
                &mouse_frame.session_snapshot,
                &mouse_frame.client_snapshot,
            ));
            return Some(Vec::new());
        };
        let mut frame_layout = mouse_frame.build_frame_layout();
        std::sync::Arc::make_mut(&mut frame_layout.viewer_chrome).keybinding_hint_popup =
            Some(shown_keybinding_hint_popup);
        let hit_region = resolve_hit_region(frame_layout, mouse_input.position);
        let is_on_popup = matches!(
            hit_region,
            HitRegion::KeybindingHintPopupClose | HitRegion::KeybindingHintPopup
        );
        let scroll_row_count = usize::from(self.client_config.mouse.scroll_line_count);
        match mouse_input.mouse_kind {
            MouseKind::Scroll(ScrollDirection::Up) => {
                self.scroll_keybinding_hint_popup_rows(false, scroll_row_count);
                Some(Vec::new())
            }
            MouseKind::Scroll(ScrollDirection::Down) => {
                self.scroll_keybinding_hint_popup_rows(true, scroll_row_count);
                Some(Vec::new())
            }
            MouseKind::Scroll(ScrollDirection::Left | ScrollDirection::Right) => Some(Vec::new()),
            MouseKind::Press(MouseButton::Left)
                if hit_region == HitRegion::KeybindingHintPopupClose =>
            {
                self.close_keybinding_hint_popup();
                Some(Vec::new())
            }
            MouseKind::Press(_) if !is_on_popup => {
                self.close_keybinding_hint_popup();
                (hit_region == HitRegion::KeybindingHintPopupButton).then(Vec::new)
            }
            MouseKind::Press(_)
            | MouseKind::Release(_)
            | MouseKind::Drag(_)
            | MouseKind::Motion => is_on_popup.then(Vec::new),
        }
    }
}
