//! Where the notification center, the toast and the tabline's notification
//! button sit on screen, and the rows an entry's text wraps into.
//!
//! The center is docked on the right side of the pane area, as tall as the
//! pane area. It draws the floating chrome ([`crate::floating_chrome`]) with
//! the close button, titled `Notifications`. Its body lists one card per
//! entry, newest first, and its last content row holds the labels `Clear all`,
//! while a clear removes an entry, and `Undo clear`, while there is a clear to
//! undo. Each card's top border holds its dismiss button `✕`, and
//! the card of an entry about a pane holds `↗` left of it while the session
//! holds the pane, or `pane closed` once it is gone. The card of a question
//! holds the controls of its answers in place of `✕`
//! ([`QuestionKind::list_answers`]), drawn only when they fit after the
//! corner and one `─`: a 22-column download offer reads
//! `┌──────── Save Deny ─┐`. A `24`-column center:
//!
//! ```text
//! ┌ Notifications ──── ✕ ┐   top border: title and close button
//! │┌──────────────── ✕ ─┐│   a card's top border and its dismiss button
//! ││ [Koshi] Error ×2   ││   the card's header
//! ││ pane …a1b2 killed  ││   the entry's text, wrapped
//! ││ by signal 9        ││
//! │└────────────────────┘│   the card's bottom border
//! │ 3 older              │   the dropped-entries text
//! │ notifications were   │
//! │ dropped              │
//! │      Clear all       │   the clear labels
//! └ Esc close ───── 1/3 ─┘   bottom border: keys and selected card
//! ```
//!
//! The center slides in from past the pane area's right edge when it opens,
//! and slides out again when it closes.
//!
//! The toast is a box of the same width in one corner of the pane area. Its
//! top border holds the entry's header as its title and the close control, with the focus control ` ↗ ` left of
//! it for an entry about a pane the session holds. Its bottom border holds the
//! controls of a question's answers, such as ` Save` and ` Deny` for a
//! download offer. Its body holds up to [`MAX_TOAST_TEXT_ROW_COUNT`] rows of
//! the entry's text, or up to [`MAX_QUESTION_TOAST_TEXT_ROW_COUNT`] rows for a
//! question:
//!
//! ```text
//! ┌ [Koshi] Error ×2 ────── ✕ ┐
//! │ pane …a1b2 killed by      │
//! │ signal 9                  │
//! └───────────────────────────┘
//! ```
//!
//! Every rect here is in screen cells, `(0, 0)` at the viewport's top-left
//! cell.

use std::borrow::Cow;
use std::cell::{Ref, RefCell, RefMut};
use std::collections::{vec_deque, VecDeque};
use std::ops::{Index, Range};
use std::sync::Arc;

use koshi_config::types::ToastPosition;
use koshi_core::geometry::{Point, Rect, Size};
use koshi_core::ids::PaneId;
use koshi_core::notification::{
    NotificationEntry, NotificationId, NotificationSeverity, NotificationSource,
    NotificationSubject, WaitingEditQuestion,
};
use ratatui::layout::Rect as RatatuiRect;
use ratatui::style::Style;
use ratatui::text::Span;

use crate::floating_chrome::{
    compute_floating_content_rect, compute_floating_frame_top, compute_frame_close_control_rect,
    compute_frame_focus_control_rect,
};
use crate::hit_test::{compute_frame_pane_area, compute_viewport_area};
use crate::keybinding_hint_popup::find_keybinding_hint_popup_layout;
use crate::prompt_card::find_prompt_card_layout;
use crate::render::{compute_symbol_display_width, get_text_width};
use crate::snapshot::{FrameLayout, NotificationButton};

/// The widest the center and the toast are: 48 columns.
const MAXIMUM_NOTIFICATION_PANEL_COLUMN_COUNT: u16 = 48;

/// The narrowest the center and the toast are on a pane area at least this
/// wide: 24 columns. A narrower pane area gives them its full width.
const MINIMUM_NOTIFICATION_PANEL_COLUMN_COUNT: u16 = 24;

/// The share of the pane area's width the center and the toast take, as the
/// divisor of that width: a tenth.
const NOTIFICATION_PANEL_PANE_AREA_DIVISOR: u16 = 10;

/// The smallest box the center is drawn in: 10 columns, the narrowest box
/// that draws its close button and a card, and 6 rows, its chrome, one body
/// row and the clear-all row.
const MINIMUM_NOTIFICATION_CENTER_SIZE: Size = Size {
    column_count: 10,
    row_count: 6,
};

/// The narrowest box the toast is drawn in: 10 columns.
const MINIMUM_NOTIFICATION_TOAST_COLUMN_COUNT: u16 = 10;

/// The most text rows a toast that asks no question holds: 2.
pub const MAX_TOAST_TEXT_ROW_COUNT: u16 = 2;

/// The most text rows a question's toast holds: 12.
pub const MAX_QUESTION_TOAST_TEXT_ROW_COUNT: u16 = 12;

/// The rows of a toast that hold no text: its top border and its bottom
/// border.
const TOAST_FRAME_ROW_COUNT: u16 = 2;

/// The border cells at each end of the toast's top border before its close
/// control: a corner and one `─`.
const BORDER_END_COLUMN_COUNT: u16 = 2;

/// The columns on each side of a toast's body row, and of a card's text row:
/// the border and one blank column.
const BODY_SIDE_COLUMN_COUNT: u16 = 2;

/// The rows of a card that hold no text: its top border, its header row and
/// its bottom border.
const CARD_FRAME_ROW_COUNT: usize = 3;

/// The column of a card's dismiss button `✕`, counted back from the card's
/// right edge: ` ✕ `, one `─` and the corner sit right of it.
const CARD_DISMISS_BUTTON_RIGHT_COLUMN_OFFSET: u16 = 4;

/// The center's title on its top border.
pub(crate) const NOTIFICATION_CENTER_TITLE_TEXT: &str = "Notifications";

/// The close control on the top border of the toast.
pub(crate) const NOTIFICATION_TOAST_CLOSE_CONTROL_TEXT: &str = " ✕ ";

/// The control on the bottom border of a question's toast whose text does
/// not show whole. A press on it, as on every other cell of the toast, opens
/// the center at the question's card.
const NOTIFICATION_TOAST_READ_CONTROL_TEXT: &str = " Read";

/// The focus control on the top border of a toast about a pane, left of the
/// close control.
pub(crate) const NOTIFICATION_TOAST_FOCUS_PANE_CONTROL_TEXT: &str = " ↗ ";

/// The columns a card's focus button `↗` sits left of its dismiss button: 2,
/// with one blank column between them.
const CARD_FOCUS_PANE_BUTTON_DISMISS_COLUMN_OFFSET: u16 = 2;

/// The most answers one question offers.
pub const MAX_QUESTION_ANSWER_COUNT: usize = 3;

/// One answer control on the top border of a question's card or toast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuestionAnswer {
    /// ` Save`: save the download offer.
    SaveDownload,
    /// ` Deny`: decline the download offer.
    DenyDownload,
    /// ` Open`: open the targets of the open request once.
    Open,
    /// ` Always`: open the targets of the open request, and trust their URL
    /// scheme from then on.
    AlwaysOpen,
    /// ` Deny`: refuse the open request.
    DenyOpen,
    /// ` Allow once`: allow one viewer socket stream, one clipboard read or one
    /// forward.
    AllowOnce,
    /// ` Always for <server>`: allow every viewer socket stream for this
    /// variable from the server.
    AlwaysShareSocket,
    /// ` Deny`: refuse the viewer socket request.
    DenyShareSocket,
    /// ` Deny`: refuse the clipboard read request.
    DenyClipboardRead,
    /// ` Always`: carry the forward, and every later forward that a pane of the
    /// server asks for to the same target.
    AlwaysAllowForwardTarget,
    /// ` Deny`: refuse to carry the forward.
    DenyForwardStart,
    /// ` Allow`: let the server of the attachment act on this machine.
    AllowRemoteActions,
    /// ` Deny`: keep the server of the attachment from acting on this
    /// machine.
    DenyRemoteActions,
    /// `Deny`: this terminal stays in its session.
    DenyMove,
    /// An answer to a waiting edit of the session folder.
    WaitingEdit(WaitingEditChoice),
    /// ` Send all`: send every saved file that waits for an answer.
    SendAllWaitingEdits,
    /// ` Look at each` or ` Look`: ask about each saved file on its own card.
    LookAtEachWaitingEdit,
}

impl QuestionAnswer {
    /// Whether the answer is a `Deny`: it refuses what the question asks and
    /// changes nothing. Every other answer lets something happen: a toast
    /// offers it only with the whole text of its question, and the center
    /// takes it only after every row of its card was on the screen.
    #[must_use]
    pub fn is_refusal(self) -> bool {
        matches!(
            self,
            QuestionAnswer::DenyDownload
                | QuestionAnswer::DenyOpen
                | QuestionAnswer::DenyShareSocket
                | QuestionAnswer::DenyClipboardRead
                | QuestionAnswer::DenyForwardStart
                | QuestionAnswer::DenyRemoteActions
                | QuestionAnswer::DenyMove
        )
    }
}

/// One answer to a waiting edit of a session folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitingEditChoice {
    /// ` Send`: send the edit to the server.
    Send,
    /// ` Discard` or ` Discard mine`: delete the edit.
    Discard,
    /// ` Show`: show the edit's details, and ask again.
    Show,
    /// ` Overwrite <server>` or ` Mine`: replace the server's file with the
    /// edit.
    Overwrite,
    /// ` Save mine as <file>` or ` Both`: save the edit beside the server's
    /// file.
    SaveCopy,
    /// ` Create it again` or ` Send`: create the server's file with the
    /// edit.
    CreateAgain,
    /// ` Keep it on this machine` or ` Keep`: save the edit in the download
    /// folder of this machine.
    KeepOnViewer,
    /// ` Keep the file` or ` Keep`: send no deletion. The server's file stays, and
    /// the folder shows it again.
    KeepFile,
    /// ` Keep`: change nothing.
    Leave,
}

impl WaitingEditChoice {
    /// The compact text of the choice's control, one blank column first. The
    /// texts of one question fit in 18 columns.
    fn get_compact_control_text(self) -> &'static str {
        match self {
            WaitingEditChoice::Send => " Send",
            WaitingEditChoice::Discard => " Discard",
            WaitingEditChoice::Show => " Show",
            WaitingEditChoice::Overwrite => " Mine",
            WaitingEditChoice::SaveCopy => " Both",
            WaitingEditChoice::CreateAgain => " Send",
            WaitingEditChoice::KeepOnViewer
            | WaitingEditChoice::KeepFile
            | WaitingEditChoice::Leave => " Keep",
        }
    }
}

impl QuestionAnswer {
    /// The text of the answer's control, one blank column first: ` Save`,
    /// ` Deny`, ` Open`, ` Always`, ` Allow once`, ` Allow`, ` Deny`, or the
    /// compact text of a waiting edit choice.
    #[must_use]
    pub fn get_control_text(self) -> &'static str {
        match self {
            QuestionAnswer::SaveDownload => " Save",
            QuestionAnswer::DenyDownload => " Deny",
            QuestionAnswer::Open => " Open",
            QuestionAnswer::AlwaysOpen => " Always",
            QuestionAnswer::DenyOpen => " Deny",
            QuestionAnswer::AllowOnce => " Allow once",
            QuestionAnswer::AlwaysShareSocket => " Always",
            QuestionAnswer::DenyShareSocket => " Deny",
            QuestionAnswer::DenyClipboardRead => " Deny",
            QuestionAnswer::AlwaysAllowForwardTarget => " Always",
            QuestionAnswer::DenyForwardStart => " Deny",
            QuestionAnswer::AllowRemoteActions => " Allow",
            QuestionAnswer::DenyRemoteActions | QuestionAnswer::DenyMove => " Deny",
            QuestionAnswer::WaitingEdit(waiting_edit_choice) => {
                waiting_edit_choice.get_compact_control_text()
            }
            QuestionAnswer::SendAllWaitingEdits => " Send all",
            QuestionAnswer::LookAtEachWaitingEdit => " Look",
        }
    }
}

/// What a question's card or toast asks, which sets its answers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuestionKind {
    /// A download offer.
    Download,
    /// An open request, or a clicked target.
    Open,
    /// An open request whose targets this viewer can open once it trusts
    /// their one URL scheme.
    OpenOrTrustScheme,
    /// A viewer socket request from `server_reference`.
    ViewerSocket {
        /// The server name the question shows.
        server_reference: String,
    },
    /// A clipboard read request.
    ClipboardRead,
    /// A forward that a pane asks this viewer to carry.
    ForwardStart,
    /// A forward that a pane asks this viewer to carry to a TCP port, which
    /// this viewer can allow from then on.
    ForwardStartOrRememberTarget,
    /// Whether the server of the attachment may act on this machine.
    RemoteActions,
    /// Whether this terminal moves to a saved server.
    MoveTerminal,
    /// What becomes of an edit that waits in the session folder.
    WaitingEdit(WaitingEditQuestion),
    /// Whether to send every saved file that waits, or to look at each one.
    WaitingEditSummary,
}

impl QuestionKind {
    /// The text of `question_answer`'s control for this question: the full text
    /// when the full texts of every answer fit in `available_column_count`, and
    /// the compact text otherwise.
    ///
    /// Example: a viewer socket request of `desk` shows ` Allow once Always for
    /// desk Deny` in 36 columns, and ` Yes Always Deny` in 17.
    #[must_use]
    pub fn get_answer_control_text_for_column_count(
        &self,
        question_answer: QuestionAnswer,
        available_column_count: u16,
    ) -> Cow<'static, str> {
        let full_column_count: usize = self
            .list_answers()
            .iter()
            .map(|listed_answer| {
                usize::from(get_text_width(
                    &self.format_full_answer_text(*listed_answer),
                ))
            })
            .sum();
        if full_column_count <= usize::from(available_column_count) {
            self.format_full_answer_text(question_answer)
        } else {
            Cow::Borrowed(self.get_compact_answer_text(question_answer))
        }
    }

    /// The full text of `question_answer`'s control for this question. A text
    /// that names a server or a file holds that name, such as ` Always for
    /// desk` and ` Save mine as report (laptop).pdf`.
    fn format_full_answer_text(&self, question_answer: QuestionAnswer) -> Cow<'static, str> {
        match (self, question_answer) {
            (
                QuestionKind::ViewerSocket { server_reference },
                QuestionAnswer::AlwaysShareSocket,
            ) => Cow::Owned(format!(" Always for {server_reference}")),
            (
                QuestionKind::WaitingEdit(waiting_edit_question),
                QuestionAnswer::WaitingEdit(waiting_edit_choice),
            ) => format_full_waiting_edit_choice_text(waiting_edit_question, waiting_edit_choice),
            (_, QuestionAnswer::LookAtEachWaitingEdit) => Cow::Borrowed(" Look at each"),
            _ => Cow::Borrowed(question_answer.get_control_text()),
        }
    }

    /// The compact text of `question_answer`'s control for this question:
    /// ` Yes` for the `AllowOnce` of a viewer socket request and of a forward
    /// that offers `Always`, and [`QuestionAnswer::get_control_text`] for every
    /// other answer.
    fn get_compact_answer_text(&self, question_answer: QuestionAnswer) -> &'static str {
        match (self, question_answer) {
            (
                QuestionKind::ViewerSocket { .. } | QuestionKind::ForwardStartOrRememberTarget,
                QuestionAnswer::AllowOnce,
            ) => " Yes",
            _ => question_answer.get_control_text(),
        }
    }

    /// The answers, left to right: `SaveDownload` and `DenyDownload` for
    /// `Download`, `Open` and `DenyOpen` for `Open`, and `Open`,
    /// `AlwaysOpen` and `DenyOpen` for `OpenOrTrustScheme`. A viewer socket
    /// request offers `AllowOnce`, `AlwaysShareSocket` and `DenyShareSocket`.
    /// A clipboard read request offers `AllowOnce` and `DenyClipboardRead`.
    /// A forward offers `AllowOnce` and `DenyForwardStart`, with
    /// `AlwaysAllowForwardTarget` between them for
    /// `ForwardStartOrRememberTarget`.
    /// `RemoteActions` offers `AllowRemoteActions` and `DenyRemoteActions`.
    /// `WaitingEdit` offers the choices that
    /// `list_waiting_edit_answers` gives, and `WaitingEditSummary` offers
    /// `SendAllWaitingEdits` and `LookAtEachWaitingEdit`. The first answer never loses a file
    /// or an edit.
    #[must_use]
    pub fn list_answers(&self) -> &'static [QuestionAnswer] {
        match self {
            QuestionKind::Download => &[QuestionAnswer::SaveDownload, QuestionAnswer::DenyDownload],
            QuestionKind::Open => &[QuestionAnswer::Open, QuestionAnswer::DenyOpen],
            QuestionKind::OpenOrTrustScheme => &[
                QuestionAnswer::Open,
                QuestionAnswer::AlwaysOpen,
                QuestionAnswer::DenyOpen,
            ],
            QuestionKind::ViewerSocket { .. } => &[
                QuestionAnswer::AllowOnce,
                QuestionAnswer::AlwaysShareSocket,
                QuestionAnswer::DenyShareSocket,
            ],
            QuestionKind::ClipboardRead => {
                &[QuestionAnswer::AllowOnce, QuestionAnswer::DenyClipboardRead]
            }
            QuestionKind::ForwardStart => {
                &[QuestionAnswer::AllowOnce, QuestionAnswer::DenyForwardStart]
            }
            QuestionKind::ForwardStartOrRememberTarget => &[
                QuestionAnswer::AllowOnce,
                QuestionAnswer::AlwaysAllowForwardTarget,
                QuestionAnswer::DenyForwardStart,
            ],
            QuestionKind::RemoteActions => &[
                QuestionAnswer::AllowRemoteActions,
                QuestionAnswer::DenyRemoteActions,
            ],
            QuestionKind::MoveTerminal => &[QuestionAnswer::AllowOnce, QuestionAnswer::DenyMove],
            QuestionKind::WaitingEdit(waiting_edit_question) => {
                list_waiting_edit_answers(waiting_edit_question)
            }
            QuestionKind::WaitingEditSummary => &[
                QuestionAnswer::SendAllWaitingEdits,
                QuestionAnswer::LookAtEachWaitingEdit,
            ],
        }
    }

    /// The answer that refuses what the question asks: the last answer that
    /// loses no file and no edit. It is the first answer too for the questions
    /// about a changed file, a waiting deletion and an unreadable edit, whose
    /// other answers each lose one.
    #[must_use]
    pub fn get_declining_answer(&self) -> Option<QuestionAnswer> {
        self.list_answers()
            .iter()
            .rev()
            .find(|question_answer| !self.is_losing_answer(**question_answer))
            .copied()
    }

    /// Whether `question_answer` to this question deletes an edit, writes over
    /// the server's changed file, or deletes the server's file.
    fn is_losing_answer(&self, question_answer: QuestionAnswer) -> bool {
        match question_answer {
            QuestionAnswer::WaitingEdit(
                WaitingEditChoice::Discard | WaitingEditChoice::Overwrite,
            ) => true,
            QuestionAnswer::WaitingEdit(WaitingEditChoice::Send) => {
                *self == QuestionKind::WaitingEdit(WaitingEditQuestion::SendDeletion)
            }
            _ => false,
        }
    }

    /// Each answer of `question_kind` with the column its control text
    /// starts at and the text, left to right, for controls that sit side by
    /// side and end right before `controls_end_column` on the top border of
    /// a box whose left corner is at `box_start_column`. No item when the
    /// first control would start before the corner and one `─`, or before the
    /// corner for a `WaitingEdit`. A `Download`
    /// in a box at `57`, ending before column `76`, gives `SaveDownload` at
    /// `63` and `DenyDownload` at `68`.
    pub(crate) fn list_answer_controls(
        &self,
        box_start_column: u16,
        controls_end_column: u16,
    ) -> Vec<(QuestionAnswer, u16, Cow<'static, str>)> {
        // The corner and one `─`; a waiting edit's words may start right after
        // the corner.
        let leading_border_column_count = match self {
            QuestionKind::WaitingEdit(_) => 1,
            _ => 2,
        };
        let least_start_column = box_start_column.saturating_add(leading_border_column_count);
        let available_column_count = controls_end_column.saturating_sub(least_start_column);
        let labels = self
            .list_answers()
            .iter()
            .map(|question_answer| {
                (
                    *question_answer,
                    self.get_answer_control_text_for_column_count(
                        *question_answer,
                        available_column_count,
                    ),
                )
            })
            .collect();
        place_controls(labels, least_start_column, controls_end_column)
    }
}

/// Each of `labels` with the column it starts at, side by side and ending
/// right before `controls_end_column`. No item when the first would start
/// before `least_start_column`.
fn place_controls<Control>(
    labels: Vec<(Control, Cow<'static, str>)>,
    least_start_column: u16,
    controls_end_column: u16,
) -> Vec<(Control, u16, Cow<'static, str>)> {
    let controls_column_count: u16 = labels.iter().map(|(_, label)| get_text_width(label)).sum();
    let Some(mut next_start_column) = controls_end_column
        .checked_sub(controls_column_count)
        .filter(|first_start_column| *first_start_column >= least_start_column)
    else {
        return Vec::new();
    };
    labels
        .into_iter()
        .map(|(control, label)| {
            let start_column = next_start_column;
            next_start_column += get_text_width(&label);
            (control, start_column, label)
        })
        .collect()
}

/// The text on the top border of the card of an entry about a pane the
/// session no longer holds, ending right before the dismiss button's blank
/// column.
pub(crate) const CARD_PANE_CLOSED_TEXT: &str = " pane closed";

/// The cells [`CARD_PANE_CLOSED_TEXT`] takes.
pub(crate) const CARD_PANE_CLOSED_COLUMN_COUNT: u16 = 12;

/// The label on the center's last content row that clears the center.
pub(crate) const NOTIFICATION_CLEAR_ALL_LABEL_TEXT: &str = "Clear all";

/// The center's label that undoes the last clear.
pub(crate) const NOTIFICATION_UNDO_CLEAR_LABEL_TEXT: &str = "Undo clear";

/// The text between the two labels on the center's last content row.
pub(crate) const NOTIFICATION_CLEAR_LABEL_SEPARATOR_TEXT: &str = " · ";

/// The body row of an empty center.
pub(crate) const NO_NOTIFICATIONS_TEXT: &str = "Nothing needs you.";

/// The columns of the center and the toast in a pane area
/// `pane_area_column_count` columns wide: a tenth of it, from 24 to 48
/// columns, and the full width below 24. `80` gives `24`, `300` gives `30`,
/// `600` gives `48`, and `20` gives `20`.
#[must_use]
pub fn compute_notification_panel_column_count(pane_area_column_count: u16) -> u16 {
    if pane_area_column_count < MINIMUM_NOTIFICATION_PANEL_COLUMN_COUNT {
        return pane_area_column_count;
    }
    (pane_area_column_count / NOTIFICATION_PANEL_PANE_AREA_DIVISOR).clamp(
        MINIMUM_NOTIFICATION_PANEL_COLUMN_COUNT,
        MAXIMUM_NOTIFICATION_PANEL_COLUMN_COUNT,
    )
}

/// Where the parts of an open notification center sit, in screen cells.
///
/// The parts are placed in `center_rect`, where the center rests. While the
/// center slides, it covers `drawn_rect`: the same box moved right, cut at
/// the pane area's right edge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotificationCenterLayout {
    /// The center's box where it rests, docked at the pane area's right edge,
    /// its floating chrome included.
    pub center_rect: Rect,
    /// The screen cells the center covers this frame: `center_rect` moved
    /// right by the columns the slide hides, cut at the pane area's right
    /// edge. Equal to `center_rect` while the center is in place.
    pub drawn_rect: Rect,
    /// The top border cells the title `Notifications` may take. `None` when
    /// the top border has no title cell.
    pub title_rect: Option<Rect>,
    /// The cells the cards and the center's own text take: the content rows
    /// above the clear-all row, between the side borders.
    pub body_rect: Rect,
    /// The label `Clear all` on the last content row. `None` while a clear
    /// removes nothing.
    pub clear_all_rect: Option<Rect>,
    /// The label `Undo clear` on the last content row. `None` with no clear
    /// to undo. With both labels, the row reads `Clear all · Undo clear`. The
    /// labels are centered together and cut to the row.
    pub undo_clear_rect: Option<Rect>,
}

impl NotificationCenterLayout {
    /// The cell of the center at rest that the slide draws at `screen_point`,
    /// or `None` when `screen_point` lies outside `drawn_rect`. With the
    /// center at rest at `(56, 1)` and drawn 8 columns right of it,
    /// `(70, 5)` gives `(62, 5)`.
    #[must_use]
    pub fn find_resting_point(&self, screen_point: Point) -> Option<Point> {
        if !self.drawn_rect.is_point_inside(screen_point) {
            return None;
        }
        Some(Point {
            column: screen_point.column
                - (self.drawn_rect.origin.column - self.center_rect.origin.column),
            row: screen_point.row,
        })
    }
}

/// Where the open center of `frame_layout.viewer_chrome.notification_center`
/// sits.
///
/// The center rests on the right side of the pane area: it is
/// [`compute_notification_panel_column_count`] of the pane area's width wide,
/// and as tall as the pane area. Its top border holds the title cells and the
/// close button of the floating chrome ([`crate::floating_chrome`]). Its
/// content rows above the last one are the body, and the last content row
/// holds `Clear all` and `Undo clear`. Of its width, `hidden_per_mille` thousandths, rounded to
/// the nearest column, lie past the pane area's right edge and are not drawn.
///
/// `None` while the viewer's center is closed, when the viewport has no cell,
/// every pane is suppressed, or the box would be narrower than 10 columns or
/// shorter than 6 rows.
///
/// An `80x24` viewport with a pane area at `(0, 1)` `80x22` gives the center
/// at `(56, 1)` `24x22`, its title at `(58, 1)` `17x1`, its body at
/// `(57, 2)` `22x19` and `Clear all` at `(63, 21)` `9x1`. Half hidden, it draws its 12 left columns at `(68, 1)`.
#[must_use]
pub fn find_drawn_notification_center_layout(
    frame_layout: FrameLayout<'_>,
) -> Option<NotificationCenterLayout> {
    let notification_center = frame_layout.viewer_chrome.notification_center?;
    let pane_area = find_notification_pane_area(frame_layout.clone())?;
    let center_column_count = compute_notification_panel_column_count(pane_area.width);
    if center_column_count < MINIMUM_NOTIFICATION_CENTER_SIZE.column_count
        || pane_area.height < MINIMUM_NOTIFICATION_CENTER_SIZE.row_count
    {
        return None;
    }
    let center_rect = Rect::from_origin_and_size(
        Point {
            column: pane_area.right() - center_column_count,
            row: pane_area.y,
        },
        Size {
            column_count: center_column_count,
            row_count: pane_area.height,
        },
    );
    let hidden_column_count =
        compute_hidden_column_count(center_column_count, notification_center.hidden_per_mille);
    let drawn_rect = Rect::from_origin_and_size(
        Point {
            column: center_rect.origin.column + hidden_column_count,
            row: center_rect.origin.row,
        },
        Size {
            column_count: center_column_count - hidden_column_count,
            row_count: center_rect.size.row_count,
        },
    );
    let frame_top = compute_floating_frame_top(center_rect);
    let content_rect = compute_floating_content_rect(center_rect);
    let clear_label_row = content_rect.origin.row + content_rect.size.row_count - 1;
    let clear_all_column_count = if notification_center.has_clearable_entries {
        get_text_width(NOTIFICATION_CLEAR_ALL_LABEL_TEXT)
    } else {
        0
    };
    let undo_clear_column_count = if notification_center.has_cleared_entries {
        get_text_width(NOTIFICATION_UNDO_CLEAR_LABEL_TEXT)
    } else {
        0
    };
    let separator_column_count = if clear_all_column_count > 0 && undo_clear_column_count > 0 {
        get_text_width(NOTIFICATION_CLEAR_LABEL_SEPARATOR_TEXT)
    } else {
        0
    };
    let labels_column_count =
        clear_all_column_count + separator_column_count + undo_clear_column_count;
    let content_end_column = content_rect.origin.column + content_rect.size.column_count;
    let labels_start_column = content_rect.origin.column
        + content_rect
            .size
            .column_count
            .saturating_sub(labels_column_count)
            / 2;
    let build_label_rect = |start_column: u16, label_column_count: u16| {
        let shown_column_count =
            label_column_count.min(content_end_column.saturating_sub(start_column));
        (shown_column_count > 0)
            .then(|| build_row_rect(start_column, clear_label_row, shown_column_count))
    };
    Some(NotificationCenterLayout {
        center_rect,
        drawn_rect,
        title_rect: frame_top.title_rect,
        body_rect: Rect::from_origin_and_size(
            content_rect.origin,
            Size {
                column_count: content_rect.size.column_count,
                row_count: content_rect.size.row_count - 1,
            },
        ),
        clear_all_rect: build_label_rect(labels_start_column, clear_all_column_count),
        undo_clear_rect: build_label_rect(
            labels_start_column + clear_all_column_count + separator_column_count,
            undo_clear_column_count,
        ),
    })
}

/// Where a toast sits and which of its cells one frame draws, in screen
/// cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotificationToastLayout {
    /// The toast's box once it has slid in, border ring included.
    pub toast_rect: Rect,
    /// The screen cells the toast covers this frame: the part of the box,
    /// moved toward its side edge by the hidden columns, that lies inside the
    /// pane area.
    pub drawn_rect: Rect,
    /// The column of the box, counted from its left edge, that this frame
    /// draws on `drawn_rect`'s first column.
    pub first_drawn_box_column: u16,
    /// The close control ` ✕ ` on the top border, where this frame draws it.
    /// `None` while any of its cells lies past the side edge.
    pub close_rect: Option<Rect>,
    /// The focus control ` ↗ ` on the top border, where this frame draws it.
    /// `None` for a toast whose control is not [`ToastControl::FocusPane`],
    /// and while any of its cells lies past the side edge.
    pub focus_pane_rect: Option<Rect>,
    /// The answer controls on the bottom border, left to right, each where this
    /// frame draws it. Every item is `None` for a toast whose control is not
    /// [`ToastControl::QuestionAnswers`] and for a box too narrow for every
    /// control. One item is `None` while any cell of its control lies past
    /// the side edge, and the items past the question's answer count are
    /// `None`.
    pub question_answer_rects: [Option<(QuestionAnswer, Rect)>; MAX_QUESTION_ANSWER_COUNT],
    /// Whether the box holds every row of the toast's text. A question whose
    /// text it does not hold whole offers only its `Deny` answer and
    /// the control ` Read`.
    pub is_text_whole: bool,
}

/// What the borders of a toast hold besides its title and its close control:
/// the focus control on the top border, or the answer controls on the bottom
/// border.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToastControl {
    /// The focus control ` ↗ `: the toast shows an entry about a pane the
    /// session holds.
    FocusPane,
    /// The controls of the question's answers
    /// ([`QuestionKind::list_answers`]): the toast shows a question this
    /// viewer has not answered.
    QuestionAnswers(QuestionKind),
}

/// Whether `frame_layout` has room for the box of the toast
/// `frame_layout.viewer_chrome.notification_toast` in any slide position:
/// the viewport has a cell, a pane shows, and the pane area holds a box
/// [`compute_notification_panel_column_count`] columns wide, at least 10,
/// and tall enough for the toast's border rows and the first row of its text.
/// That is 3 rows for a toast with a text row, and 2 rows for a toast with none
/// and while no toast shows. The toast's clock runs
/// only while this holds.
///
/// Example: an `80x4` viewport, a pane area 2 rows tall, has room for a
/// toast of no text row and no room for a toast of 1 text row.
#[must_use]
pub fn has_notification_toast_room(frame_layout: FrameLayout<'_>) -> bool {
    let first_text_row_count = frame_layout
        .viewer_chrome
        .notification_toast
        .as_ref()
        .map_or(0, |notification_toast| {
            notification_toast.text_row_count.min(1)
        });
    find_notification_pane_area(frame_layout.clone()).is_some_and(|pane_area| {
        compute_notification_panel_column_count(pane_area.width)
            >= MINIMUM_NOTIFICATION_TOAST_COLUMN_COUNT
            && pane_area.height >= TOAST_FRAME_ROW_COUNT + first_text_row_count
    })
}

/// Where the toast of `frame_layout.viewer_chrome.notification_toast` sits.
///
/// The box is as wide as the center, and as tall as its text rows and its two
/// border rows. A pane area too short for every text row
/// keeps the text rows that fit. The box sits in the corner of the pane area
/// its `toast_position` names. Of its width, `hidden_per_mille` thousandths,
/// rounded to the nearest column, lie past the side edge of that corner: past
/// the right edge for a right corner, and past the left edge for a left
/// corner. Those columns are not drawn.
///
/// `None` while the viewer shows no toast, when the frame has no room for the
/// toast ([`has_notification_toast_room`]), or every column of the box lies
/// past the edge.
///
/// A toast of no text row at `top-right` over a pane area at `(0, 1)` `80x22`
/// sits at `(56, 1)` `24x2`, with its close control at `(76, 1)` and, for a
/// toast about a pane, its focus control at `(73, 1)`. A toast about a
/// download offer has its save control at `(68, 2)` and its deny control at
/// `(73, 2)`. Half hidden, it draws its 12 left columns at `(68, 1)`, and both
/// answer controls lie past the edge. A toast of 2 text rows over a pane area
/// 3 rows tall keeps 1 text row.
#[must_use]
pub fn find_drawn_notification_toast_layout(
    frame_layout: FrameLayout<'_>,
) -> Option<NotificationToastLayout> {
    let notification_toast = frame_layout
        .viewer_chrome
        .notification_toast
        .as_ref()
        .cloned()?;
    if !has_notification_toast_room(frame_layout.clone()) {
        return None;
    }
    let pane_area = find_notification_pane_area(frame_layout.clone())?;
    let toast_column_count = compute_notification_panel_column_count(pane_area.width);
    let shown_text_row_count = notification_toast
        .text_row_count
        .min(pane_area.height - TOAST_FRAME_ROW_COUNT);
    let toast_row_count = shown_text_row_count + TOAST_FRAME_ROW_COUNT;
    let is_text_whole = !notification_toast.has_more_text_rows
        && shown_text_row_count == notification_toast.text_row_count;
    let is_right_corner = matches!(
        notification_toast.toast_position,
        ToastPosition::TopRight | ToastPosition::BottomRight
    );
    let is_top_corner = matches!(
        notification_toast.toast_position,
        ToastPosition::TopRight | ToastPosition::TopLeft
    );
    let toast_rect = Rect::from_origin_and_size(
        Point {
            column: if is_right_corner {
                pane_area.right() - toast_column_count
            } else {
                pane_area.x
            },
            row: if is_top_corner {
                pane_area.y
            } else {
                pane_area.bottom() - toast_row_count
            },
        },
        Size {
            column_count: toast_column_count,
            row_count: toast_row_count,
        },
    );
    let hidden_column_count =
        compute_hidden_column_count(toast_column_count, notification_toast.hidden_per_mille);
    let drawn_column_count = toast_column_count - hidden_column_count;
    if drawn_column_count == 0 {
        return None;
    }
    let (drawn_start_column, first_drawn_box_column) = if is_right_corner {
        (toast_rect.origin.column + hidden_column_count, 0)
    } else {
        (toast_rect.origin.column, hidden_column_count)
    };
    let drawn_rect = Rect::from_origin_and_size(
        Point {
            column: drawn_start_column,
            row: toast_rect.origin.row,
        },
        Size {
            column_count: drawn_column_count,
            row_count: toast_row_count,
        },
    );
    let find_drawn_control_rect = |box_control_rect: Rect| {
        let box_control_start_column = box_control_rect.origin.column - toast_rect.origin.column;
        let control_column_count = box_control_rect.size.column_count;
        let is_control_drawn = box_control_start_column >= first_drawn_box_column
            && box_control_start_column + control_column_count
                <= first_drawn_box_column + drawn_column_count;
        is_control_drawn.then(|| {
            build_row_rect(
                drawn_start_column + box_control_start_column - first_drawn_box_column,
                box_control_rect.origin.row,
                control_column_count,
            )
        })
    };
    let mut question_answer_rects = [None; MAX_QUESTION_ANSWER_COUNT];
    if let Some(ToastControl::QuestionAnswers(question_kind)) =
        notification_toast.toast_control.as_ref()
    {
        // An answer that lets something happen takes a press only while the
        // whole box shows with nothing over it.
        let is_in_the_open = hidden_column_count == 0
            && !is_toast_covered(frame_layout.clone(), pane_area, toast_rect);
        let answer_controls = list_toast_bottom_controls(toast_rect, question_kind, is_text_whole)
            .into_iter()
            .filter_map(|(question_answer, answer_rect, _)| Some((question_answer?, answer_rect)));
        for (answer_index, (question_answer, answer_rect)) in answer_controls.enumerate() {
            question_answer_rects[answer_index] = find_drawn_control_rect(answer_rect)
                .filter(|_| question_answer.is_refusal() || is_in_the_open)
                .map(|drawn_answer_rect| (question_answer, drawn_answer_rect));
        }
    }
    Some(NotificationToastLayout {
        toast_rect,
        drawn_rect,
        first_drawn_box_column,
        close_rect: find_drawn_control_rect(compute_frame_close_control_rect(toast_rect)),
        focus_pane_rect: match notification_toast.toast_control.as_ref() {
            Some(ToastControl::FocusPane) => {
                find_drawn_control_rect(compute_frame_focus_control_rect(toast_rect))
            }
            Some(ToastControl::QuestionAnswers(_)) | None => None,
        },
        question_answer_rects,
        is_text_whole,
    })
}

/// Whether the prompt card or the keybinding hint popup draws over a cell of
/// `toast_rect`.
fn is_toast_covered(
    frame_layout: FrameLayout<'_>,
    pane_area: RatatuiRect,
    toast_rect: Rect,
) -> bool {
    let viewport_area = compute_viewport_area(frame_layout.clone());
    let viewer_chrome = &frame_layout.viewer_chrome;
    let card_rect = viewer_chrome
        .prompt_card
        .as_ref()
        .and_then(|prompt_card| find_prompt_card_layout(prompt_card, pane_area))
        .map(|card_layout| card_layout.card_rect);
    let popup_rect = viewer_chrome
        .keybinding_hint_popup
        .and_then(|keybinding_hint_popup| {
            find_keybinding_hint_popup_layout(
                Size {
                    column_count: viewport_area.width,
                    row_count: viewport_area.height,
                },
                keybinding_hint_popup.content_size,
            )
        })
        .map(|popup_layout| popup_layout.popup_rect);
    let toast_area = RatatuiRect::new(
        toast_rect.origin.column,
        toast_rect.origin.row,
        toast_rect.size.column_count,
        toast_rect.size.row_count,
    );
    [card_rect, popup_rect]
        .into_iter()
        .flatten()
        .any(|cover_rect| {
            toast_area.intersects(RatatuiRect::new(
                cover_rect.origin.column,
                cover_rect.origin.row,
                cover_rect.size.column_count,
                cover_rect.size.row_count,
            ))
        })
}

/// The columns of a box `box_column_count` columns wide that lie past its
/// side edge when `hidden_per_mille` thousandths of it do, rounded to the
/// nearest column. A value above `1000` counts as `1000`. `24` columns at
/// `500` gives `12`, and at `521` gives `13`.
fn compute_hidden_column_count(box_column_count: u16, hidden_per_mille: u16) -> u16 {
    ((u32::from(box_column_count) * u32::from(hidden_per_mille.min(1000)) + 500) / 1000) as u16
}

/// The tabline's notification button text: ` ● ` with no unread entry, ` ●3 `
/// with 3, and ` ●99+ ` with more than 99. `●` (`U+25CF`) has East Asian
/// ambiguous width, and koshi draws it one cell wide.
#[must_use]
pub fn format_notification_button_text(
    notification_button: NotificationButton,
) -> Cow<'static, str> {
    match notification_button.unread_entry_count {
        0 => Cow::Borrowed(" ● "),
        unread_entry_count @ 1..=99 => Cow::Owned(format!(" ●{unread_entry_count} ")),
        _ => Cow::Borrowed(" ●99+ "),
    }
}

/// The text every notification of koshi's own starts with.
const CORE_SOURCE_LABEL_TEXT: &str = "[Koshi]";

/// The word for a severity: `Info`, `Warning` or `Error`.
#[must_use]
pub fn format_notification_severity(notification_severity: NotificationSeverity) -> &'static str {
    match notification_severity {
        NotificationSeverity::Info => "Info",
        NotificationSeverity::Warning => "Warning",
        NotificationSeverity::Error => "Error",
    }
}

/// An entry's header. Koshi's own entry reads `[Koshi] Error` for one post and
/// `[Koshi] Warning ×3` for three posts merged into it. A program's entry
/// starts with the severity and the count, then ` · ` and the pane label as
/// it is: `Info · cargo test`, and `Warning ×3 · cargo test`. No program's
/// header starts with `[Koshi]`, and a header too wide for its row loses the
/// end of the pane label first.
#[must_use]
pub fn format_notification_header(notification_entry: &NotificationEntry) -> String {
    let severity_word = format_notification_severity(notification_entry.severity);
    let repeat_text = if notification_entry.repeat_count > 1 {
        format!(" ×{}", notification_entry.repeat_count)
    } else {
        String::new()
    };
    match &notification_entry.source {
        NotificationSource::Core => {
            format!("{CORE_SOURCE_LABEL_TEXT} {severity_word}{repeat_text}")
        }
        NotificationSource::Program { pane_label } => {
            format!("{severity_word}{repeat_text} · {pane_label}")
        }
    }
}

/// The text of a toast that counts `notification_count` entries the toast
/// queue did not preview: `36 more notifications in the center`, and
/// `1 more notification in the center`.
#[must_use]
pub fn format_toast_summary_text(notification_count: usize) -> String {
    if notification_count == 1 {
        "1 more notification in the center".to_string()
    } else {
        format!("{notification_count} more notifications in the center")
    }
}

/// The text of the center's row that counts `dropped_entry_count` entries the
/// viewer can no longer show: `3 older notifications were dropped`, and
/// `1 older notification was dropped`.
#[must_use]
pub fn format_dropped_notifications_text(dropped_entry_count: u64) -> String {
    if dropped_entry_count == 1 {
        "1 older notification was dropped".to_string()
    } else {
        format!("{dropped_entry_count} older notifications were dropped")
    }
}

/// The rows `text` takes in rows `column_count` cells wide, top first.
///
/// The words of `text` are its runs of characters that are neither a space nor
/// a control character. Each row holds the most words that fit, one space
/// between two words. A word that does not fit after the words of its row
/// starts the next row. A word wider than a row is cut between two graphemes
/// where the row is full, and a grapheme wider than a whole row takes a row
/// alone. Text with no word takes no row.
///
/// In 10 columns, `pane …a1b2 killed by signal 9.` gives `pane …a1b2`, `killed
/// by`, `signal 9`, and `abcdefghijkl` gives `abcdefghij`, `kl`. In 1 column,
/// `世界` gives `世`, `界`, and `e◌́x` (`e` `U+0301` `x`) gives `é`, `x`.
#[must_use]
pub fn wrap_text_rows(text: &str, column_count: u16) -> Vec<String> {
    wrap_text_rows_up_to(text, column_count, usize::MAX)
}

/// The first `max_row_count` rows [`wrap_text_rows`] gives for `text` in rows
/// `column_count` cells wide. The wrap stops at the row `max_row_count` ends,
/// and reads none of the text after it. With a `max_row_count` of 2, in 10
/// columns, `pane …a1b2 killed by signal 9.` gives `pane …a1b2`, `killed by`.
fn wrap_text_rows_up_to(text: &str, column_count: u16, max_row_count: usize) -> Vec<String> {
    let words = text
        .split(|character: char| character == ' ' || character.is_control())
        .filter(|word| !word.is_empty());
    wrap_word_rows_up_to(words, " ", column_count, max_row_count)
}

/// The first `max_row_count` rows that `words` take, in order, in rows
/// `column_count` cells wide, with `word_separator` between two words of one
/// row.
///
/// Each row holds the most words that fit. A word that does not fit after the
/// words of its row starts the next row. A word wider than a row is cut
/// between two graphemes where the row is full, and a grapheme wider than a
/// whole row takes a row alone. No word takes no row.
///
/// In 9 columns with no separator, `Ctrl+`, `PageUp|` and `PageDown` give
/// `Ctrl+`, `PageUp|`, `PageDown`.
pub(crate) fn wrap_word_rows_up_to<'word>(
    words: impl IntoIterator<Item = &'word str>,
    word_separator: &str,
    column_count: u16,
    max_row_count: usize,
) -> Vec<String> {
    let separator_column_count = get_text_width(word_separator);
    let mut text_rows = Vec::new();
    let mut row_text = String::new();
    let mut row_column_count: u16 = 0;
    for word in words {
        let word_column_count = get_text_width(word);
        if !row_text.is_empty() {
            let joined_column_count = row_column_count
                .saturating_add(separator_column_count)
                .saturating_add(word_column_count);
            if joined_column_count <= column_count {
                row_text.push_str(word_separator);
                row_text.push_str(word);
                row_column_count = joined_column_count;
                continue;
            }
            text_rows.push(std::mem::take(&mut row_text));
            if text_rows.len() == max_row_count {
                return text_rows;
            }
            row_column_count = 0;
        }
        for styled_grapheme in Span::raw(word).styled_graphemes(Style::default()) {
            let grapheme_column_count = compute_symbol_display_width(styled_grapheme.symbol);
            if !row_text.is_empty()
                && row_column_count.saturating_add(grapheme_column_count) > column_count
            {
                text_rows.push(std::mem::take(&mut row_text));
                if text_rows.len() == max_row_count {
                    return text_rows;
                }
                row_column_count = 0;
            }
            row_text.push_str(styled_grapheme.symbol);
            row_column_count = row_column_count.saturating_add(grapheme_column_count);
        }
    }
    if !row_text.is_empty() {
        text_rows.push(row_text);
    }
    text_rows
}

/// The rows a toast's text takes under its header row.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToastTextRows {
    /// The first rows [`wrap_text_rows`] gives in the toast's body columns,
    /// top first: at most the row limit asked for.
    pub text_rows: Vec<String>,
    /// Whether the text wraps to more rows than `text_rows` holds. The toast
    /// then ends its last row in `…`.
    pub has_more_rows: bool,
}

impl ToastTextRows {
    /// The rows `text` takes under the header row of a toast
    /// `toast_column_count` columns wide that holds at most
    /// `max_text_row_count` of them. The wrap reads `text` only up to the end
    /// of the row after the last row the toast holds.
    ///
    /// Example: in a `14`-column toast that holds `2` rows, `pane …a1b2 killed
    /// by signal 9.` gives `pane …a1b2`, `killed by` and more rows, and `pane
    /// …a1b2 exited 2` gives `pane …a1b2`, `exited 2` and no more row.
    #[must_use]
    pub fn from_text(text: &str, toast_column_count: u16, max_text_row_count: u16) -> Self {
        let body_column_count = toast_column_count.saturating_sub(2 * BODY_SIDE_COLUMN_COUNT);
        let shown_row_count = usize::from(max_text_row_count);
        let mut text_rows = wrap_text_rows_up_to(text, body_column_count, shown_row_count + 1);
        let has_more_rows = text_rows.len() > shown_row_count;
        text_rows.truncate(shown_row_count);
        ToastTextRows {
            text_rows,
            has_more_rows,
        }
    }
}

/// The text, toast width, row limit and rows of the last ask of a
/// [`ToastTextRowCache`].
#[derive(Debug, Clone, Default)]
struct CachedToastTextRows {
    /// The text asked for.
    text: String,
    /// The toast width asked for, in columns.
    toast_column_count: u16,
    /// The most text rows asked for.
    max_text_row_count: u16,
    /// The rows of `text` in a toast `toast_column_count` columns wide that
    /// holds at most `max_text_row_count` of them.
    toast_text_rows: ToastTextRows,
}

/// The rows of the last toast text asked for, kept for the next ask with the
/// same text, toast width and row limit. A new cache holds the rows of an
/// empty text, which takes no row.
#[derive(Debug, Clone, Default)]
pub struct ToastTextRowCache {
    /// The last ask and its rows.
    cached_text_rows: RefCell<CachedToastTextRows>,
}

impl ToastTextRowCache {
    /// The rows `text` takes under the header row of a toast
    /// `toast_column_count` columns wide that holds at most
    /// `max_text_row_count` of them ([`ToastTextRows::from_text`]). The text is
    /// wrapped only when the last ask had another text, width or row limit.
    ///
    /// Example: a toast that slides for one second asks 20 times for the same
    /// text at the same width, and the text is wrapped once.
    #[must_use]
    pub fn compute_toast_text_rows(
        &self,
        text: &str,
        toast_column_count: u16,
        max_text_row_count: u16,
    ) -> Ref<'_, ToastTextRows> {
        let is_cached = {
            let cached_text_rows = self.cached_text_rows.borrow();
            cached_text_rows.toast_column_count == toast_column_count
                && cached_text_rows.max_text_row_count == max_text_row_count
                && cached_text_rows.text == text
        };
        if !is_cached {
            *self.cached_text_rows.borrow_mut() = CachedToastTextRows {
                text: text.to_owned(),
                toast_column_count,
                max_text_row_count,
                toast_text_rows: ToastTextRows::from_text(
                    text,
                    toast_column_count,
                    max_text_row_count,
                ),
            };
        }
        Ref::map(self.cached_text_rows.borrow(), |cached_text_rows| {
            &cached_text_rows.toast_text_rows
        })
    }
}

/// One entry the notification center lists, whether the pane it is about is
/// gone, and the rows its text wraps to ([`wrap_text_rows`]) in the text
/// width last asked for.
///
/// The entry does not change after this type takes it. The rows are kept for
/// one text width: asking again for that width reads them, and asking for
/// another width wraps the text again and keeps the new rows.
#[derive(Debug, Clone)]
pub struct NotificationCenterEntry {
    /// The entry.
    notification_entry: NotificationEntry,
    /// Whether the session no longer holds the pane the entry is about.
    /// `false` for an entry about no pane.
    is_subject_pane_closed: bool,
    /// The last rows taken, or `None` before any were taken.
    wrapped_text: RefCell<Option<WrappedEntryText>>,
}

/// What the top border of an entry's card holds left of its dismiss button.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CardControl {
    /// The focus button `↗`, which focuses this pane.
    FocusPane(PaneId),
    /// The text `pane closed`: the session no longer holds the pane.
    PaneClosed,
    /// The buttons of a question's answers ([`QuestionKind::list_answers`]),
    /// in place of the dismiss button.
    QuestionAnswers(QuestionKind),
}

/// Two entries are equal when their entries and whether their panes are gone
/// are equal, whatever rows each one keeps.
impl PartialEq for NotificationCenterEntry {
    fn eq(&self, other: &Self) -> bool {
        self.notification_entry == other.notification_entry
            && self.is_subject_pane_closed == other.is_subject_pane_closed
    }
}

impl Eq for NotificationCenterEntry {}

/// The rows an entry's text wraps to in rows `text_column_count` cells wide.
#[derive(Debug, Clone)]
struct WrappedEntryText {
    /// The text width the text was wrapped at.
    text_column_count: u16,
    /// The rows the text wrapped to, top first.
    text_rows: Vec<String>,
}

impl NotificationCenterEntry {
    /// `notification_entry`, about a pane the session holds when it is about
    /// a pane, with no rows taken.
    #[must_use]
    pub fn from_notification_entry(notification_entry: NotificationEntry) -> Self {
        NotificationCenterEntry {
            notification_entry,
            is_subject_pane_closed: false,
            wrapped_text: RefCell::new(None),
        }
    }

    /// The entry.
    #[must_use]
    pub fn get_notification_entry(&self) -> &NotificationEntry {
        &self.notification_entry
    }

    /// What the card's top border holds left of its dismiss button: the focus
    /// button for the pane the entry is about while the session holds it,
    /// `pane closed` once it is gone, the answer buttons of an entry that asks
    /// a question ([`find_question_kind`]), and `None` for every other entry.
    #[must_use]
    pub fn find_card_control(&self) -> Option<CardControl> {
        let notification_subject = self.notification_entry.subject.as_ref()?;
        match notification_subject {
            NotificationSubject::Pane { .. } if self.is_subject_pane_closed => {
                Some(CardControl::PaneClosed)
            }
            NotificationSubject::Pane { pane_id, .. } => Some(CardControl::FocusPane(*pane_id)),
            NotificationSubject::DownloadOffer { .. }
            | NotificationSubject::OpenRequest { .. }
            | NotificationSubject::ViewerSocketRequest { .. }
            | NotificationSubject::ClipboardReadRequest { .. }
            | NotificationSubject::ForwardStartRequest { .. }
            | NotificationSubject::RemoteActionRequest
            | NotificationSubject::MoveRequest
            | NotificationSubject::WaitingEdit { .. }
            | NotificationSubject::WaitingEditSummary => {
                find_question_kind(notification_subject).map(CardControl::QuestionAnswers)
            }
            NotificationSubject::Client(_) => None,
        }
    }

    /// The pane the card's focus button `↗` focuses: the pane the entry is
    /// about while the session holds it. `None` for an entry about no pane
    /// and for a card that shows `pane closed`
    /// ([`find_card_control`](Self::find_card_control)).
    #[must_use]
    pub fn find_focus_pane_id(&self) -> Option<PaneId> {
        match self.find_card_control()? {
            CardControl::FocusPane(pane_id) => Some(pane_id),
            CardControl::PaneClosed | CardControl::QuestionAnswers(_) => None,
        }
    }

    /// The rows the entry's text wraps to in rows `text_column_count` cells
    /// wide ([`wrap_text_rows`]), top first. The text is wrapped only when the
    /// last rows were taken at another width or none were taken.
    ///
    /// Example: `pane …a1b2 killed by signal 9.` gives `pane …a1b2`, `killed
    /// by` and `signal 9` at `10` columns. A second ask at `10` reads those
    /// rows with no wrap, and an ask at `40` wraps again and gives one row.
    #[must_use]
    pub fn list_text_rows(&self, text_column_count: u16) -> Ref<'_, [String]> {
        let is_wrapped = self
            .wrapped_text
            .borrow()
            .as_ref()
            .is_some_and(|wrapped_text| wrapped_text.text_column_count == text_column_count);
        if !is_wrapped {
            *self.wrapped_text.borrow_mut() = Some(WrappedEntryText {
                text_column_count,
                text_rows: wrap_text_rows(&self.notification_entry.text, text_column_count),
            });
        }
        Ref::map(
            self.wrapped_text.borrow(),
            |wrapped_text| match wrapped_text {
                Some(wrapped_text) => wrapped_text.text_rows.as_slice(),
                None => &[],
            },
        )
    }

    /// The rows the entry's card takes in a body `body_column_count` columns
    /// wide: its top border, its header row, its text rows
    /// ([`list_text_rows`](Self::list_text_rows) in the card's text width) and
    /// its bottom border. `pane …a1b2 killed by signal 9.` gives `5` in a
    /// `22`-column body.
    #[must_use]
    pub fn count_card_rows(&self, body_column_count: u16) -> usize {
        CARD_FRAME_ROW_COUNT
            + self
                .list_text_rows(compute_card_text_column_count(body_column_count))
                .len()
    }
}

/// Every entry the notification center lists, oldest first, with the rows the
/// center counted and drew from them.
///
/// [`add_newest_center_entry`](Self::add_newest_center_entry),
/// [`add_oldest_center_entry`](Self::add_oldest_center_entry),
/// [`remove_center_entry_at`](Self::remove_center_entry_at),
/// [`retain_center_entries`](Self::retain_center_entries) and
/// [`mark_subject_panes_closed`](Self::mark_subject_panes_closed) are the
/// only changes to the entries. Each of the first three drops the counted rows
/// and the kept body rows, and the fourth drops the kept body rows.
#[derive(Debug, Clone, Default)]
pub struct NotificationCenterEntries {
    /// The entries, oldest first.
    center_entries: VecDeque<NotificationCenterEntry>,
    /// The rows of the newest cards and of the center's own text, counted as
    /// far as an ask needed.
    counted_center_rows: RefCell<CountedCenterRows>,
    /// The body rows last worked out, or `None` before the first and after
    /// each change to the entries.
    center_body_rows: RefCell<Option<NotificationCenterBodyRows>>,
}

/// The rows the center counted in a body `body_column_count` columns wide:
/// the newest cards, newest first, and the center's own text.
///
/// Example: in a `22`-column body, cards of 4, 5 and 4 rows, newest first,
/// counted in full give `card_row_ends` `[4, 9, 13]`.
#[derive(Debug, Clone, Default)]
struct CountedCenterRows {
    /// The body width the rows were counted in.
    body_column_count: u16,
    /// The body row after each counted card, newest card first: item `n`
    /// holds the rows of the newest `n + 1` cards.
    card_row_ends: Vec<usize>,
    /// The rows of the center's own text, or `None` before they were
    /// counted.
    status_rows: Option<CountedStatusRows>,
}

/// The rows the center's own text takes for one dropped count.
#[derive(Debug, Clone, Copy)]
struct CountedStatusRows {
    /// The dropped count the text was counted for.
    dropped_entry_count: u64,
    /// The rows the text wraps to.
    status_row_count: usize,
}

impl NotificationCenterEntries {
    /// How many entries the center lists.
    #[must_use]
    pub fn count_center_entries(&self) -> usize {
        self.center_entries.len()
    }

    /// Whether the center lists no entry.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.center_entries.is_empty()
    }

    /// The entries, oldest first.
    pub fn list_center_entries(&self) -> vec_deque::Iter<'_, NotificationCenterEntry> {
        self.center_entries.iter()
    }

    /// The entry at `entry_index`, oldest first, or `None` past the newest
    /// entry.
    #[must_use]
    pub fn find_center_entry_at(&self, entry_index: usize) -> Option<&NotificationCenterEntry> {
        self.center_entries.get(entry_index)
    }

    /// The newest entry, or `None` with no entry.
    #[must_use]
    pub fn find_newest_center_entry(&self) -> Option<&NotificationCenterEntry> {
        self.center_entries.back()
    }

    /// Add `center_entry` as the newest entry, and drop the counted rows and
    /// the kept body rows.
    pub fn add_newest_center_entry(&mut self, center_entry: NotificationCenterEntry) {
        self.center_entries.push_back(center_entry);
        self.clear_counted_rows();
    }

    /// Add `center_entry` as the oldest entry, and drop the counted rows and
    /// the kept body rows.
    pub fn add_oldest_center_entry(&mut self, center_entry: NotificationCenterEntry) {
        self.center_entries.push_front(center_entry);
        self.clear_counted_rows();
    }

    /// Remove the entry at `entry_index`, oldest first, and return it, or
    /// `None` past the newest entry. A removed entry drops the counted rows
    /// and the kept body rows.
    pub fn remove_center_entry_at(
        &mut self,
        entry_index: usize,
    ) -> Option<NotificationCenterEntry> {
        let removed_entry = self.center_entries.remove(entry_index)?;
        self.clear_counted_rows();
        Some(removed_entry)
    }

    /// Keep only the entries `should_keep` gives `true` for, in their order,
    /// and drop the counted rows and the kept body rows.
    pub fn retain_center_entries(
        &mut self,
        should_keep: impl FnMut(&NotificationCenterEntry) -> bool,
    ) {
        self.center_entries.retain(should_keep);
        self.clear_counted_rows();
    }

    /// Mark the pane of every entry that `is_pane_gone` names as gone: each
    /// entry about a pane ([`NotificationEntry::find_subject_pane_id`]) for
    /// which `is_pane_gone` gives `true` with the entry and its pane. An
    /// entry already marked stays marked. Returns whether an entry changed; a
    /// change drops the kept body rows and keeps the counted rows.
    ///
    /// Example: two entries about pane 3 and one about pane 4, and a closure
    /// that names pane 3, mark the two entries about pane 3. Their cards then
    /// show `pane closed`.
    pub fn mark_subject_panes_closed(
        &mut self,
        is_pane_gone: impl Fn(&NotificationEntry, PaneId) -> bool,
    ) -> bool {
        let mut is_entry_changed = false;
        for center_entry in &mut self.center_entries {
            let Some(pane_id) = center_entry.notification_entry.find_subject_pane_id() else {
                continue;
            };
            if !center_entry.is_subject_pane_closed
                && is_pane_gone(&center_entry.notification_entry, pane_id)
            {
                center_entry.is_subject_pane_closed = true;
                is_entry_changed = true;
            }
        }
        if is_entry_changed {
            *self.center_body_rows.get_mut() = None;
        }
        is_entry_changed
    }

    /// Drop the counted rows and the kept body rows.
    fn clear_counted_rows(&mut self) {
        *self.counted_center_rows.get_mut() = CountedCenterRows::default();
        *self.center_body_rows.get_mut() = None;
    }

    /// The counted rows for a body `body_column_count` columns wide. Rows
    /// counted in another width are dropped first.
    fn borrow_counted_center_rows(&self, body_column_count: u16) -> RefMut<'_, CountedCenterRows> {
        let mut counted_center_rows = self.counted_center_rows.borrow_mut();
        if counted_center_rows.body_column_count != body_column_count {
            *counted_center_rows = CountedCenterRows {
                body_column_count,
                ..CountedCenterRows::default()
            };
        }
        counted_center_rows
    }

    /// The body row after each of the newest cards in a body
    /// `body_column_count` columns wide, newest card first
    /// ([`NotificationCenterEntry::count_card_rows`]).
    ///
    /// Cards are counted, newest first, while fewer than `card_count` cards
    /// are counted and the counted cards take fewer than `row_count` rows.
    /// Counted cards stay counted until the entries or the body width change,
    /// and the next ask counts only the cards past them.
    ///
    /// Example: with cards of 4 rows, an ask for `9` rows counts the newest 3
    /// cards and gives `[4, 8, 12]`.
    fn list_card_row_ends(
        &self,
        body_column_count: u16,
        card_count: usize,
        row_count: usize,
    ) -> Ref<'_, [usize]> {
        {
            let mut counted_center_rows = self.borrow_counted_center_rows(body_column_count);
            let card_row_ends = &mut counted_center_rows.card_row_ends;
            let card_count = card_count.min(self.center_entries.len());
            let mut last_card_row_end = card_row_ends.last().copied().unwrap_or(0);
            while card_row_ends.len() < card_count && last_card_row_end < row_count {
                let entry_index = self.center_entries.len() - 1 - card_row_ends.len();
                last_card_row_end +=
                    self.center_entries[entry_index].count_card_rows(body_column_count);
                card_row_ends.push(last_card_row_end);
            }
        }
        Ref::map(self.counted_center_rows.borrow(), |counted_center_rows| {
            counted_center_rows.card_row_ends.as_slice()
        })
    }

    /// Where the center's body starts when it draws from body row
    /// `first_row_index` in a body `body_column_count` columns wide: after
    /// the cards that end on or above that row, newest first, and after the
    /// rows of the next card, or of the center's own text, above it. The
    /// newest cards are counted only through the card that holds that row
    /// ([`list_card_row_ends`](Self::list_card_row_ends)).
    ///
    /// Example: from row `7`, a body whose newest card takes 5 rows skips that
    /// card and the first 2 rows of the card after it.
    fn compute_center_row_start(
        &self,
        body_column_count: u16,
        first_row_index: usize,
    ) -> NotificationCenterRowStart {
        let card_row_ends = self.list_card_row_ends(
            body_column_count,
            self.center_entries.len(),
            first_row_index.saturating_add(1),
        );
        let skipped_entry_count =
            card_row_ends.partition_point(|&card_row_end| card_row_end <= first_row_index);
        let skipped_card_row_count = if skipped_entry_count == 0 {
            0
        } else {
            card_row_ends[skipped_entry_count - 1]
        };
        NotificationCenterRowStart {
            skipped_entry_count,
            skipped_row_count: first_row_index - skipped_card_row_count,
        }
    }
}

/// The entry at `entry_index`, oldest first. Panics past the newest entry.
impl Index<usize> for NotificationCenterEntries {
    type Output = NotificationCenterEntry;

    fn index(&self, entry_index: usize) -> &NotificationCenterEntry {
        &self.center_entries[entry_index]
    }
}

/// What one viewer's notification center and toast draw.
#[derive(Debug, Clone, Copy)]
pub struct NotificationView<'a> {
    /// Every entry the center lists, oldest first, with the rows the center
    /// counted and drew from them.
    pub center_entries: &'a NotificationCenterEntries,
    /// How many entries the viewer can no longer show: the center's
    /// dropped-entries row counts them.
    pub dropped_entry_count: u64,
    /// The toast the viewer shows, or `None` while no toast shows.
    pub shown_toast: Option<NotificationToastView<'a>>,
}

impl NotificationView<'_> {
    /// The body row the center draws from when its body is `body_rect`'s size
    /// and its scroll is `scroll_row_offset`: `scroll_row_offset`, cut to the
    /// row that puts the center's last row on the body's last row. A
    /// `scroll_row_offset` of `0` gives `0` and counts no row.
    ///
    /// The cards are counted, newest first, only until they fill the body
    /// below `scroll_row_offset`, and they stay counted until the entries or
    /// the body width change ([`NotificationCenterEntries`]). The center's own
    /// text is counted only when every card is counted and the cards do not
    /// fill the body.
    ///
    /// Example: 30 cards of 4 rows in a `22x17` body give `7` for `7` and
    /// count the newest 6 cards, and give `103` for `500`.
    #[must_use]
    pub fn compute_drawn_center_scroll_row_offset(
        &self,
        body_rect: Rect,
        scroll_row_offset: usize,
    ) -> usize {
        if scroll_row_offset == 0 {
            return 0;
        }
        let body_column_count = body_rect.size.column_count;
        let body_row_count = usize::from(body_rect.size.row_count);
        let filled_row_count = scroll_row_offset.saturating_add(body_row_count);
        let card_row_count = self
            .center_entries
            .list_card_row_ends(
                body_column_count,
                self.center_entries.count_center_entries(),
                filled_row_count,
            )
            .last()
            .copied()
            .unwrap_or(0);
        if card_row_count >= filled_row_count {
            return scroll_row_offset;
        }
        let center_row_count = card_row_count + self.count_center_status_rows(body_column_count);
        scroll_row_offset.min(center_row_count.saturating_sub(body_row_count))
    }

    /// Where the card of `notification_id` stands among the cards, `1` for the
    /// newest, and how many cards the center lists. `None` when no card holds
    /// `notification_id`. With `a`, `b` and `c`, oldest first, `b` gives
    /// `(2, 3)`.
    pub(crate) fn find_entry_position(
        &self,
        notification_id: NotificationId,
    ) -> Option<(usize, usize)> {
        let card_index =
            self.center_entries
                .list_center_entries()
                .rev()
                .position(|center_entry| {
                    center_entry.get_notification_entry().notification_id == notification_id
                })?;
        Some((card_index + 1, self.center_entries.count_center_entries()))
    }

    /// The rows the center's own text ([`format_center_status_text`]) wraps to
    /// in a body `body_column_count` columns wide. The text is wrapped only
    /// when the last count had another body width or dropped count, or when
    /// the entries changed after it.
    ///
    /// Example: `3 older notifications were dropped` takes 3 rows in a
    /// `22`-column body.
    fn count_center_status_rows(&self, body_column_count: u16) -> usize {
        let mut counted_center_rows = self
            .center_entries
            .borrow_counted_center_rows(body_column_count);
        if let Some(status_rows) = counted_center_rows.status_rows {
            if status_rows.dropped_entry_count == self.dropped_entry_count {
                return status_rows.status_row_count;
            }
        }
        let status_row_count = wrap_text_rows(
            &format_center_status_text(*self),
            compute_status_text_column_count(body_column_count),
        )
        .len();
        counted_center_rows.status_rows = Some(CountedStatusRows {
            dropped_entry_count: self.dropped_entry_count,
            status_row_count,
        });
        status_row_count
    }

    /// The rows the center's body draws when the body is `body_rect`'s size
    /// and its scroll is `scroll_row_offset`, from the body row it draws from
    /// ([`compute_drawn_center_scroll_row_offset`](Self::compute_drawn_center_scroll_row_offset)).
    ///
    /// The rows are worked out only when the last ask had another body size,
    /// scroll or dropped count, or when the entries changed after it
    /// ([`NotificationCenterEntries`]). Every other ask reads the kept rows.
    ///
    /// Example: pane output that redraws an open center 120 times a second,
    /// with no change to its entries, its body or its scroll, asks 120 times
    /// and works out the rows once.
    #[must_use]
    pub fn compute_center_body_rows(
        &self,
        body_rect: Rect,
        scroll_row_offset: usize,
    ) -> NotificationCenterBodyRows {
        if let Some(body_rows) = self.center_entries.center_body_rows.borrow().as_ref() {
            if body_rows.body_size == body_rect.size
                && body_rows.scroll_row_offset == scroll_row_offset
                && body_rows.dropped_entry_count == self.dropped_entry_count
            {
                return body_rows.clone();
            }
        }
        let drawn_scroll_row_offset =
            self.compute_drawn_center_scroll_row_offset(body_rect, scroll_row_offset);
        let body_column_count = body_rect.size.column_count;
        let row_start = self
            .center_entries
            .compute_center_row_start(body_column_count, drawn_scroll_row_offset);
        let card_rows = list_notification_center_rows(*self, body_column_count, row_start)
            .take(usize::from(body_rect.size.row_count))
            .map(|center_row| {
                let (notification_id, card_control, is_bottom_border, card_row_index) =
                    match center_row {
                        NotificationCenterRow::CardTopBorder(center_entry) => (
                            center_entry.get_notification_entry().notification_id,
                            center_entry.find_card_control(),
                            false,
                            0,
                        ),
                        NotificationCenterRow::CardHeader(notification_entry) => {
                            (notification_entry.notification_id, None, false, 1)
                        }
                        // The two rows above the text are the top border and
                        // the header.
                        NotificationCenterRow::CardText {
                            center_entry,
                            text_row_index,
                        } => (
                            center_entry.get_notification_entry().notification_id,
                            None,
                            false,
                            text_row_index + 2,
                        ),
                        NotificationCenterRow::CardBottomBorder(center_entry) => (
                            center_entry.get_notification_entry().notification_id,
                            None,
                            true,
                            center_entry.count_card_rows(body_column_count) - 1,
                        ),
                        NotificationCenterRow::StatusText(_) => return None,
                    };
                Some(NotificationCardRow {
                    notification_id,
                    is_top_border: card_row_index == 0,
                    is_bottom_border,
                    card_row_index,
                    card_control,
                })
            })
            .collect();
        let body_rows = NotificationCenterBodyRows {
            body_size: body_rect.size,
            scroll_row_offset,
            dropped_entry_count: self.dropped_entry_count,
            row_start,
            card_rows,
        };
        *self.center_entries.center_body_rows.borrow_mut() = Some(body_rows.clone());
        body_rows
    }
}

/// One toast a viewer shows: what it shows, and the cache of the rows its
/// text takes.
#[derive(Debug, Clone, Copy)]
pub struct NotificationToastView<'a> {
    /// What the toast shows.
    pub toast_content: NotificationToastContent<'a>,
    /// The rows of the toast's text last asked for.
    pub toast_text_row_cache: &'a ToastTextRowCache,
}

impl NotificationToastView<'_> {
    /// The rows the toast's text ([`NotificationToastContent::format_text`])
    /// takes under its header row in a toast `toast_column_count` columns
    /// wide, up to its row limit
    /// ([`NotificationToastContent::get_max_text_row_count`]), through the
    /// toast's cache ([`ToastTextRowCache::compute_toast_text_rows`]).
    #[must_use]
    pub fn compute_toast_text_rows(&self, toast_column_count: u16) -> Ref<'_, ToastTextRows> {
        self.toast_text_row_cache.compute_toast_text_rows(
            &self.toast_content.format_text(),
            toast_column_count,
            self.toast_content.get_max_text_row_count(),
        )
    }
}

/// What one toast shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationToastContent<'a> {
    /// One entry: its header and its text.
    Entry(&'a NotificationEntry),
    /// A count of entries that took no toast of their own, as `[Koshi]` at the
    /// loudest severity among them: `36 more notifications in the center`.
    Summary {
        /// How many entries the summary counts.
        notification_count: usize,
        /// The loudest severity among those entries.
        severity: NotificationSeverity,
    },
}

impl NotificationToastContent<'_> {
    /// The toast's header: the entry's [`format_notification_header`], and
    /// `[Koshi] Error` for a summary at `Error`.
    #[must_use]
    pub fn format_header(&self) -> String {
        match self {
            NotificationToastContent::Entry(toast_entry) => format_notification_header(toast_entry),
            NotificationToastContent::Summary { severity, .. } => format!(
                "{CORE_SOURCE_LABEL_TEXT} {}",
                format_notification_severity(*severity)
            ),
        }
    }

    /// The toast's text: the entry's text, borrowed, and the
    /// [`format_toast_summary_text`] of a summary.
    #[must_use]
    pub fn format_text(&self) -> Cow<'_, str> {
        match self {
            NotificationToastContent::Entry(toast_entry) => Cow::Borrowed(&toast_entry.text),
            NotificationToastContent::Summary {
                notification_count, ..
            } => Cow::Owned(format_toast_summary_text(*notification_count)),
        }
    }

    /// The most rows of the toast's text it shows:
    /// [`MAX_QUESTION_TOAST_TEXT_ROW_COUNT`] for an entry that asks a question
    /// ([`find_question_kind`]), and [`MAX_TOAST_TEXT_ROW_COUNT`] otherwise.
    #[must_use]
    pub fn get_max_text_row_count(&self) -> u16 {
        match self {
            NotificationToastContent::Entry(toast_entry)
                if toast_entry
                    .subject
                    .as_ref()
                    .and_then(find_question_kind)
                    .is_some() =>
            {
                MAX_QUESTION_TOAST_TEXT_ROW_COUNT
            }
            NotificationToastContent::Entry(_) | NotificationToastContent::Summary { .. } => {
                MAX_TOAST_TEXT_ROW_COUNT
            }
        }
    }

    /// The severity whose style the toast's header takes.
    #[must_use]
    pub fn get_severity(&self) -> NotificationSeverity {
        match self {
            NotificationToastContent::Entry(toast_entry) => toast_entry.severity,
            NotificationToastContent::Summary { severity, .. } => *severity,
        }
    }
}

/// The cells of a card's text, and of its header, in a body
/// `body_column_count` columns wide: the body less the card's border and one
/// blank column on each side. `22` gives `18`.
#[must_use]
pub fn compute_card_text_column_count(body_column_count: u16) -> u16 {
    body_column_count.saturating_sub(2 * BODY_SIDE_COLUMN_COUNT)
}

/// The cells of the center's own text in a body `body_column_count` columns
/// wide: the body less one blank column on each side. `22` gives `20`.
fn compute_status_text_column_count(body_column_count: u16) -> u16 {
    body_column_count.saturating_sub(2)
}

/// One row of the center's body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotificationCenterRow<'a> {
    /// The top border of an entry's card, which holds its dismiss button and,
    /// for an entry about a pane, `↗` or `pane closed`, or for a question,
    /// the buttons of its answers
    /// ([`NotificationCenterEntry::find_card_control`]).
    CardTopBorder(&'a NotificationCenterEntry),
    /// The header row of an entry's card ([`format_notification_header`]).
    CardHeader(&'a NotificationEntry),
    /// One row of the text of an entry's card: the row at `text_row_index`
    /// of [`NotificationCenterEntry::list_text_rows`].
    CardText {
        /// The entry whose text the row holds.
        center_entry: &'a NotificationCenterEntry,
        /// The row's index among the entry's text rows, from `0`.
        text_row_index: usize,
    },
    /// The bottom border of an entry's card.
    CardBottomBorder(&'a NotificationCenterEntry),
    /// One row of the center's own text, drawn dim: the count of the entries
    /// the viewer can no longer show ([`format_dropped_notifications_text`]),
    /// or `Nothing needs you.` in a center with no entry and nothing dropped.
    StatusText(String),
}

/// Where the center's body starts drawing: after the whole cards above its
/// first row, and after the rows of the next card, or of the center's own
/// text, above that row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotificationCenterRowStart {
    /// How many whole cards lie above the body's first row, newest first.
    skipped_entry_count: usize,
    /// How many rows of the next card, or of the center's own text after
    /// the last card, lie above the body's first row.
    skipped_row_count: usize,
}

/// The rows of the center's body from `row_start`, top first.
///
/// The body lists one card per entry of `notification_view`, newest first:
/// its top border, its header row, its text rows
/// ([`NotificationCenterEntry::list_text_rows`] in
/// [`compute_card_text_column_count`] of `body_column_count`) and its bottom
/// border. The center's own text follows, wrapped in the body less one blank
/// column on each side: the dropped-entries text
/// ([`format_dropped_notifications_text`]) while the view counts a dropped
/// entry, and `Nothing needs you.` with no entry and nothing dropped.
///
/// The rows start after the `row_start` cards and rows. The center's own
/// text is wrapped only when the iteration reaches it.
///
/// Example: from the start of row `5`, a body whose newest card takes 5
/// rows starts at the top border of the card after it.
pub fn list_notification_center_rows<'a>(
    notification_view: NotificationView<'a>,
    body_column_count: u16,
    row_start: NotificationCenterRowStart,
) -> impl Iterator<Item = NotificationCenterRow<'a>> + 'a {
    let NotificationCenterRowStart {
        skipped_entry_count,
        skipped_row_count,
    } = row_start;
    let text_column_count = compute_card_text_column_count(body_column_count);
    let card_rows = notification_view
        .center_entries
        .list_center_entries()
        .rev()
        .skip(skipped_entry_count)
        .flat_map(move |center_entry| {
            let notification_entry = center_entry.get_notification_entry();
            let text_row_count = center_entry.list_text_rows(text_column_count).len();
            [
                NotificationCenterRow::CardTopBorder(center_entry),
                NotificationCenterRow::CardHeader(notification_entry),
            ]
            .into_iter()
            .chain(
                (0..text_row_count).map(move |text_row_index| NotificationCenterRow::CardText {
                    center_entry,
                    text_row_index,
                }),
            )
            .chain(std::iter::once(NotificationCenterRow::CardBottomBorder(
                center_entry,
            )))
        });
    let status_rows = std::iter::once(()).flat_map(move |()| {
        wrap_text_rows(
            &format_center_status_text(notification_view),
            compute_status_text_column_count(body_column_count),
        )
        .into_iter()
        .map(NotificationCenterRow::StatusText)
    });
    card_rows.chain(status_rows).skip(skipped_row_count)
}

/// The text under the center's cards: the dropped-entries text while
/// `notification_view` counts a dropped entry, `Nothing needs you.` with no
/// entry and nothing dropped, and nothing otherwise.
fn format_center_status_text(notification_view: NotificationView<'_>) -> String {
    if notification_view.dropped_entry_count > 0 {
        format_dropped_notifications_text(notification_view.dropped_entry_count)
    } else if notification_view.center_entries.is_empty() {
        NO_NOTIFICATIONS_TEXT.to_string()
    } else {
        String::new()
    }
}

/// The body rows the card of the entry `notification_id` takes in a body
/// `body_column_count` columns wide, counted from the body's first row at
/// scroll row `0`. `None` when `notification_view` lists no such entry.
///
/// The cards are counted, newest first, only through that entry's card, and
/// they stay counted until the entries or the body width change
/// ([`NotificationCenterEntries`]).
///
/// Example: in a body whose newest card takes 5 rows, the second newest
/// card of one text row takes `5..9`.
#[must_use]
pub fn find_notification_card_row_range(
    notification_view: NotificationView<'_>,
    body_column_count: u16,
    notification_id: NotificationId,
) -> Option<Range<usize>> {
    let center_entries = notification_view.center_entries;
    let newest_first_entry_index =
        center_entries
            .list_center_entries()
            .rev()
            .position(|center_entry| {
                center_entry.get_notification_entry().notification_id == notification_id
            })?;
    let card_row_ends = center_entries.list_card_row_ends(
        body_column_count,
        newest_first_entry_index + 1,
        usize::MAX,
    );
    let card_start_row = if newest_first_entry_index == 0 {
        0
    } else {
        card_row_ends[newest_first_entry_index - 1]
    };
    Some(card_start_row..card_row_ends[newest_first_entry_index])
}

/// The card under one cell of the center's body, and the button the cell is
/// part of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NotificationCardHit {
    /// The entry whose card is under the cell.
    pub notification_id: NotificationId,
    /// The button of the card's top border under the cell, or `None` on
    /// every other cell.
    pub pressed_button: Option<CardButton>,
}

/// A button on the top border of a card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CardButton {
    /// The dismiss button `✕`.
    Dismiss,
    /// The focus button `↗`, which names this pane.
    FocusPane(PaneId),
    /// The button of one answer of a question.
    QuestionAnswer(QuestionAnswer),
}

/// The card one body row of the center draws.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationCardRow {
    /// The entry whose card the row is part of.
    pub notification_id: NotificationId,
    /// Whether the row is the card's top border, which holds its dismiss
    /// button `✕`.
    pub is_top_border: bool,
    /// Whether the row is the card's bottom border.
    pub is_bottom_border: bool,
    /// The row's place among the card's rows, `0` for its top border.
    pub card_row_index: usize,
    /// What this top border holds left of its dismiss button
    /// ([`NotificationCenterEntry::find_card_control`]), or `None` on every
    /// row but the top border.
    pub card_control: Option<CardControl>,
}

/// The rows the center's body draws for one body size, scroll and dropped
/// count ([`NotificationView::compute_center_body_rows`]).
///
/// Example: in a `22x17` body drawn from row `0`, a newest card of 5 rows
/// gives `row_start` at no skipped card and no skipped row, and its entry on
/// `card_rows` items `0` to `4`, with `is_top_border` on item `0` only.
#[derive(Debug, Clone)]
pub struct NotificationCenterBodyRows {
    /// The body size the rows are for.
    body_size: Size,
    /// The scroll the rows are for, before the cut to the body row the
    /// center draws from
    /// ([`NotificationView::compute_drawn_center_scroll_row_offset`]).
    scroll_row_offset: usize,
    /// The dropped count the rows are for.
    dropped_entry_count: u64,
    /// Where the body starts drawing.
    pub row_start: NotificationCenterRowStart,
    /// The card each body row draws: one item per drawn body row, top
    /// first, and `None` on a row of the center's own text. The rows under
    /// the last drawn row have no item.
    pub card_rows: Arc<[Option<NotificationCardRow>]>,
}

/// The card under `resting_point`, a cell of the center at rest at
/// `center_layout` ([`NotificationCenterLayout::find_resting_point`]), as
/// `card_rows` ([`NotificationCenterBodyRows::card_rows`]) lists the cards
/// each body row drew. `None` off the body, on a row of no card, and on a
/// row `card_rows` has no item for.
///
/// The dismiss button is the cell 4 columns in from the card's right edge on
/// its top border: column `18` of a `22`-column card. The card of a
/// question has no dismiss button. The focus button is
/// the cell 2 columns left of it, column `16`, on a top border that names a
/// focus pane. On the top border of a question, the answer words sit one
/// blank column apart and end before a blank column, the last `─` and the
/// corner: on a download offer, `Save` takes columns `7` to `10` and
/// `Deny` columns `12` to `18`.
#[must_use]
pub fn find_notification_card_at(
    card_rows: &[Option<NotificationCardRow>],
    center_layout: &NotificationCenterLayout,
    resting_point: Point,
) -> Option<NotificationCardHit> {
    let body_rect = center_layout.body_rect;
    if !body_rect.is_point_inside(resting_point) {
        return None;
    }
    let body_row_index = usize::from(resting_point.row - body_rect.origin.row);
    let card_row = card_rows.get(body_row_index).cloned().flatten()?;
    let pressed_column = resting_point.column;
    let pressed_button = if !card_row.is_top_border {
        None
    } else if pressed_column == compute_card_dismiss_button_column(body_rect)
        && !matches!(card_row.card_control, Some(CardControl::QuestionAnswers(_)))
    {
        Some(CardButton::Dismiss)
    } else {
        match card_row.card_control.as_ref() {
            Some(CardControl::FocusPane(pane_id))
                if pressed_column == compute_card_focus_pane_button_column(body_rect) =>
            {
                Some(CardButton::FocusPane(*pane_id))
            }
            Some(CardControl::QuestionAnswers(question_kind)) => {
                list_card_question_answer_columns(body_rect, question_kind)
                    .find(|(_, answer_columns, _)| answer_columns.contains(&pressed_column))
                    .map(|(question_answer, _, _)| CardButton::QuestionAnswer(question_answer))
            }
            _ => None,
        }
    };
    Some(NotificationCardHit {
        notification_id: card_row.notification_id,
        pressed_button,
    })
}

/// The screen column of the dismiss button `✕` on the top border of a card
/// that spans `body_rect`'s columns:
/// [`CARD_DISMISS_BUTTON_RIGHT_COLUMN_OFFSET`] columns in from its right
/// edge. The body of a drawn center is at least 8 columns wide, which leaves
/// two `─` left of the button. A body at `(57, 4)` `22x17` gives `75`.
pub(crate) fn compute_card_dismiss_button_column(body_rect: Rect) -> u16 {
    (body_rect.origin.column + body_rect.size.column_count)
        .saturating_sub(CARD_DISMISS_BUTTON_RIGHT_COLUMN_OFFSET)
}

/// The screen column of the focus button `↗` on the top border of a card
/// that spans `body_rect`'s columns:
/// [`CARD_FOCUS_PANE_BUTTON_DISMISS_COLUMN_OFFSET`] columns left of the
/// dismiss button ([`compute_card_dismiss_button_column`]). A body at
/// `(57, 4)` `22x17` gives `73`, and the 22-column top border reads
/// `┌────────────── ↗ ✕ ─┐`.
pub(crate) fn compute_card_focus_pane_button_column(body_rect: Rect) -> u16 {
    compute_card_dismiss_button_column(body_rect)
        .saturating_sub(CARD_FOCUS_PANE_BUTTON_DISMISS_COLUMN_OFFSET)
}

/// The question an entry about `notification_subject` asks: `Download` for a
/// download offer, `OpenOrTrustScheme` for an open request that can trust its
/// URL scheme, `Open` for every other open request, `ViewerSocket` for a
/// viewer socket request, `ClipboardRead` for a clipboard read request,
/// `ForwardStartOrRememberTarget` for a forward whose target can be remembered,
/// `ForwardStart` for every other forward,
/// `RemoteActions` for the question whether the server may act on this
/// machine, `WaitingEdit` for a waiting edit of the session folder,
/// `WaitingEditSummary` for the saved files that wait, and `None` for an entry
/// that asks nothing.
#[must_use]
pub fn find_question_kind(notification_subject: &NotificationSubject) -> Option<QuestionKind> {
    match notification_subject {
        NotificationSubject::DownloadOffer { .. } => Some(QuestionKind::Download),
        NotificationSubject::OpenRequest {
            can_trust_url_scheme: true,
            ..
        } => Some(QuestionKind::OpenOrTrustScheme),
        NotificationSubject::OpenRequest {
            can_trust_url_scheme: false,
            ..
        } => Some(QuestionKind::Open),
        NotificationSubject::ViewerSocketRequest {
            server_reference, ..
        } => Some(QuestionKind::ViewerSocket {
            server_reference: server_reference.clone(),
        }),
        NotificationSubject::ClipboardReadRequest { .. } => Some(QuestionKind::ClipboardRead),
        NotificationSubject::ForwardStartRequest {
            can_remember_target: true,
            ..
        } => Some(QuestionKind::ForwardStartOrRememberTarget),
        NotificationSubject::ForwardStartRequest {
            can_remember_target: false,
            ..
        } => Some(QuestionKind::ForwardStart),
        NotificationSubject::RemoteActionRequest => Some(QuestionKind::RemoteActions),
        NotificationSubject::MoveRequest => Some(QuestionKind::MoveTerminal),
        NotificationSubject::WaitingEdit {
            waiting_edit_question,
            ..
        } => Some(QuestionKind::WaitingEdit(waiting_edit_question.clone())),
        NotificationSubject::WaitingEditSummary => Some(QuestionKind::WaitingEditSummary),
        NotificationSubject::Client(_) | NotificationSubject::Pane { .. } => None,
    }
}

/// The answers of `waiting_edit_question`, left to right.
fn list_waiting_edit_answers(
    waiting_edit_question: &WaitingEditQuestion,
) -> &'static [QuestionAnswer] {
    match waiting_edit_question {
        WaitingEditQuestion::SendEdit => &[
            QuestionAnswer::WaitingEdit(WaitingEditChoice::Send),
            QuestionAnswer::WaitingEdit(WaitingEditChoice::Discard),
            QuestionAnswer::WaitingEdit(WaitingEditChoice::Show),
        ],
        WaitingEditQuestion::SendDeletion => &[
            QuestionAnswer::WaitingEdit(WaitingEditChoice::KeepFile),
            QuestionAnswer::WaitingEdit(WaitingEditChoice::Send),
        ],
        WaitingEditQuestion::ReplaceChangedFile { .. } => &[
            QuestionAnswer::WaitingEdit(WaitingEditChoice::SaveCopy),
            QuestionAnswer::WaitingEdit(WaitingEditChoice::Overwrite),
            QuestionAnswer::WaitingEdit(WaitingEditChoice::Discard),
        ],
        WaitingEditQuestion::RestoreDeletedFile => &[
            QuestionAnswer::WaitingEdit(WaitingEditChoice::CreateAgain),
            QuestionAnswer::WaitingEdit(WaitingEditChoice::Discard),
            QuestionAnswer::WaitingEdit(WaitingEditChoice::KeepOnViewer),
        ],
        WaitingEditQuestion::KeepRefusedEdit => &[
            QuestionAnswer::WaitingEdit(WaitingEditChoice::KeepOnViewer),
            QuestionAnswer::WaitingEdit(WaitingEditChoice::Discard),
            QuestionAnswer::WaitingEdit(WaitingEditChoice::Show),
        ],
        WaitingEditQuestion::KeepUnreadableEdit => &[
            QuestionAnswer::WaitingEdit(WaitingEditChoice::Leave),
            QuestionAnswer::WaitingEdit(WaitingEditChoice::Discard),
        ],
    }
}

/// The full control text of `waiting_edit_choice` for `waiting_edit_question`,
/// one blank column first.
fn format_full_waiting_edit_choice_text(
    waiting_edit_question: &WaitingEditQuestion,
    waiting_edit_choice: WaitingEditChoice,
) -> Cow<'static, str> {
    match (waiting_edit_question, waiting_edit_choice) {
        (
            WaitingEditQuestion::ReplaceChangedFile {
                server_reference, ..
            },
            WaitingEditChoice::Overwrite,
        ) => Cow::Owned(format!(" Overwrite {server_reference}")),
        (
            WaitingEditQuestion::ReplaceChangedFile { copy_file_name, .. },
            WaitingEditChoice::SaveCopy,
        ) => Cow::Owned(format!(" Save mine as {copy_file_name}")),
        (
            WaitingEditQuestion::ReplaceChangedFile { .. }
            | WaitingEditQuestion::RestoreDeletedFile,
            WaitingEditChoice::Discard,
        ) => Cow::Borrowed(" Discard mine"),
        (WaitingEditQuestion::SendDeletion, WaitingEditChoice::Send) => {
            Cow::Borrowed(" Send the deletion")
        }
        (_, WaitingEditChoice::Discard) => Cow::Borrowed(" Discard"),
        (_, WaitingEditChoice::CreateAgain) => Cow::Borrowed(" Create it again"),
        (_, WaitingEditChoice::KeepOnViewer) => Cow::Borrowed(" Keep it on this machine"),
        (_, WaitingEditChoice::KeepFile) => Cow::Borrowed(" Keep the file"),
        (_, waiting_edit_choice) => Cow::Borrowed(waiting_edit_choice.get_compact_control_text()),
    }
}

/// Each answer of `question_kind` with the screen columns of its word on the
/// top border of a question's card that spans `body_rect`'s columns, left
/// to right: the words sit one blank column apart, and the last one ends
/// before a blank column, the last `─` and the corner. No item for a card
/// whose first word would start too near the corner
/// ([`QuestionKind::list_answer_controls`]), whose top border draws no
/// word.
///
/// A body at `(57, 4)` `22x17` gives `SaveDownload` at `67..71` and
/// `DenyDownload` at `72..76` for a download offer, and the top border
/// reads `┌──────── Save Deny ─┐`. An open request that offers `Always`
/// reads `┌─ Open Always Deny ─┐`.
pub(crate) fn list_card_question_answer_columns(
    body_rect: Rect,
    question_kind: &QuestionKind,
) -> impl Iterator<Item = (QuestionAnswer, Range<u16>, Cow<'static, str>)> + '_ {
    let controls_end_column = (body_rect.origin.column + body_rect.size.column_count)
        .saturating_sub(BORDER_END_COLUMN_COUNT + 1);
    question_kind
        .list_answer_controls(body_rect.origin.column, controls_end_column)
        .into_iter()
        .map(move |(question_answer, start_column, label)| {
            let column_count = get_text_width(&label);
            (
                question_answer,
                start_column + 1..start_column + column_count,
                label,
            )
        })
}

/// The controls on the bottom border of the toast whose box is `toast_rect`,
/// left to right, each with its cells and its text. They sit side by side, and
/// one blank column, one `─` and the corner follow the last one. An item with
/// `None` is [`NOTIFICATION_TOAST_READ_CONTROL_TEXT`].
///
/// With `is_text_whole`, the controls are the answers of `question_kind`.
/// Else they are its `Deny` answer, where it has one
/// ([`QuestionAnswer::is_refusal`]), and `Read`: a waiting edit has no
/// `Deny`, and shows `Read` alone.
///
/// No item for a box whose first control would start before the corner and one
/// `─`. A download offer's `24x4` box at `(56, 1)` gives `SaveDownload` at
/// `(67, 4)` `5x1` and `DenyDownload` at `(72, 4)` `5x1`, and its bottom
/// border reads `└────────── Save Deny ─┘`.
pub(crate) fn list_toast_bottom_controls(
    toast_rect: Rect,
    question_kind: &QuestionKind,
    is_text_whole: bool,
) -> Vec<(Option<QuestionAnswer>, Rect, Cow<'static, str>)> {
    let bottom_row = toast_rect.origin.row + toast_rect.size.row_count - 1;
    let controls_end_column = (toast_rect.origin.column + toast_rect.size.column_count)
        .saturating_sub(BORDER_END_COLUMN_COUNT + 1);
    let controls = if is_text_whole {
        question_kind
            .list_answer_controls(toast_rect.origin.column, controls_end_column)
            .into_iter()
            .map(|(question_answer, start_column, label)| {
                (Some(question_answer), start_column, label)
            })
            .collect()
    } else {
        let labels = question_kind
            .list_answers()
            .iter()
            .filter(|question_answer| question_answer.is_refusal())
            .map(|question_answer| {
                (
                    Some(*question_answer),
                    Cow::Borrowed(question_answer.get_control_text()),
                )
            })
            .chain(std::iter::once((
                None,
                Cow::Borrowed(NOTIFICATION_TOAST_READ_CONTROL_TEXT),
            )))
            .collect();
        place_controls(labels, toast_rect.origin.column + 2, controls_end_column)
    };
    controls
        .into_iter()
        .map(|(question_answer, start_column, label)| {
            let column_count = get_text_width(&label);
            (
                question_answer,
                build_row_rect(start_column, bottom_row, column_count),
                label,
            )
        })
        .collect()
}

/// A one-row rect at `(start_column, row)`, `column_count` columns wide.
pub(crate) fn build_row_rect(start_column: u16, row: u16, column_count: u16) -> Rect {
    Rect::from_origin_and_size(
        Point {
            column: start_column,
            row,
        },
        Size {
            column_count,
            row_count: 1,
        },
    )
}

/// The pane area of `frame_layout`, or `None` when the viewport has no cell
/// or every pane is suppressed.
fn find_notification_pane_area(frame_layout: FrameLayout<'_>) -> Option<RatatuiRect> {
    let viewport_area = compute_viewport_area(frame_layout.clone());
    if viewport_area.width == 0
        || viewport_area.height == 0
        || frame_layout
            .session_snapshot
            .active_tab_snapshot
            .layout_area
            .is_every_pane_suppressed
    {
        return None;
    }
    Some(compute_frame_pane_area(frame_layout, viewport_area))
}

/// The columns the tabline's notification button takes: the cells right
/// before `button_end_column`, the tray button's column. `None` when fewer
/// cells of the row than the button takes lie left of `button_end_column`. A
/// ` ●3 ` button before a tray button at column `71` gives `67..71`.
pub(crate) fn find_notification_button_columns(
    notification_button: NotificationButton,
    tabline_area: RatatuiRect,
    button_end_column: u16,
) -> Option<Range<u16>> {
    let button_column_count = get_text_width(&format_notification_button_text(notification_button));
    let has_room = button_end_column.saturating_sub(tabline_area.x) >= button_column_count;
    has_room.then(|| (button_end_column - button_column_count)..button_end_column)
}

#[cfg(test)]
pub(crate) mod tests;
