//! The viewer's notification center and toast: posting and taking entries,
//! opening, closing, scrolling and clearing the center, selecting and
//! dismissing its cards, the clicks on the center, on the toast's close
//! control and on the tabline's notification button, and the clocks of the
//! toast and of the center's slide.
//!
//! The center and the toast are this viewer's alone. Nothing here sends a
//! request to the session, except the `FocusPane` that a press on a focus
//! button `↗` returns and that `core:open-selected-notification` sends. The open center holds the viewer's keys
//! (`LockMode::NotificationCenter`). A press off the open center closes it,
//! and the press then acts as it does with no center.

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use koshi_core::attention::HeldPane;
use koshi_core::command::{Command, FocusPaneArgs, FocusTarget};
use koshi_core::constant::compute_frame_interval;
use koshi_core::ids::{CommandId, PaneId, SessionId};
use koshi_core::mouse::{MouseButton, MouseInput, MouseKind, ScrollDirection};
use koshi_core::notification::{
    is_whole_notification_text, NotificationEntry, NotificationId, NotificationQueue,
    NotificationSeverity, WaitingEditQuestion,
};
use koshi_ipc::transfer::TransferId;
use koshi_renderer::notification::{
    compute_notification_panel_column_count, find_drawn_notification_center_layout,
    find_drawn_notification_toast_layout, find_notification_card_at,
    find_notification_card_row_range, CardButton, NotificationCardRow, NotificationCenterLayout,
    QuestionAnswer, QuestionKind, ToastControl, WaitingEditChoice,
};
use koshi_renderer::snapshot::{
    CommittedRegions, DrawnNotifications, FrameLayout, LinkStatus, MouseFrame, NotificationButton,
    NotificationCenter, NotificationToast, RenderSnapshot, ViewerChrome,
};
use koshi_renderer::{resolve_hit_region, HitRegion};

use crate::mouse::{
    build_focus_pane_action, build_frame_layout_without_keybinding_hint_popup,
    build_frame_layout_without_overlays, MouseAction, DOUBLE_CLICK_THRESHOLD_DURATION,
};
use crate::notification_history::{format_waiting_questions_text, NotificationTakeError};
use crate::notification_toast::ToastTiming;
use crate::{
    Client, ClipboardReadAnswer, DownloadAnswer, ForwardStartAnswer, PaintedNotificationCenter,
    PlacementInputAction, ReadCardRows, SteadyPlacement, ViewerOpenAnswer, ViewerSocketAnswer,
};

impl Client {
    /// Post `text` from koshi at `severity` `post_count` times in a row to
    /// this viewer's own queue, the last post arriving at `created_at`
    /// ([`NotificationHistory::post_core_entry`](crate::notification_history::NotificationHistory::post_core_entry)).
    /// The entry queues a toast preview while toasts are on and the center is
    /// closed.
    pub(crate) fn post_core_notification(
        &mut self,
        severity: NotificationSeverity,
        text: &str,
        post_count: NonZeroU32,
        created_at: SystemTime,
    ) {
        let should_show_toasts = self.client_config.notifications.should_show_toasts;
        self.notification_history.post_core_entry(
            severity,
            text,
            post_count,
            created_at,
            should_show_toasts,
        );
    }

    /// Post `text` from koshi at `Info` to this viewer's own queue, arriving at
    /// `created_at`, in the place of the entry `replaced_notification_id`
    /// ([`NotificationHistory::post_replacing_core_entry`](crate::notification_history::NotificationHistory::post_replacing_core_entry)).
    /// Returns the id of the posted entry. With `should_raise_toast`, it queues
    /// a toast preview while toasts are on and the center is closed.
    pub(crate) fn post_replacing_core_notification(
        &mut self,
        replaced_notification_id: Option<NotificationId>,
        text: &str,
        should_raise_toast: bool,
        created_at: SystemTime,
    ) -> NotificationId {
        let should_show_toasts =
            should_raise_toast && self.client_config.notifications.should_show_toasts;
        self.notification_history.post_replacing_core_entry(
            replaced_notification_id,
            NotificationSeverity::Info,
            text,
            created_at,
            should_show_toasts,
        )
    }

    /// Post `text` from koshi at `Info` to this viewer's own queue as the
    /// question about the download offer `download_id`, arriving at
    /// `created_at`
    /// ([`NotificationHistory::post_download_offer_entry`](crate::notification_history::NotificationHistory::post_download_offer_entry)).
    /// The entry queues a toast preview while toasts are on and the center is
    /// closed.
    ///
    /// Returns `false`, and posts nothing, while
    /// [`MAX_QUESTION_ENTRY_COUNT`](crate::notification_history::MAX_QUESTION_ENTRY_COUNT)
    /// entries ask a question.
    #[must_use]
    pub(crate) fn post_download_offer_notification(
        &mut self,
        text: &str,
        download_id: TransferId,
        created_at: SystemTime,
    ) -> bool {
        let should_show_toasts = self.client_config.notifications.should_show_toasts;
        self.notification_history.post_download_offer_entry(
            text,
            download_id,
            created_at,
            should_show_toasts,
        )
    }

    /// Remove the entry that asks about the download offer `download_id`
    /// ([`NotificationHistory::remove_download_offer_entry`](crate::notification_history::NotificationHistory::remove_download_offer_entry)).
    pub(crate) fn remove_download_offer_notification(&mut self, download_id: TransferId) {
        self.notification_history
            .remove_download_offer_entry(download_id);
    }

    /// Take `notification_queue`, the queue of session `session_id`, with
    /// `held_panes`, every pane the session holds
    /// ([`NotificationHistory::take_session_queue`](crate::notification_history::NotificationHistory::take_session_queue)),
    /// with toasts as this viewer's settings say, and with `is_pane_drawn`
    /// saying whether the frame on the viewer's screen draws a pane's content.
    ///
    /// # Errors
    /// The [`NotificationTakeError`] of a queue the history does not take.
    pub(crate) fn take_session_notification_queue(
        &mut self,
        session_id: SessionId,
        notification_queue: &NotificationQueue,
        held_panes: &[HeldPane],
        is_pane_drawn: &dyn Fn(PaneId) -> bool,
    ) -> Result<(), NotificationTakeError> {
        let should_show_toasts = self.client_config.notifications.should_show_toasts;
        self.notification_history.take_session_queue(
            session_id,
            notification_queue,
            held_panes,
            is_pane_drawn,
            should_show_toasts,
        )
    }

    /// Take one `NotificationPosted` from the session: `posted_entry` at the
    /// queue's `revision`
    /// ([`NotificationHistory::take_session_post`](crate::notification_history::NotificationHistory::take_session_post)),
    /// with toasts as this viewer's settings say, and with `is_pane_drawn`
    /// saying whether the frame on the viewer's screen draws a pane's content.
    ///
    /// # Errors
    /// The [`NotificationTakeError`] of a post the history does not take.
    pub(crate) fn take_session_notification_post(
        &mut self,
        revision: u64,
        posted_entry: NotificationEntry,
        is_pane_drawn: &dyn Fn(PaneId) -> bool,
    ) -> Result<(), NotificationTakeError> {
        let should_show_toasts = self.client_config.notifications.should_show_toasts;
        self.notification_history.take_session_post(
            revision,
            posted_entry,
            is_pane_drawn,
            should_show_toasts,
        )
    }

    /// Drop every toast preview about the pane `pane_id`, and slide a shown
    /// one out fast: the pane stopped waiting
    /// ([`NotificationHistory::withdraw_pane_previews`](crate::notification_history::NotificationHistory::withdraw_pane_previews)).
    /// Its entries stay in the center.
    pub(crate) fn withdraw_pane_toasts(&mut self, pane_id: PaneId) {
        self.notification_history.withdraw_pane_previews(pane_id);
    }

    /// Take the session's word that the pane `pane_id` is gone: drop its
    /// toast previews, slide a shown one out fast, and show `pane closed` on
    /// the cards of its entries
    /// ([`NotificationHistory::apply_pane_removal`](crate::notification_history::NotificationHistory::apply_pane_removal)).
    /// Its entries stay in the center.
    pub(crate) fn apply_notification_pane_removal(&mut self, pane_id: PaneId) {
        self.notification_history.apply_pane_removal(pane_id);
    }

    /// Close the center while it is open, and open it
    /// ([`open_notification_center`](Self::open_notification_center)) over
    /// `mouse_frame`, the frame this viewer last painted, while it is closed
    /// or slides out.
    pub(crate) fn toggle_notification_center(&mut self, mouse_frame: Option<&MouseFrame>) {
        if self.notification_history.is_notification_center_open() {
            self.close_notification_center();
        } else {
            self.open_notification_center(mouse_frame);
        }
    }

    /// Open the center on the right side of the pane area, holding the
    /// viewer's keys. The newest card that asks a question is selected and in
    /// view, or the newest card when none asks one
    /// ([`NotificationHistory::open_notification_center`](crate::notification_history::NotificationHistory::open_notification_center)).
    /// The center slides in, or shows at once with `reduced-motion`. Every
    /// entry counts as read and every toast preview goes. Drops an open key
    /// sequence.
    ///
    /// Opens nothing while another local submode is on
    /// ([`find_viewer_local_input_mode`](Self::find_viewer_local_input_mode)),
    /// such as the floating pane tray, while the viewer is not
    /// [`LinkStatus::Linked`], with no painted frame, and when
    /// `mouse_frame` has no room for the center
    /// ([`find_drawn_notification_center_layout`]): a pane area narrower than
    /// 10 columns or shorter than 6 rows, or every pane suppressed.
    pub(crate) fn open_notification_center(&mut self, mouse_frame: Option<&MouseFrame>) {
        if self.find_viewer_local_input_mode().is_some() || self.link_status != LinkStatus::Linked {
            return;
        }
        let Some(mouse_frame) = mouse_frame else {
            return;
        };
        let resting_center = NotificationCenter {
            scroll_row_offset: 0,
            selected_notification_id: None,
            has_clearable_entries: false,
            has_cleared_entries: false,
            hidden_per_mille: 0,
        };
        if find_drawn_notification_center_layout(build_center_frame_layout(
            mouse_frame,
            resting_center,
        ))
        .is_none()
        {
            return;
        }
        self.notification_history
            .open_notification_center(self.client_config.should_reduce_motion);
        // The keys go to this center now.
        self.painted_notification_center = match self.painted_notification_center {
            PaintedNotificationCenter::DrawnAfterItsQuestionsEnded => {
                PaintedNotificationCenter::Drawn
            }
            PaintedNotificationCenter::GoneSince(_) => PaintedNotificationCenter::Absent,
            painted @ (PaintedNotificationCenter::Absent | PaintedNotificationCenter::Drawn) => {
                painted
            }
        };
        self.pending_key_sequence = None;
        self.reveal_selected_notification(Some(mouse_frame));
    }

    /// Close the open center and drop an open key sequence. The entries
    /// stay. The center slides out, or goes at once with `reduced-motion`.
    /// Does nothing while the center is closed or slides out.
    pub(crate) fn close_notification_center(&mut self) {
        if self.notification_history.is_notification_center_open() {
            self.notification_history
                .close_notification_center(self.client_config.should_reduce_motion);
            self.pending_key_sequence = None;
        }
    }

    /// Remove every entry from the open center, which stays open
    /// ([`NotificationHistory::clear_merged_entries`](crate::notification_history::NotificationHistory::clear_merged_entries)).
    /// An entry that asks a question stays until the question is answered or
    /// withdrawn. Does nothing while the center is closed or slides out.
    pub(crate) fn clear_notifications(&mut self) {
        if self.notification_history.is_notification_center_open() {
            self.notification_history
                .make_notification_center_persons_own();
            self.notification_history.clear_merged_entries();
        }
    }

    /// Put back what the last clear of the open center took
    /// ([`NotificationHistory::restore_cleared_entries`](crate::notification_history::NotificationHistory::restore_cleared_entries)).
    /// Does nothing while the center is closed or slides out.
    pub(crate) fn undo_notification_clear(&mut self) {
        if self.notification_history.is_notification_center_open() {
            self.notification_history.restore_cleared_entries();
        }
    }

    /// Close a center that opened for a question once no entry asks one
    /// ([`NotificationHistory::is_notification_center_open_for_question`](crate::notification_history::NotificationHistory::is_notification_center_open_for_question)),
    /// and hold back the keys pressed while the screen still draws it
    /// ([`is_key_for_closed_center`](Self::is_key_for_closed_center)).
    pub(crate) fn close_notification_center_without_questions(&mut self) {
        if self
            .notification_history
            .is_notification_center_open_for_question()
            && !self.notification_history.has_question_entry()
        {
            self.close_notification_center_of_ended_question();
        }
    }

    /// Close a center that opened for a question, and hold back the keys
    /// pressed while the terminal still shows it. A center that no written
    /// frame drew holds back no key. Every other center stays.
    pub(crate) fn close_notification_center_of_ended_question(&mut self) {
        if self
            .notification_history
            .is_notification_center_open_for_question()
        {
            self.close_notification_center();
            if self.painted_notification_center == PaintedNotificationCenter::Drawn {
                self.painted_notification_center =
                    PaintedNotificationCenter::DrawnAfterItsQuestionsEnded;
            }
        }
    }

    /// Record that the terminal shows the center since `painted_at`, or with
    /// `is_center_drawn` `false` that it shows none. Every frame written to the
    /// terminal calls this, and so does a resize.
    pub(crate) fn record_painted_notification_center(
        &mut self,
        is_center_drawn: bool,
        painted_at: Instant,
    ) {
        use PaintedNotificationCenter::{Absent, Drawn, DrawnAfterItsQuestionsEnded, GoneSince};
        self.painted_notification_center = match (self.painted_notification_center, is_center_drawn)
        {
            (DrawnAfterItsQuestionsEnded, true) => DrawnAfterItsQuestionsEnded,
            (Absent | Drawn | GoneSince(_), true) => Drawn,
            (DrawnAfterItsQuestionsEnded, false) => GoneSince(painted_at),
            (GoneSince(gone_at), false) => GoneSince(gone_at),
            (Absent | Drawn, false) => Absent,
        };
    }

    /// Whether a key read at `read_at` was pressed while the terminal still
    /// showed a center that closed when its last question ended. Such a key
    /// goes to no one: not to the center, which is closed, and not to the
    /// pane. A center whose questions ended closes first.
    ///
    /// Example: the terminal stops showing the center at `t`. A `c` read at
    /// `t - 1 ms` goes to no one, and a `c` read at `t + 1 ms` goes to the pane.
    pub(crate) fn is_key_for_closed_center(&mut self, read_at: Instant) -> bool {
        self.close_notification_center_without_questions();
        match self.painted_notification_center {
            PaintedNotificationCenter::Absent | PaintedNotificationCenter::Drawn => false,
            PaintedNotificationCenter::DrawnAfterItsQuestionsEnded => true,
            PaintedNotificationCenter::GoneSince(gone_at) => {
                if read_at <= gone_at {
                    return true;
                }
                self.painted_notification_center = PaintedNotificationCenter::Absent;
                false
            }
        }
    }

    /// Remove the selected card's entry from the open center, and bring the
    /// card selected next into view as `mouse_frame`, the frame this viewer
    /// last painted, lays out the center
    /// ([`reveal_notification_card`](Self::reveal_notification_card)). Does
    /// nothing while the center is not open, selects no card, or selects a
    /// card that asks a question.
    pub(crate) fn dismiss_selected_notification(&mut self, mouse_frame: Option<&MouseFrame>) {
        let Some(selected_notification_id) = self.find_open_center_selected_notification_id()
        else {
            return;
        };
        if self
            .notification_history
            .find_entry_question_kind(selected_notification_id)
            .is_some()
        {
            return;
        }
        self.notification_history
            .make_notification_center_persons_own();
        self.notification_history
            .dismiss_merged_entry(selected_notification_id);
        self.reveal_selected_notification(mouse_frame);
    }

    /// Close the open center and take this client to the pane the selected
    /// card is about, while the session holds that pane. Does nothing while the
    /// center is not open, selects no card, or selects a card about no held
    /// pane. A question stays unanswered.
    pub(crate) fn open_selected_notification(&mut self) -> PlacementInputAction {
        let Some(focus_pane_id) =
            self.find_open_center_selected_notification_id()
                .and_then(|selected_notification_id| {
                    self.notification_history
                        .find_entry_focus_pane_id(selected_notification_id)
                })
        else {
            return PlacementInputAction::Consumed;
        };
        self.close_notification_center();
        PlacementInputAction::SubmitCommand {
            command_id: CommandId::new(),
            command: Command::FocusPane(FocusPaneArgs {
                focus_target: FocusTarget::Pane(focus_pane_id),
                client_id: None,
            }),
        }
    }

    /// Answer the download offer the selected card of the open center asks
    /// about with `download_answer`, remove the card's entry, and bring the
    /// card selected next into view as `mouse_frame`, the frame this viewer
    /// last painted, lays out the center. Does nothing while the center is
    /// not open, selects no card, or selects a card about anything but a
    /// download offer. The center closes after the answer to its last question.
    ///
    /// Example: the selected card asks `desk sends report.pdf (2 MB) to
    /// /home/user/Downloads`. `<CR>` queues `Save` for that offer, and the
    /// card goes.
    pub(crate) fn answer_selected_download(
        &mut self,
        download_answer: DownloadAnswer,
        mouse_frame: Option<&MouseFrame>,
    ) {
        let Some(selected_notification_id) = self.find_open_center_selected_notification_id()
        else {
            return;
        };
        if download_answer == DownloadAnswer::Save
            && self
                .notification_history
                .find_entry_download_id(selected_notification_id)
                .is_some()
            && !self.confirm_card_read_for_answer(
                selected_notification_id,
                QuestionAnswer::SaveDownload,
                mouse_frame,
            )
        {
            return;
        }
        self.answer_download_entry(selected_notification_id, download_answer);
        self.reveal_selected_notification(mouse_frame);
    }

    /// Give the first answer of the question the selected card of the open
    /// center asks ([`QuestionKind::list_answers`]) with `is_accepting`, and
    /// [`QuestionKind::get_declining_answer`] otherwise. Neither loses a file
    /// or a waiting edit. The center closes after the answer to its last
    /// question. Then remove the card's entry, and bring the
    /// card selected next into view as `mouse_frame`, the frame this viewer
    /// last painted, lays out the center. Does nothing while the center is
    /// not open, selects no card, or selects a card that asks nothing.
    ///
    /// Example: on a card with `Open`, `Always` and `Deny`, `y` gives `Open`
    /// and `n` gives `Deny`.
    pub(crate) fn answer_selected_question(
        &mut self,
        is_accepting: bool,
        mouse_frame: Option<&MouseFrame>,
    ) {
        let Some(selected_notification_id) = self.find_open_center_selected_notification_id()
        else {
            return;
        };
        let Some(question_kind) = self
            .notification_history
            .find_entry_question_kind(selected_notification_id)
        else {
            return;
        };
        let chosen_answer = if is_accepting {
            question_kind.list_answers().first().copied()
        } else {
            question_kind.get_declining_answer()
        };
        let Some(chosen_answer) = chosen_answer else {
            return;
        };
        if self.confirm_card_read_for_answer(selected_notification_id, chosen_answer, mouse_frame) {
            self.answer_question_entry(selected_notification_id, chosen_answer);
            self.reveal_selected_notification(mouse_frame);
        }
    }

    /// Take the download answers queued since the last take, oldest first.
    pub(crate) fn take_download_answers(&mut self) -> Vec<(TransferId, DownloadAnswer)> {
        std::mem::take(&mut self.queued_download_answers)
    }

    /// Post a warning, arriving at `created_at`, that the question
    /// `question_text` found no place. A `question_text` that one entry does
    /// not hold whole ([`is_whole_notification_text`]) is named after the
    /// reason, and the warning ends in `…` where its entry cuts it.
    ///
    /// Examples:
    /// - `p3 on desk asks to read your clipboard koshi could not ask you,
    ///   because 255 questions wait in this terminal.`
    /// - `koshi could not ask you a question longer than one notice holds:
    ///   p3 on desk asks to open https://a.test/…`
    pub(crate) fn post_unasked_question(&mut self, question_text: &str, created_at: SystemTime) {
        let warning_text = if is_whole_notification_text(question_text) {
            format!(
                "{question_text} koshi could not ask you, because {}.",
                format_waiting_questions_text()
            )
        } else {
            format!(
                "koshi could not ask you a question longer than one notice holds: {question_text}"
            )
        };
        self.post_core_notification(
            NotificationSeverity::Warning,
            &warning_text,
            NonZeroU32::MIN,
            created_at,
        );
    }

    /// Post `text` from koshi at `Info` to this viewer's own queue as the
    /// question about the open request `open_on_viewer_request_id`, arriving
    /// at `created_at`, with `Always` when `can_trust_url_scheme`
    /// ([`NotificationHistory::post_open_request_entry`](crate::notification_history::NotificationHistory::post_open_request_entry)).
    /// The entry queues a toast preview while toasts are on and the center is
    /// closed.
    ///
    /// Returns `false`, and posts that koshi could not ask
    /// ([`post_unasked_question`](Self::post_unasked_question)), while
    /// [`MAX_QUESTION_ENTRY_COUNT`](crate::notification_history::MAX_QUESTION_ENTRY_COUNT)
    /// entries ask a question, and for a `text` that one entry does not hold
    /// whole.
    #[must_use]
    pub(crate) fn post_open_request_notification(
        &mut self,
        text: &str,
        open_on_viewer_request_id: u64,
        can_trust_url_scheme: bool,
        created_at: SystemTime,
    ) -> bool {
        let should_show_toasts = self.client_config.notifications.should_show_toasts;
        let is_question_posted = self.notification_history.post_open_request_entry(
            text,
            open_on_viewer_request_id,
            can_trust_url_scheme,
            created_at,
            should_show_toasts,
        );
        if !is_question_posted {
            self.post_unasked_question(text, created_at);
        }
        is_question_posted
    }

    /// Remove the entry that asks about the open request
    /// `open_on_viewer_request_id`
    /// ([`NotificationHistory::remove_open_request_entry`](crate::notification_history::NotificationHistory::remove_open_request_entry)).
    pub(crate) fn remove_open_request_notification(&mut self, open_on_viewer_request_id: u64) {
        self.notification_history
            .remove_open_request_entry(open_on_viewer_request_id);
    }

    /// Take the open request answers queued since the last take, oldest
    /// first.
    pub(crate) fn take_viewer_open_answers(&mut self) -> Vec<(u64, ViewerOpenAnswer)> {
        std::mem::take(&mut self.queued_viewer_open_answers)
    }

    /// Post the question about the viewer socket request
    /// `viewer_socket_request_id` from `server_reference` for `variable_name`
    /// on `pane_id`.
    ///
    /// Returns `false`, and posts that koshi could not ask
    /// ([`post_unasked_question`](Self::post_unasked_question)), while
    /// [`MAX_QUESTION_ENTRY_COUNT`](crate::notification_history::MAX_QUESTION_ENTRY_COUNT)
    /// entries ask a question.
    #[must_use]
    pub(crate) fn post_viewer_socket_request_notification(
        &mut self,
        pane_id: koshi_core::ids::PaneId,
        variable_name: &str,
        server_reference: &str,
        viewer_socket_request_id: u64,
        created_at: SystemTime,
    ) -> bool {
        let pane_label = pane_id.format_short_label();
        let text = if variable_name == "SSH_AUTH_SOCK" {
            format!(
                "{pane_label} on {server_reference} asks to use your ssh agent ({variable_name})."
            )
        } else {
            format!(
                "{pane_label} on {server_reference} asks to use your local socket ({variable_name})."
            )
        };
        let should_show_toasts = self.client_config.notifications.should_show_toasts;
        let is_question_posted = self.notification_history.post_viewer_socket_request_entry(
            &text,
            viewer_socket_request_id,
            server_reference,
            created_at,
            should_show_toasts,
        );
        if !is_question_posted {
            self.post_unasked_question(&text, created_at);
        }
        is_question_posted
    }

    /// Remove the entry that asks about the viewer socket request
    /// `viewer_socket_request_id`.
    pub(crate) fn remove_viewer_socket_request_notification(
        &mut self,
        viewer_socket_request_id: u64,
    ) {
        self.notification_history
            .remove_viewer_socket_request_entry(viewer_socket_request_id);
    }

    /// Take the viewer socket answers queued since the last take, oldest
    /// first.
    pub(crate) fn take_viewer_socket_answers(&mut self) -> Vec<(u64, ViewerSocketAnswer)> {
        std::mem::take(&mut self.queued_viewer_socket_answers)
    }

    /// Post the question about the clipboard read request
    /// `clipboard_read_request_id` for `pane_id` on `server_reference`.
    ///
    /// Returns `false`, and posts that koshi could not ask
    /// ([`post_unasked_question`](Self::post_unasked_question)), while
    /// [`MAX_QUESTION_ENTRY_COUNT`](crate::notification_history::MAX_QUESTION_ENTRY_COUNT)
    /// entries ask a question.
    #[must_use]
    pub(crate) fn post_clipboard_read_request_notification(
        &mut self,
        pane_id: koshi_core::ids::PaneId,
        server_reference: &str,
        clipboard_read_request_id: u64,
        created_at: SystemTime,
    ) -> bool {
        let pane_label = pane_id.format_short_label();
        let text = format!("{pane_label} on {server_reference} asks to read your clipboard.");
        let should_show_toasts = self.client_config.notifications.should_show_toasts;
        let is_question_posted = self.notification_history.post_clipboard_read_request_entry(
            &text,
            clipboard_read_request_id,
            created_at,
            should_show_toasts,
        );
        if !is_question_posted {
            self.post_unasked_question(&text, created_at);
        }
        is_question_posted
    }

    /// Remove the entry that asks about the clipboard read request
    /// `clipboard_read_request_id`.
    pub(crate) fn remove_clipboard_read_request_notification(
        &mut self,
        clipboard_read_request_id: u64,
    ) {
        self.notification_history
            .remove_clipboard_read_request_entry(clipboard_read_request_id);
    }

    /// Take the clipboard read answers queued since the last take, oldest
    /// first.
    pub(crate) fn take_clipboard_read_answers(&mut self) -> Vec<(u64, ClipboardReadAnswer)> {
        std::mem::take(&mut self.queued_clipboard_read_answers)
    }

    /// Post `question_text`, the question about the forward start request
    /// `forward_start_request_id`, arriving at `created_at`, with `Always` when
    /// `can_remember_target`.
    ///
    /// Returns `false`, and posts that koshi could not ask
    /// ([`post_unasked_question`](Self::post_unasked_question)), while
    /// [`MAX_QUESTION_ENTRY_COUNT`](crate::notification_history::MAX_QUESTION_ENTRY_COUNT)
    /// entries ask a question.
    #[must_use]
    pub(crate) fn post_forward_start_request_notification(
        &mut self,
        question_text: &str,
        forward_start_request_id: u64,
        can_remember_target: bool,
        created_at: SystemTime,
    ) -> bool {
        let should_show_toasts = self.client_config.notifications.should_show_toasts;
        let is_question_posted = self.notification_history.post_forward_start_request_entry(
            question_text,
            forward_start_request_id,
            can_remember_target,
            created_at,
            should_show_toasts,
        );
        if !is_question_posted {
            self.post_unasked_question(question_text, created_at);
        }
        is_question_posted
    }

    /// Remove the entry that asks about the forward start request
    /// `forward_start_request_id`.
    pub(crate) fn remove_forward_start_request_notification(
        &mut self,
        forward_start_request_id: u64,
    ) {
        self.notification_history
            .remove_forward_start_request_entry(forward_start_request_id);
    }

    /// Take the forward answers queued since the last take, oldest first.
    pub(crate) fn take_forward_start_answers(&mut self) -> Vec<(u64, ForwardStartAnswer)> {
        std::mem::take(&mut self.queued_forward_start_answers)
    }

    /// Post the question whether the server `server_reference` may act on
    /// this machine, arriving at `created_at`. The entry queues a toast
    /// preview while toasts are on and the center is closed.
    ///
    /// Example: `desk` posts `Let desk act on this machine? It can open links and
    /// files, forward its ports, and ask for your clipboard and ssh agent.
    /// Change it later in koshi.kdl.`
    ///
    /// Returns `false`, and posts nothing, while
    /// [`MAX_QUESTION_ENTRY_COUNT`](crate::notification_history::MAX_QUESTION_ENTRY_COUNT)
    /// entries ask a question.
    #[must_use]
    pub(crate) fn post_remote_action_request_notification(
        &mut self,
        server_reference: &str,
        created_at: SystemTime,
    ) -> bool {
        let text = format!(
            "Let {server_reference} act on this machine? It can open links and files, forward its \
             ports, and ask for your clipboard and ssh agent. Change it later in koshi.kdl."
        );
        let should_show_toasts = self.client_config.notifications.should_show_toasts;
        self.notification_history.post_remote_action_request_entry(
            &text,
            created_at,
            should_show_toasts,
        )
    }

    /// Remove the entry that asks whether the server may act on this machine.
    pub(crate) fn remove_remote_action_request_notification(&mut self) {
        self.notification_history
            .remove_remote_action_request_entry();
    }

    /// Take the answer to the question whether the server may act on this
    /// machine: `Some(true)` for `Allow`, `Some(false)` for `Deny`, and
    /// `None` when no answer was given since the last take.
    pub(crate) fn take_remote_action_answer(&mut self) -> Option<bool> {
        self.answered_can_server_act_on_viewer.take()
    }

    /// Post `question_text`, arriving at `created_at`, as the question whether
    /// this terminal moves to a saved server, with `Allow` and `Deny`.
    ///
    /// Returns `false`, and posts nothing, while
    /// [`MAX_QUESTION_ENTRY_COUNT`](crate::notification_history::MAX_QUESTION_ENTRY_COUNT)
    /// entries ask a question.
    #[must_use]
    pub(crate) fn post_move_request_notification(
        &mut self,
        question_text: &str,
        created_at: SystemTime,
    ) -> bool {
        let should_show_toasts = self.client_config.notifications.should_show_toasts;
        self.notification_history.post_move_request_entry(
            question_text,
            created_at,
            should_show_toasts,
        )
    }

    /// Whether an entry asks whether this terminal moves.
    pub(crate) fn has_move_request_question(&self) -> bool {
        self.notification_history.has_move_request_entry()
    }

    /// Take the answer to the question whether this terminal moves:
    /// `Some(true)` for `Allow`, `Some(false)` for `Deny`, and `None` when no
    /// answer was given since the last take.
    pub(crate) fn take_move_request_answer(&mut self) -> Option<bool> {
        self.answered_move_request.take()
    }

    /// Record `is_allowed` as the answer to the question whether this terminal
    /// moves, and remove the entry `notification_id` that asks it. Does
    /// nothing for an entry about anything else.
    fn answer_move_request_entry(&mut self, notification_id: NotificationId, is_allowed: bool) {
        if self
            .notification_history
            .find_entry_question_kind(notification_id)
            != Some(QuestionKind::MoveTerminal)
        {
            return;
        }
        self.answered_move_request = Some(is_allowed);
        self.remove_answered_question(notification_id);
    }

    /// Post `text`, arriving at `created_at`, as `waiting_edit_question` about
    /// the waiting edit `entry_number` of the session folder. It takes the
    /// place of an earlier question about that edit. The entry queues a toast
    /// preview while toasts are on and the center is closed.
    ///
    /// Returns `false`, and posts nothing, while
    /// [`MAX_QUESTION_ENTRY_COUNT`](crate::notification_history::MAX_QUESTION_ENTRY_COUNT)
    /// other entries ask a question.
    #[must_use]
    pub(crate) fn post_waiting_edit_notification(
        &mut self,
        text: &str,
        entry_number: u64,
        waiting_edit_question: WaitingEditQuestion,
        created_at: SystemTime,
    ) -> bool {
        self.remove_waiting_edit_notification(entry_number);
        let should_show_toasts = self.client_config.notifications.should_show_toasts;
        self.notification_history.post_waiting_edit_entry(
            text,
            entry_number,
            waiting_edit_question,
            created_at,
            should_show_toasts,
        )
    }

    /// Remove the entry that asks about the waiting edit `entry_number`.
    pub(crate) fn remove_waiting_edit_notification(&mut self, entry_number: u64) {
        self.notification_history
            .remove_waiting_edit_entry(entry_number);
    }

    /// Take the answers to waiting edits queued since the last take, oldest
    /// first: the entry number of the edit and the choice.
    pub(crate) fn take_waiting_edit_answers(&mut self) -> Vec<(u64, WaitingEditChoice)> {
        std::mem::take(&mut self.queued_waiting_edit_answers)
    }

    /// Give `question_answer` to the question the entry `notification_id`
    /// asks, and remove the entry: `SaveDownload` and `DenyDownload`
    /// queue a download answer ([`answer_download_entry`](Self::answer_download_entry)),
    /// `Open`, `AlwaysOpen` and `DenyOpen` queue an open request answer, and
    /// `AlwaysShareSocket` and `DenyShareSocket` queue a viewer socket
    /// answer. `AllowOnce` queues an answer of the entry's own kind: a clipboard
    /// read, a viewer socket or a forward. `DenyClipboardRead` queues a
    /// clipboard read answer. `AlwaysAllowForwardTarget` and
    /// `DenyForwardStart` queue a forward answer. `AllowRemoteActions` and `DenyRemoteActions`
    /// answer whether the server may act on this machine. `AllowOnce` and
    /// `DenyMove` answer whether this terminal moves. `WaitingEdit` queues
    /// an answer to a waiting edit. An answer that the entry's question does not
    /// offer does nothing.
    fn answer_question_entry(
        &mut self,
        notification_id: NotificationId,
        question_answer: QuestionAnswer,
    ) {
        let viewer_open_answer = match question_answer {
            QuestionAnswer::SaveDownload => {
                self.answer_download_entry(notification_id, DownloadAnswer::Save);
                return;
            }
            QuestionAnswer::DenyDownload => {
                self.answer_download_entry(notification_id, DownloadAnswer::Deny);
                return;
            }
            QuestionAnswer::Open => ViewerOpenAnswer::Open,
            QuestionAnswer::AlwaysOpen => ViewerOpenAnswer::AlwaysOpen,
            QuestionAnswer::DenyOpen => ViewerOpenAnswer::Deny,
            QuestionAnswer::AllowOnce => {
                // Each of the four does nothing for an entry about anything
                // else.
                self.answer_move_request_entry(notification_id, true);
                self.answer_clipboard_read_entry(notification_id, ClipboardReadAnswer::AllowOnce);
                self.answer_viewer_socket_entry(notification_id, ViewerSocketAnswer::AllowOnce);
                self.answer_forward_start_entry(notification_id, ForwardStartAnswer::AllowOnce);
                return;
            }
            QuestionAnswer::AlwaysAllowForwardTarget => {
                self.answer_forward_start_entry(
                    notification_id,
                    ForwardStartAnswer::AlwaysAllowTarget,
                );
                return;
            }
            QuestionAnswer::DenyForwardStart => {
                self.answer_forward_start_entry(notification_id, ForwardStartAnswer::Deny);
                return;
            }
            QuestionAnswer::AlwaysShareSocket => {
                self.answer_viewer_socket_entry(
                    notification_id,
                    ViewerSocketAnswer::AlwaysShareSocket,
                );
                return;
            }
            QuestionAnswer::DenyShareSocket => {
                self.answer_viewer_socket_entry(
                    notification_id,
                    ViewerSocketAnswer::DenyShareSocket,
                );
                return;
            }
            QuestionAnswer::DenyClipboardRead => {
                self.answer_clipboard_read_entry(notification_id, ClipboardReadAnswer::Deny);
                return;
            }
            QuestionAnswer::AllowRemoteActions => {
                self.answer_remote_action_entry(notification_id, true);
                return;
            }
            QuestionAnswer::DenyRemoteActions => {
                self.answer_remote_action_entry(notification_id, false);
                return;
            }
            QuestionAnswer::DenyMove => {
                self.answer_move_request_entry(notification_id, false);
                return;
            }
            QuestionAnswer::WaitingEdit(waiting_edit_choice) => {
                self.answer_waiting_edit_entry(notification_id, waiting_edit_choice);
                return;
            }
            QuestionAnswer::SendAllWaitingEdits => {
                self.answer_waiting_summary_entry(notification_id, true);
                return;
            }
            QuestionAnswer::LookAtEachWaitingEdit => {
                self.answer_waiting_summary_entry(notification_id, false);
                return;
            }
        };
        let Some(open_on_viewer_request_id) = self
            .notification_history
            .find_entry_open_request_id(notification_id)
        else {
            return;
        };
        self.queued_viewer_open_answers
            .push((open_on_viewer_request_id, viewer_open_answer));
        self.remove_answered_question(notification_id);
    }

    /// Remove the entry `notification_id`, whose question was answered. A
    /// center that opened for a question closes when no other entry asks one
    /// ([`close_notification_center_without_questions`](Self::close_notification_center_without_questions)).
    fn remove_answered_question(&mut self, notification_id: NotificationId) {
        self.notification_history
            .dismiss_merged_entry(notification_id);
        self.close_notification_center_without_questions();
    }

    /// Record `can_server_act_on_viewer` as the answer to the question whether
    /// the server may act on this machine, and remove the entry
    /// `notification_id` that asks it. Does nothing for an entry about
    /// anything else.
    fn answer_remote_action_entry(
        &mut self,
        notification_id: NotificationId,
        can_server_act_on_viewer: bool,
    ) {
        if self
            .notification_history
            .find_entry_question_kind(notification_id)
            != Some(QuestionKind::RemoteActions)
        {
            return;
        }
        self.answered_can_server_act_on_viewer = Some(can_server_act_on_viewer);
        self.remove_answered_question(notification_id);
    }

    /// Queue `waiting_edit_choice` for the waiting edit the entry
    /// `notification_id` asks about, and remove the entry. Does nothing for an
    /// entry about anything else.
    fn answer_waiting_edit_entry(
        &mut self,
        notification_id: NotificationId,
        waiting_edit_choice: WaitingEditChoice,
    ) {
        let Some(entry_number) = self
            .notification_history
            .find_entry_waiting_edit_number(notification_id)
        else {
            return;
        };
        self.queued_waiting_edit_answers
            .push((entry_number, waiting_edit_choice));
        self.notification_history
            .dismiss_answered_waiting_entry(notification_id);
        self.close_notification_center_without_questions();
    }

    /// Queue the answer to the question about every saved file that waits, when
    /// the entry `notification_id` asks it: `is_sending_all` for `Send all`,
    /// which removes the entry, and `Look at each` otherwise, whose entry goes
    /// once each file has its own.
    fn answer_waiting_summary_entry(
        &mut self,
        notification_id: NotificationId,
        is_sending_all: bool,
    ) {
        if self
            .notification_history
            .find_entry_question_kind(notification_id)
            != Some(QuestionKind::WaitingEditSummary)
        {
            return;
        }
        self.queued_waiting_summary_answer = Some(is_sending_all);
        if is_sending_all {
            self.notification_history
                .dismiss_answered_waiting_entry(notification_id);
            self.close_notification_center_without_questions();
        }
    }

    /// Take the answer to the question about every saved file that waits:
    /// `Some(true)` for `Send all`, `Some(false)` for `Look at each`, and `None`
    /// when no answer was given since the last take.
    pub(crate) fn take_waiting_summary_answer(&mut self) -> Option<bool> {
        self.queued_waiting_summary_answer.take()
    }

    /// Post `text`, arriving at `created_at`, as the question about every saved
    /// file that waits
    /// ([`NotificationHistory::post_waiting_summary_entry`](crate::notification_history::NotificationHistory::post_waiting_summary_entry)).
    #[must_use]
    pub(crate) fn post_waiting_summary_notification(
        &mut self,
        text: &str,
        created_at: SystemTime,
    ) -> bool {
        let should_show_toasts = self.client_config.notifications.should_show_toasts;
        self.notification_history
            .post_waiting_summary_entry(text, created_at, should_show_toasts)
    }

    /// Whether an entry asks about the waiting edit `entry_number`.
    pub(crate) fn has_waiting_edit_notification(&self, entry_number: u64) -> bool {
        self.notification_history
            .has_waiting_edit_entry(entry_number)
    }

    /// Remove the entry that asks about every saved file that waits.
    pub(crate) fn remove_waiting_summary_notification(&mut self) {
        self.notification_history.remove_waiting_summary_entry();
    }

    fn answer_clipboard_read_entry(
        &mut self,
        notification_id: NotificationId,
        clipboard_read_answer: ClipboardReadAnswer,
    ) {
        let Some(clipboard_read_request_id) = self
            .notification_history
            .find_entry_clipboard_read_request_id(notification_id)
        else {
            return;
        };
        self.queued_clipboard_read_answers
            .push((clipboard_read_request_id, clipboard_read_answer));
        self.remove_answered_question(notification_id);
    }

    /// Queue `forward_start_answer` for the forward the entry
    /// `notification_id` asks about, and remove the entry. Does nothing for an
    /// entry about anything else.
    fn answer_forward_start_entry(
        &mut self,
        notification_id: NotificationId,
        forward_start_answer: ForwardStartAnswer,
    ) {
        let Some(forward_start_request_id) = self
            .notification_history
            .find_entry_forward_start_request_id(notification_id)
        else {
            return;
        };
        self.queued_forward_start_answers
            .push((forward_start_request_id, forward_start_answer));
        self.remove_answered_question(notification_id);
    }

    fn answer_viewer_socket_entry(
        &mut self,
        notification_id: NotificationId,
        viewer_socket_answer: ViewerSocketAnswer,
    ) {
        let Some(viewer_socket_request_id) = self
            .notification_history
            .find_entry_viewer_socket_request_id(notification_id)
        else {
            return;
        };
        self.queued_viewer_socket_answers
            .push((viewer_socket_request_id, viewer_socket_answer));
        self.remove_answered_question(notification_id);
    }

    /// Queue `download_answer` for the download offer the entry
    /// `notification_id` asks about, and remove the entry
    /// ([`NotificationHistory::dismiss_merged_entry`](crate::notification_history::NotificationHistory::dismiss_merged_entry)).
    /// Does nothing for an entry about anything else.
    fn answer_download_entry(
        &mut self,
        notification_id: NotificationId,
        download_answer: DownloadAnswer,
    ) {
        let Some(download_id) = self
            .notification_history
            .find_entry_download_id(notification_id)
        else {
            return;
        };
        self.queued_download_answers
            .push((download_id, download_answer));
        self.remove_answered_question(notification_id);
    }

    /// The id of the card the open center selects, or `None` while the
    /// center is not open or selects no card.
    fn find_open_center_selected_notification_id(&self) -> Option<NotificationId> {
        if !self.notification_history.is_notification_center_open() {
            return None;
        }
        self.notification_history
            .get_notification_center()
            .and_then(|notification_center| notification_center.selected_notification_id)
    }

    /// Bring the card the open center selects into view as `mouse_frame`
    /// lays out the center. Does nothing while the center selects no card.
    fn reveal_selected_notification(&mut self, mouse_frame: Option<&MouseFrame>) {
        if let Some(next_notification_id) = self
            .notification_history
            .get_notification_center()
            .and_then(|notification_center| notification_center.selected_notification_id)
        {
            self.reveal_notification_card(next_notification_id, mouse_frame);
        }
    }

    /// Select the card one entry newer than the selected one with
    /// `is_selecting_newer`, and one entry older otherwise, and bring it into
    /// view as `mouse_frame`, the frame this viewer last painted, lays out the
    /// center ([`reveal_notification_card`](Self::reveal_notification_card)).
    /// A selected card taller than the body scrolls through its rows in that
    /// direction first ([`scroll_within_selected_card`](Self::scroll_within_selected_card)).
    /// Does nothing while the center is not open, and at the newest or the
    /// oldest card in that direction.
    pub(crate) fn select_adjacent_notification(
        &mut self,
        is_selecting_newer: bool,
        mouse_frame: Option<&MouseFrame>,
    ) {
        // A card taller than the body scrolls through before the selection
        // leaves it.
        if self.scroll_within_selected_card(is_selecting_newer, mouse_frame) {
            return;
        }
        if let Some(selected_notification_id) = self
            .notification_history
            .select_adjacent_entry(is_selecting_newer)
        {
            if self
                .notification_history
                .find_entry_question_kind(selected_notification_id)
                .is_none()
            {
                self.notification_history
                    .make_notification_center_persons_own();
            }
            self.reveal_notification_card(selected_notification_id, mouse_frame);
        }
    }

    /// Scroll the open center the fewest rows that show the whole card of the
    /// entry `notification_id`, as `mouse_frame` lays the center out. A card
    /// taller than the body shows its top rows. Does nothing while the center
    /// is not open, with no painted frame, and when the frame has no room for
    /// the center.
    ///
    /// Example: in a 17-row body drawn from row `0`, a card on rows `15..20`
    /// scrolls the body to row `3`, and a card on rows `0..5` drawn from row
    /// `3` scrolls it to row `0`.
    fn reveal_notification_card(
        &mut self,
        notification_id: NotificationId,
        mouse_frame: Option<&MouseFrame>,
    ) {
        let Some((notification_center, center_layout)) = self.find_open_center_layout(mouse_frame)
        else {
            return;
        };
        let notification_view = self.notification_history.build_notification_view();
        let body_rect = center_layout.body_rect;
        let Some(card_row_range) = find_notification_card_row_range(
            notification_view,
            body_rect.size.column_count,
            notification_id,
        ) else {
            return;
        };
        let body_row_count = usize::from(body_rect.size.row_count);
        let drawn_scroll_row_offset = notification_view.compute_drawn_center_scroll_row_offset(
            body_rect,
            notification_center.scroll_row_offset,
        );
        let scroll_row_offset = if card_row_range.start < drawn_scroll_row_offset {
            card_row_range.start
        } else if card_row_range.end > drawn_scroll_row_offset + body_row_count {
            (card_row_range.end - body_row_count).min(card_row_range.start)
        } else {
            drawn_scroll_row_offset
        };
        self.notification_history
            .set_notification_center_scroll_row_offset(scroll_row_offset);
    }

    /// Scroll the open center `row_count` rows toward its newest entry with
    /// `is_scrolling_up`, and toward its oldest entry otherwise, as
    /// `mouse_frame`, the frame this viewer last painted, lays it out. The
    /// scroll starts from the row the center draws from, and stops at the
    /// body's first row and at the row that puts the center's last row on the
    /// body's last row
    /// ([`NotificationView::compute_drawn_center_scroll_row_offset`](koshi_renderer::notification::NotificationView::compute_drawn_center_scroll_row_offset)).
    /// Does nothing while the center is not open, with no painted frame, and
    /// when the frame has no room for the center.
    ///
    /// A center whose 17 body rows list 30 rows scrolls from row `0` to row
    /// `13` at most. At row `13`, a resize that gives the body 25 rows makes
    /// it draw from row `5`, and one row up then scrolls it to row `4`.
    pub(crate) fn scroll_notification_center(
        &mut self,
        is_scrolling_up: bool,
        row_count: usize,
        mouse_frame: Option<&MouseFrame>,
    ) {
        let Some((notification_center, center_layout)) = self.find_open_center_layout(mouse_frame)
        else {
            return;
        };
        let notification_view = self.notification_history.build_notification_view();
        let body_rect = center_layout.body_rect;
        let drawn_scroll_row_offset = notification_view.compute_drawn_center_scroll_row_offset(
            body_rect,
            notification_center.scroll_row_offset,
        );
        let scroll_row_offset = if is_scrolling_up {
            drawn_scroll_row_offset.saturating_sub(row_count)
        } else {
            notification_view.compute_drawn_center_scroll_row_offset(
                body_rect,
                drawn_scroll_row_offset.saturating_add(row_count),
            )
        };
        self.notification_history
            .make_notification_center_persons_own();
        self.notification_history
            .set_notification_center_scroll_row_offset(scroll_row_offset);
    }

    /// The open center and where `mouse_frame` lays it out, or `None` while
    /// the center is not open, with no painted frame, and when the frame has
    /// no room for the center.
    fn find_open_center_layout(
        &self,
        mouse_frame: Option<&MouseFrame>,
    ) -> Option<(NotificationCenter, NotificationCenterLayout)> {
        if !self.notification_history.is_notification_center_open() {
            return None;
        }
        let notification_center = self.notification_history.get_notification_center()?;
        let center_layout = find_drawn_notification_center_layout(build_center_frame_layout(
            mouse_frame?,
            notification_center,
        ))?;
        Some((notification_center, center_layout))
    }

    /// Remove the center at once when the frame `render_snapshot`, painted
    /// with `committed_regions`, has no room for it
    /// ([`find_drawn_notification_center_layout`]): a pane area narrower than
    /// 10 columns or shorter than 6 rows, or every pane suppressed. The
    /// center then stays closed when the frame grows again. Does nothing
    /// while the center is closed.
    pub(crate) fn update_notification_center(
        &mut self,
        render_snapshot: &RenderSnapshot,
        committed_regions: &CommittedRegions,
    ) {
        let Some(notification_center) = self.notification_history.get_notification_center() else {
            return;
        };
        let frame_layout = render_snapshot.build_painted_frame_layout(
            ViewerChrome {
                notification_center: Some(notification_center),
                ..ViewerChrome::default()
            },
            committed_regions,
        );
        if find_drawn_notification_center_layout(frame_layout).is_none() {
            self.notification_history.remove_notification_center();
            self.pending_key_sequence = None;
        }
    }

    /// Answer a press on the toast as `mouse_frame`, the frame this viewer
    /// last painted, drew it. Each left press acts on the toast that frame
    /// drew ([`DrawnNotifications::toast_number`]) while it still shows:
    ///
    /// - Off the toast's controls, the press opens the notification center
    ///   ([`open_notification_center`](Self::open_notification_center)) with
    ///   the toast's entry selected and in view
    ///   ([`reveal_notification_card`](Self::reveal_notification_card)). A
    ///   summary toast names no entry, and the center then selects a card as
    ///   any other open does.
    /// - On ` ✕ `, the toast withdraws, and its entry stays in the center.
    /// - On ` ↗ `, the press returns a `FocusPane` for the pane the toast's
    ///   entry is about and this viewer
    ///   ([`NotificationHistory::find_toast_focus_pane_id`](crate::notification_history::NotificationHistory::find_toast_focus_pane_id)),
    ///   after it closes the floating pane tray while the tray is open. It
    ///   returns nothing while the session no longer holds the pane, while the
    ///   viewer is not [`LinkStatus::Linked`], while pane placement mode is on
    ///   or a submitted placement waits for the session's answer
    ///   ([`is_pane_placement_visible`](Self::is_pane_placement_visible)), and
    ///   while the move chooser or floating pane move mode is on.
    /// - On an answer, the press gives that answer to the toast's question
    ///   ([`answer_question_entry`](Self::answer_question_entry)). A press at
    ///   `current_time` on an answer that lets something happen, such as
    ///   `Save` or `Allow once`, gives it only when the painted frames drew
    ///   that answer at the pressed cell of this toast, with the same layout,
    ///   since [`DOUBLE_CLICK_THRESHOLD_DURATION`] or longer before
    ///   `current_time`. Any other press on it does nothing. A press on a
    ///   refusal, such as `Deny`, always gives it.
    ///
    /// Any press on the toast is consumed. Returns `None` for every other
    /// event, which takes the next mouse path.
    ///
    /// Example: the frame drew toast `0`, and toast `1` replaced it before
    /// the next paint. A left press on the drawn ` ✕ ` or ` ↗ ` leaves toast
    /// `1` as it is and sends nothing.
    ///
    /// Example: a toast with `Allow once` is drawn in place at `0 ms`. A
    /// press on `Allow once` at `150 ms` does nothing, and a press at
    /// `400 ms` allows.
    pub(crate) fn handle_notification_toast_mouse(
        &mut self,
        mouse_input: MouseInput,
        mouse_frame: &MouseFrame,
        current_time: Instant,
    ) -> Option<Vec<MouseAction>> {
        let MouseKind::Press(pressed_button) = mouse_input.mouse_kind else {
            return None;
        };
        let hit_region = resolve_hit_region(
            build_frame_layout_without_keybinding_hint_popup(mouse_frame),
            mouse_input.position,
        );
        if !matches!(
            hit_region,
            HitRegion::NotificationToastClose
                | HitRegion::NotificationToastFocusPane
                | HitRegion::NotificationToastQuestionAnswer { .. }
                | HitRegion::NotificationToast
        ) {
            return None;
        }
        let (MouseButton::Left, Some(toast_number)) =
            (pressed_button, mouse_frame.drawn_notifications.toast_number)
        else {
            return Some(Vec::new());
        };
        if self.notification_history.find_shown_toast_number() != Some(toast_number) {
            return Some(Vec::new());
        }
        let toast_question_answer = match hit_region {
            HitRegion::NotificationToastClose => {
                self.notification_history
                    .request_toast_withdraw(toast_number);
                return Some(Vec::new());
            }
            HitRegion::NotificationToast => {
                let toast_notification_id = self.notification_history.find_toast_notification_id();
                self.open_notification_center(Some(mouse_frame));
                if let Some(toast_notification_id) = toast_notification_id {
                    self.notification_history
                        .select_entry(toast_notification_id);
                    if self
                        .notification_history
                        .find_entry_question_kind(toast_notification_id)
                        .is_none()
                    {
                        self.notification_history
                            .make_notification_center_persons_own();
                    }
                    self.reveal_notification_card(toast_notification_id, Some(mouse_frame));
                }
                return Some(Vec::new());
            }
            HitRegion::NotificationToastQuestionAnswer { question_answer } => {
                let is_answer_steady =
                    self.steady_toast_placement
                        .as_ref()
                        .is_some_and(|steady_placement| {
                            let (drawn_toast_number, toast_layout) =
                                &steady_placement.drawn_placement;
                            let is_answer_drawn_at_press =
                                toast_layout.question_answer_rects.iter().flatten().any(
                                    |(drawn_answer, answer_rect)| {
                                        *drawn_answer == question_answer
                                            && answer_rect.is_point_inside(mouse_input.position)
                                    },
                                );
                            *drawn_toast_number == toast_number
                                && is_answer_drawn_at_press
                                && is_drawn_steadily(steady_placement.drawn_since, current_time)
                        });
                if !question_answer.is_refusal() && !is_answer_steady {
                    return Some(Vec::new());
                }
                Some(question_answer)
            }
            _ => None,
        };
        if let Some(question_answer) = toast_question_answer {
            if let Some(toast_notification_id) =
                self.notification_history.find_toast_notification_id()
            {
                self.answer_question_entry(toast_notification_id, question_answer);
            }
            return Some(Vec::new());
        }
        let is_layout_input_mode_on =
            self.is_pane_placement_visible() || self.pane_move_mode.is_some();
        if self.link_status != LinkStatus::Linked || is_layout_input_mode_on {
            return Some(Vec::new());
        }
        let Some(focus_pane_id) = self.notification_history.find_toast_focus_pane_id() else {
            return Some(Vec::new());
        };
        if self.floating_pane_tray.is_some() {
            self.close_floating_pane_tray();
        }
        Some(vec![build_focus_pane_action(focus_pane_id)])
    }

    /// Answer `mouse_input` against `mouse_frame`, the frame this viewer last
    /// painted, while the center shows: open, or sliding out. The event is
    /// placed against the center as this viewer holds it
    /// ([`build_center_frame_layout`]). Returns the actions to send, or `None`
    /// when the event takes the next mouse path. Every event takes the next
    /// path while the center is closed.
    ///
    /// On the open center:
    ///
    /// - A left press on the close button closes the center, and a left
    ///   press on `Clear all` clears it
    ///   ([`clear_notifications`](Self::clear_notifications)).
    /// - A left press on a card's dismiss button removes that card's entry
    ///   ([`NotificationHistory::dismiss_merged_entry`](crate::notification_history::NotificationHistory::dismiss_merged_entry)),
    ///   a left press on an answer of a question's card, such as `Save` or
    ///   `Deny`, gives that answer and removes the entry, a left press on a
    ///   card's focus button `↗` closes the center and returns a `FocusPane`
    ///   for the card's pane and this viewer, and a left press elsewhere on a
    ///   card selects it. The card is the one
    ///   `mouse_frame` drew under the press
    ///   ([`handle_notification_card_press`](Self::handle_notification_card_press)).
    /// - A wheel tick over the center scrolls it by `mouse.scroll-lines`
    ///   rows: up toward its newest entry, down toward its oldest. A sideways
    ///   tick does nothing.
    ///
    /// Off the open center, a press closes the center
    /// ([`close_notification_center`](Self::close_notification_center)) and
    /// returns `None`: the press then acts as it does with no center. A press
    /// on the notification button `mouse_frame` shows closes the center and
    /// sends nothing.
    ///
    /// Every other press and wheel tick over the center, and every event over
    /// a center that slides out, does nothing more. Every event the center
    /// takes but a press on a focus button sends nothing. A drag and a release
    /// return `None`, and a gesture under way goes on. A press arrives at
    /// `current_time`.
    pub(crate) fn handle_notification_center_mouse(
        &mut self,
        mouse_input: MouseInput,
        mouse_frame: &MouseFrame,
        current_time: Instant,
    ) -> Option<Vec<MouseAction>> {
        let notification_center = self.notification_history.get_notification_center()?;
        let is_center_open = self.notification_history.is_notification_center_open();
        let center_frame_layout = build_center_frame_layout(mouse_frame, notification_center);
        let hit_region = resolve_hit_region(center_frame_layout, mouse_input.position);
        let is_on_center = matches!(
            hit_region,
            HitRegion::NotificationCenterClose
                | HitRegion::NotificationCenterClearAll
                | HitRegion::NotificationCenterUndoClear
                | HitRegion::NotificationCenterBody
                | HitRegion::NotificationCenter
        );
        match mouse_input.mouse_kind {
            MouseKind::Press(MouseButton::Left) if is_on_center && is_center_open => {
                match hit_region {
                    HitRegion::NotificationCenterClose => self.close_notification_center(),
                    HitRegion::NotificationCenterClearAll => self.clear_notifications(),
                    HitRegion::NotificationCenterUndoClear => self.undo_notification_clear(),
                    HitRegion::NotificationCenterBody => {
                        return Some(self.handle_notification_card_press(
                            mouse_input,
                            mouse_frame,
                            current_time,
                        ));
                    }
                    _ => {}
                }
                Some(Vec::new())
            }
            MouseKind::Press(_) if !is_on_center && is_center_open => {
                self.close_notification_center();
                let painted_hit_region = resolve_hit_region(
                    build_frame_layout_without_overlays(mouse_frame),
                    mouse_input.position,
                );
                (painted_hit_region == HitRegion::NotificationButton).then(Vec::new)
            }
            MouseKind::Scroll(scroll_direction) if is_on_center => {
                let row_count = usize::from(self.client_config.mouse.scroll_line_count);
                match scroll_direction {
                    ScrollDirection::Up => {
                        self.scroll_notification_center(true, row_count, Some(mouse_frame));
                    }
                    ScrollDirection::Down => {
                        self.scroll_notification_center(false, row_count, Some(mouse_frame));
                    }
                    ScrollDirection::Left | ScrollDirection::Right => {}
                }
                Some(Vec::new())
            }
            MouseKind::Motion | MouseKind::Press(_) if is_on_center => Some(Vec::new()),
            _ => None,
        }
    }

    /// Answer a left press of `mouse_input` on the body of the open center,
    /// on the card `mouse_frame`, the frame this viewer last painted, drew
    /// under it ([`DrawnNotifications::center_card_rows`]), and return the
    /// actions to send:
    ///
    /// - A press on that card's dismiss button removes its entry. A question's
    ///   card has none.
    /// - A press on an answer of a question's card, such as `Save` or `Deny`,
    ///   gives that answer and removes its entry
    ///   ([`answer_question_entry`](Self::answer_question_entry)). A press at
    ///   `current_time` on an answer that lets something happen, such as
    ///   `Save`, does nothing unless the painted frames drew the center with
    ///   the same layout and the same card rows since
    ///   [`DOUBLE_CLICK_THRESHOLD_DURATION`] or longer before `current_time`,
    ///   and every row of the card was on the screen
    ///   ([`confirm_card_read_for_answer`](Self::confirm_card_read_for_answer)).
    /// - A press on that card's focus button `↗` closes the center and
    ///   returns a `FocusPane` for the pane the card's entry is about and
    ///   this viewer, while the session still holds that pane
    ///   ([`NotificationHistory::find_entry_focus_pane_id`](crate::notification_history::NotificationHistory::find_entry_focus_pane_id)).
    ///   Once the pane is gone, the press does nothing.
    /// - A press elsewhere on it selects it.
    ///
    /// A press on no drawn card, and on a card whose entry is gone, does
    /// nothing. Only a press on a focus button returns an action.
    ///
    /// Example: the frame drew entry `b` as the newest card, and entry `c`
    /// arrived before the next paint. A press on the drawn `✕` of `b` removes
    /// `b`, and `c` stays.
    fn handle_notification_card_press(
        &mut self,
        mouse_input: MouseInput,
        mouse_frame: &MouseFrame,
        current_time: Instant,
    ) -> Vec<MouseAction> {
        let Some(center_layout) =
            find_drawn_notification_center_layout(mouse_frame.build_frame_layout())
        else {
            return Vec::new();
        };
        let Some(resting_point) = center_layout.find_resting_point(mouse_input.position) else {
            return Vec::new();
        };
        let Some(card_hit) = find_notification_card_at(
            &mouse_frame.drawn_notifications.center_card_rows,
            &center_layout,
            resting_point,
        ) else {
            return Vec::new();
        };
        match card_hit.pressed_button {
            Some(CardButton::Dismiss) => {
                self.notification_history
                    .make_notification_center_persons_own();
                self.notification_history
                    .dismiss_merged_entry(card_hit.notification_id);
            }
            Some(CardButton::QuestionAnswer(question_answer)) => {
                let is_center_steady =
                    self.steady_center_placement
                        .as_ref()
                        .is_some_and(|steady_placement| {
                            let (drawn_center_layout, drawn_card_rows) =
                                &steady_placement.drawn_placement;
                            *drawn_center_layout == center_layout
                                && *drawn_card_rows
                                    == mouse_frame.drawn_notifications.center_card_rows
                                && is_drawn_steadily(steady_placement.drawn_since, current_time)
                        });
                if !question_answer.is_refusal() && !is_center_steady {
                    return Vec::new();
                }
                if self.confirm_card_read_for_answer(
                    card_hit.notification_id,
                    question_answer,
                    Some(mouse_frame),
                ) {
                    self.answer_question_entry(card_hit.notification_id, question_answer);
                }
            }
            Some(CardButton::FocusPane(_)) => {
                let Some(focus_pane_id) = self
                    .notification_history
                    .find_entry_focus_pane_id(card_hit.notification_id)
                else {
                    return Vec::new();
                };
                self.close_notification_center();
                return vec![build_focus_pane_action(focus_pane_id)];
            }
            None => {
                self.notification_history
                    .make_notification_center_persons_own();
                self.notification_history
                    .select_entry(card_hit.notification_id);
            }
        }
        Vec::new()
    }

    /// Advance the toast's clock to `current_time`, stopped while
    /// `is_toast_paused`, and the center's slide, with the timing this
    /// viewer's settings give
    /// ([`NotificationHistory::advance_notification_clocks`](crate::notification_history::NotificationHistory::advance_notification_clocks)).
    /// A preview about a pane that `is_pane_drawn` names as drawn on the
    /// viewer's screen goes at its turn.
    ///
    /// Returns whether one BEL is due on this viewer's terminal for a toast
    /// about a blocked program. None is due while `attention-bell` is
    /// `#false`, and while this viewer's output is not a terminal
    /// ([`set_output_terminal`](Self::set_output_terminal)).
    pub(crate) fn advance_notification_clocks(
        &mut self,
        current_time: Instant,
        is_toast_paused: bool,
        is_pane_drawn: &dyn Fn(PaneId) -> bool,
    ) -> bool {
        let toast_timing = self.get_toast_timing();
        let should_ring_attention_bell =
            self.client_config.notifications.should_ring_attention_bell && self.is_output_terminal;
        self.notification_history.advance_notification_clocks(
            current_time,
            toast_timing,
            is_toast_paused,
            is_pane_drawn,
            should_ring_attention_bell,
        )
    }

    /// How long from `current_time` until the toast's clock or the center's
    /// slide next has something to move, or `None` while neither has
    /// ([`NotificationHistory::find_next_notification_wakeup`](crate::notification_history::NotificationHistory::find_next_notification_wakeup)).
    /// A slide redraws at most once per frame interval of
    /// `max-frames-per-second`.
    #[must_use]
    pub(crate) fn compute_next_notification_wakeup(
        &self,
        current_time: Instant,
    ) -> Option<Duration> {
        self.notification_history.find_next_notification_wakeup(
            current_time,
            self.get_toast_timing(),
            compute_frame_interval(self.client_config.max_frames_per_second),
        )
    }

    /// The notification cards and the toast a frame laid out by
    /// `frame_layout` draws now: the card each body row of its center draws,
    /// shared with the rows the center keeps
    /// ([`NotificationView::compute_center_body_rows`](koshi_renderer::notification::NotificationView::compute_center_body_rows)),
    /// and the number of the shown toast while `frame_layout` draws a toast.
    ///
    /// Records how far the selected card was on the screen: the rows drawn
    /// with the center in place and no keybinding hint popup over it, joined
    /// to the rows drawn before, while no row between them was skipped.
    ///
    /// Records the frame, painted at `painted_at`, as the newest painted
    /// frame: the toast's number and layout, and the center's layout and card
    /// rows, keep the time the painted frames began to draw them. A change
    /// starts that time at `painted_at`.
    #[must_use]
    pub(crate) fn build_drawn_notifications(
        &mut self,
        frame_layout: FrameLayout<'_>,
        painted_at: Instant,
    ) -> DrawnNotifications {
        let drawn_center_layout = find_drawn_notification_center_layout(frame_layout.clone());
        let center_card_rows = match (
            frame_layout.viewer_chrome.notification_center.as_ref(),
            drawn_center_layout,
        ) {
            (Some(notification_center), Some(center_layout)) => {
                self.notification_history
                    .build_notification_view()
                    .compute_center_body_rows(
                        center_layout.body_rect,
                        notification_center.scroll_row_offset,
                    )
                    .card_rows
            }
            _ => Arc::default(),
        };
        self.record_read_card_rows(&frame_layout, &center_card_rows);
        let toast_number = frame_layout
            .viewer_chrome
            .notification_toast
            .as_ref()
            .and(self.notification_history.find_shown_toast_number());
        update_steady_placement(
            &mut self.steady_toast_placement,
            toast_number.zip(find_drawn_notification_toast_layout(frame_layout.clone())),
            painted_at,
        );
        update_steady_placement(
            &mut self.steady_center_placement,
            drawn_center_layout.map(|center_layout| (center_layout, center_card_rows.clone())),
            painted_at,
        );
        DrawnNotifications {
            center_card_rows,
            toast_number,
        }
    }

    /// Add the rows of the selected card among `card_rows`, as
    /// `frame_layout` draws them, to the rows of it that were on the screen.
    fn record_read_card_rows(
        &mut self,
        frame_layout: &FrameLayout<'_>,
        card_rows: &[Option<NotificationCardRow>],
    ) {
        let Some(body_column_count) = find_uncovered_center_body_column_count(frame_layout) else {
            return;
        };
        let Some(selected_notification_id) = self.find_open_center_selected_notification_id()
        else {
            return;
        };
        let mut selected_rows = card_rows
            .iter()
            .flatten()
            .filter(|card_row| card_row.notification_id == selected_notification_id);
        let Some(first_row) = selected_rows.next() else {
            return;
        };
        let last_row = selected_rows.next_back().unwrap_or(first_row);
        let read_card_rows = self.find_read_card_rows(selected_notification_id, body_column_count);
        let read_row_count = read_card_rows.map_or(0, |read_card_rows| read_card_rows.row_count);
        if first_row.card_row_index > read_row_count {
            return;
        }
        self.read_card_rows = Some(ReadCardRows {
            notification_id: selected_notification_id,
            body_column_count,
            row_count: read_row_count.max(last_row.card_row_index + 1),
            is_whole: last_row.is_bottom_border
                || read_card_rows.is_some_and(|read_card_rows| read_card_rows.is_whole),
        });
    }

    /// Whether every row of the card of `notification_id` was on the screen:
    /// `mouse_frame`, the frame this viewer last painted, draws the card from
    /// its top border to its bottom border, or the frames that drew the
    /// selected card showed each of its rows.
    fn is_card_read(
        &self,
        notification_id: NotificationId,
        mouse_frame: Option<&MouseFrame>,
    ) -> bool {
        let Some(mouse_frame) = mouse_frame else {
            return false;
        };
        let Some(body_column_count) =
            find_uncovered_center_body_column_count(&mouse_frame.build_frame_layout())
        else {
            return false;
        };
        let is_read_over_frames = self
            .find_read_card_rows(notification_id, body_column_count)
            .is_some_and(|read_card_rows| read_card_rows.is_whole);
        let drawn_rows = || {
            mouse_frame
                .drawn_notifications
                .center_card_rows
                .iter()
                .flatten()
                .filter(|card_row| card_row.notification_id == notification_id)
        };
        is_read_over_frames
            || (drawn_rows().any(|card_row| card_row.card_row_index == 0)
                && drawn_rows().any(|card_row| card_row.is_bottom_border))
    }

    /// The rows of the card of `notification_id` that were on the screen in a
    /// center body `body_column_count` cells wide, or `None` when no row of
    /// it was on the screen at that width.
    fn find_read_card_rows(
        &self,
        notification_id: NotificationId,
        body_column_count: u16,
    ) -> Option<ReadCardRows> {
        self.read_card_rows.filter(|read_card_rows| {
            read_card_rows.notification_id == notification_id
                && read_card_rows.body_column_count == body_column_count
        })
    }

    /// Whether `question_answer` may act on the question of the entry
    /// `notification_id`: it is a `Deny`
    /// ([`QuestionAnswer::is_refusal`]), or every row of the card was on the
    /// screen ([`is_card_read`](Self::is_card_read)). Else selects the card,
    /// draws the center from the first row of it that was not on the screen
    /// at the body width `mouse_frame` lays out, and returns `false`. A card
    /// with no row on the screen at that width is drawn from its top.
    ///
    /// Example: 30 rows of a card were on the screen in a 22-column body. The
    /// terminal narrows from 80 to 20 columns, and the body is 18 columns
    /// wide. The center draws the card from its top border.
    fn confirm_card_read_for_answer(
        &mut self,
        notification_id: NotificationId,
        question_answer: QuestionAnswer,
        mouse_frame: Option<&MouseFrame>,
    ) -> bool {
        if question_answer.is_refusal() || self.is_card_read(notification_id, mouse_frame) {
            return true;
        }
        self.notification_history.select_entry(notification_id);
        let Some((_, center_layout)) = self.find_open_center_layout(mouse_frame) else {
            return false;
        };
        let body_column_count = center_layout.body_rect.size.column_count;
        let Some(read_card_rows) = self.find_read_card_rows(notification_id, body_column_count)
        else {
            self.reveal_notification_card(notification_id, mouse_frame);
            return false;
        };
        if let Some(card_row_range) = find_notification_card_row_range(
            self.notification_history.build_notification_view(),
            body_column_count,
            notification_id,
        ) {
            self.notification_history
                .set_notification_center_scroll_row_offset(
                    card_row_range.start + read_card_rows.row_count,
                );
        }
        false
    }

    /// Move the center's body by one body height, less one row, within the
    /// selected card: toward its top with `is_toward_top`, and toward its
    /// bottom otherwise. Returns `false`, moving nothing, for a card that fits
    /// the body and for a card with no further row in that direction.
    fn scroll_within_selected_card(
        &mut self,
        is_toward_top: bool,
        mouse_frame: Option<&MouseFrame>,
    ) -> bool {
        let Some(selected_notification_id) = self.find_open_center_selected_notification_id()
        else {
            return false;
        };
        let Some((notification_center, center_layout)) = self.find_open_center_layout(mouse_frame)
        else {
            return false;
        };
        let notification_view = self.notification_history.build_notification_view();
        let body_rect = center_layout.body_rect;
        let Some(card_row_range) = find_notification_card_row_range(
            notification_view,
            body_rect.size.column_count,
            selected_notification_id,
        ) else {
            return false;
        };
        let body_row_count = usize::from(body_rect.size.row_count);
        if card_row_range.len() <= body_row_count {
            return false;
        }
        let drawn_scroll_row_offset = notification_view.compute_drawn_center_scroll_row_offset(
            body_rect,
            notification_center.scroll_row_offset,
        );
        let step_row_count = body_row_count - 1;
        let scroll_row_offset = if is_toward_top {
            if card_row_range.start >= drawn_scroll_row_offset {
                return false;
            }
            drawn_scroll_row_offset
                .saturating_sub(step_row_count)
                .max(card_row_range.start)
        } else {
            if card_row_range.end <= drawn_scroll_row_offset + body_row_count {
                return false;
            }
            (drawn_scroll_row_offset + step_row_count).min(card_row_range.end - body_row_count)
        };
        self.notification_history
            .set_notification_center_scroll_row_offset(scroll_row_offset);
        true
    }

    /// The tabline's notification button, with the count of unread entries.
    #[must_use]
    pub(crate) fn build_notification_button(&self) -> NotificationButton {
        NotificationButton {
            unread_entry_count: self.notification_history.get_unread_entry_count(),
        }
    }

    /// The shown toast as this viewer draws it: in the corner its
    /// `toast-position` names, with the text rows its preview takes in a box
    /// of the panel width for the pane area of `committed_regions`
    /// ([`compute_notification_panel_column_count`],
    /// [`NotificationToastView::compute_toast_text_rows`]), and slid as far as
    /// its clock says. `None` while no toast shows.
    ///
    /// The text is wrapped only when the toast's text or the panel width
    /// changed since the last ask: a toast that slides wraps its text once.
    ///
    /// [`NotificationToastView::compute_toast_text_rows`]: koshi_renderer::notification::NotificationToastView::compute_toast_text_rows
    #[must_use]
    pub(crate) fn build_notification_toast(
        &self,
        committed_regions: &CommittedRegions,
    ) -> Option<NotificationToast> {
        let (shown_toast, hidden_per_mille) = self.notification_history.find_shown_toast()?;
        let toast_column_count = compute_notification_panel_column_count(
            committed_regions.solved_regions.pane_rect.size.column_count,
        );
        let toast_text_rows = shown_toast.compute_toast_text_rows(toast_column_count);
        Some(NotificationToast {
            toast_position: self.client_config.notifications.toast_position,
            text_row_count: toast_text_rows.text_rows.len() as u16,
            has_more_text_rows: toast_text_rows.has_more_rows,
            hidden_per_mille,
            toast_control: self.find_toast_control(),
        })
    }

    /// The controls the shown toast draws: the focus control while the
    /// toast's entry names a pane the session holds
    /// ([`NotificationHistory::find_toast_focus_pane_id`](crate::notification_history::NotificationHistory::find_toast_focus_pane_id)),
    /// the answer controls while it asks a question
    /// ([`NotificationHistory::find_toast_question_kind`](crate::notification_history::NotificationHistory::find_toast_question_kind)),
    /// and `None` otherwise.
    fn find_toast_control(&self) -> Option<ToastControl> {
        if self
            .notification_history
            .find_toast_focus_pane_id()
            .is_some()
        {
            return Some(ToastControl::FocusPane);
        }
        self.notification_history
            .find_toast_question_kind()
            .map(ToastControl::QuestionAnswers)
    }

    /// The phase lengths this viewer's settings give the toast:
    /// `toast-duration-ms` for the stay phase, and `reduced-motion`.
    fn get_toast_timing(&self) -> ToastTiming {
        ToastTiming {
            stay_duration: Duration::from_millis(u64::from(
                self.client_config.notifications.toast_duration_ms,
            )),
            should_reduce_motion: self.client_config.should_reduce_motion,
        }
    }
}

/// The width of the body of the center that `frame_layout` draws on every
/// cell where it rests (its `drawn_rect` equal to its `center_rect`), with no
/// keybinding hint popup. `None` for every other frame. A center 24 columns
/// wide that slides with `hidden_per_mille` `2` hides no column, and gives
/// `Some(22)`.
fn find_uncovered_center_body_column_count(frame_layout: &FrameLayout<'_>) -> Option<u16> {
    if frame_layout.viewer_chrome.keybinding_hint_popup.is_some() {
        return None;
    }
    let center_layout = find_drawn_notification_center_layout(frame_layout.clone())?;
    if center_layout.drawn_rect != center_layout.center_rect {
        return None;
    }
    Some(center_layout.body_rect.size.column_count)
}

/// `mouse_frame`'s frame layout with `notification_center` shown: the viewer
/// chrome it was painted with, the center set to `notification_center`, and
/// no floating pane tray, no toast and no keybinding hint popup.
fn build_center_frame_layout(
    mouse_frame: &MouseFrame,
    notification_center: NotificationCenter,
) -> FrameLayout<'_> {
    let mut frame_layout = build_frame_layout_without_overlays(mouse_frame);
    std::sync::Arc::make_mut(&mut frame_layout.viewer_chrome).notification_center =
        Some(notification_center);
    frame_layout
}

/// Set `steady_placement` to what a frame painted at `painted_at` drew,
/// `drawn_placement`: a placement equal to the one it holds keeps its
/// `drawn_since`, another placement starts at `painted_at`, and `None`
/// clears it.
fn update_steady_placement<Placement: PartialEq>(
    steady_placement: &mut Option<SteadyPlacement<Placement>>,
    drawn_placement: Option<Placement>,
    painted_at: Instant,
) {
    let Some(drawn_placement) = drawn_placement else {
        *steady_placement = None;
        return;
    };
    let is_same_placement = steady_placement
        .as_ref()
        .is_some_and(|steady_placement| steady_placement.drawn_placement == drawn_placement);
    if !is_same_placement {
        *steady_placement = Some(SteadyPlacement {
            drawn_placement,
            drawn_since: painted_at,
        });
    }
}

/// Whether a placement drawn since `drawn_since` was drawn for
/// [`DOUBLE_CLICK_THRESHOLD_DURATION`] or longer at `current_time`.
fn is_drawn_steadily(drawn_since: Instant, current_time: Instant) -> bool {
    current_time.saturating_duration_since(drawn_since) >= DOUBLE_CLICK_THRESHOLD_DURATION
}

#[cfg(test)]
pub(crate) mod tests;
