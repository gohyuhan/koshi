//! Notifications: the entries koshi posts to tell the person at a client
//! something, and the bounded queue each owner keeps them in.
//!
//! A [`NotificationQueue`] belongs to one [`NotificationQueueOwner`]: a client,
//! whose entries only that client shows, or a session, whose entries every
//! client attached to it shows. The queue assigns each entry its
//! [`NotificationId`], its [`NotificationSource`] and its `created_at`; the
//! caller supplies its [`NotificationSeverity`], its text and its
//! [`NotificationSubject`], if any. Example: the session posts `pane …a1b2
//! killed by signal 9.` as an `Error`, and every attached client shows `[Koshi]
//! pane …a1b2 killed by signal 9.`.

use std::collections::VecDeque;
use std::num::NonZeroU32;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::attention::AttentionReasonKind;
use crate::ids::{ClientId, PaneId, SessionId};
use crate::text::{remove_refused_characters, sanitize_text_to_byte_count};

/// The longest text one entry holds, in bytes: 4096. A longer text is cut as
/// [`fit_notification_text`] states.
pub const MAX_NOTIFICATION_TEXT_BYTE_COUNT: usize = 4096;

/// The mark that ends a cut entry text: `…`.
pub const NOTIFICATION_CUT_MARK: &str = "…";

/// `text` as one entry holds it: every character that
/// [`sanitize_text_to_byte_count`] removes is removed. A text longer than
/// [`MAX_NOTIFICATION_TEXT_BYTE_COUNT`] bytes then keeps the characters that
/// fit in front of [`NOTIFICATION_CUT_MARK`], and ends in that mark.
///
/// Example: 5000 `a` → 4093 `a` and `…`, 4096 bytes.
#[must_use]
pub fn fit_notification_text(text: &str) -> String {
    let visible_text = remove_refused_characters(text);
    if visible_text.len() <= MAX_NOTIFICATION_TEXT_BYTE_COUNT {
        return visible_text;
    }
    let mut fitted_text = sanitize_text_to_byte_count(
        &visible_text,
        MAX_NOTIFICATION_TEXT_BYTE_COUNT - NOTIFICATION_CUT_MARK.len(),
    );
    fitted_text.push_str(NOTIFICATION_CUT_MARK);
    fitted_text
}

/// Whether one entry holds all of `text`: [`fit_notification_text`] cuts
/// nothing of it.
#[must_use]
pub fn is_whole_notification_text(text: &str) -> bool {
    remove_refused_characters(text).len() <= MAX_NOTIFICATION_TEXT_BYTE_COUNT
}

/// The most entries one queue holds: 256. The next entry evicts the oldest.
pub const MAX_QUEUED_NOTIFICATION_COUNT: usize = 256;

/// How loud one entry is. The order runs from the quietest to the loudest:
/// `Info` < `Warning` < `Error`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum NotificationSeverity {
    /// A fact the person may want to know.
    Info,
    /// Something did not happen as the person asked.
    Warning,
    /// Something failed.
    Error,
}

/// The longest pane label a [`NotificationSource::Program`] holds, in bytes:
/// 256. A longer label is cut at the last character boundary that fits.
pub const MAX_NOTIFICATION_PANE_LABEL_BYTE_COUNT: usize = 256;

/// Who wrote an entry's text. The queue sets it from the post call:
/// [`NotificationQueue::post_core_entry`] or
/// [`NotificationQueue::post_program_entry`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NotificationSource {
    /// Koshi itself. A client shows the entry under the label `[Koshi]`.
    Core,
    /// A program in a pane, through an attention raise of that pane. A client
    /// shows the entry under `pane_label` with every `[`, `]`, `［` and `］` removed.
    Program {
        /// The pane's border title, or `pane …a1b2` when the title is
        /// missing or empty, at most [`MAX_NOTIFICATION_PANE_LABEL_BYTE_COUNT`]
        /// bytes, with no character that [`sanitize_text_to_byte_count`]
        /// removes.
        pane_label: String,
    },
}

/// The process that keeps a queue, and that the queue's entries reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum NotificationQueueOwner {
    /// One client's own queue: only that client shows its entries.
    Client(ClientId),
    /// A session's queue: every client attached to the session shows its
    /// entries.
    Session(SessionId),
}

/// What one entry reports on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NotificationSubject {
    /// A join or leave notice about this client.
    Client(ClientId),
    /// An entry about this pane.
    Pane {
        /// The pane the entry is about.
        pane_id: PaneId,
        /// The reason kind of the attention raise that posted the entry.
        /// `None` for an entry about the pane that no attention raise posted.
        attention_reason_kind: Option<AttentionReasonKind>,
    },
    /// A pane download offered to this viewer that it has not answered.
    /// Only a viewer's own queue holds it.
    DownloadOffer {
        /// The 32 bytes of the offer's id.
        download_id_bytes: [u8; 32],
    },
    /// An open request sent to this viewer that it has not answered. Only a
    /// viewer's own queue holds it.
    OpenRequest {
        /// The number the session gave the request.
        open_on_viewer_request_id: u64,
        /// Whether the question offers `Always`: every target of the request
        /// that asks is a URL of one scheme the viewer does not trust.
        can_trust_url_scheme: bool,
    },
    /// A viewer socket request sent to this viewer that it has not answered.
    /// Only a viewer's own queue holds it.
    ViewerSocketRequest {
        /// The number the session gave the request.
        viewer_socket_request_id: u64,
        /// The server name shown in the question.
        server_reference: String,
    },
    /// A clipboard read request sent to this viewer that it has not answered.
    /// Only a viewer's own queue holds it.
    ClipboardReadRequest {
        /// The number the session gave the request.
        clipboard_read_request_id: u64,
    },
    /// A forward that a pane asked this viewer to carry, and that the viewer
    /// has not answered. Only a viewer's own queue holds it.
    ForwardStartRequest {
        /// The number the session gave the request.
        forward_start_request_id: u64,
        /// Whether the question offers `Always`: the forward connects to a TCP
        /// port of the viewer's side.
        can_remember_target: bool,
    },
    /// The question whether the server of this viewer's attachment may act on
    /// the viewer's machine, not answered yet. Only a viewer's own queue holds
    /// it.
    RemoteActionRequest,
    /// The question whether this viewer's terminal moves to a saved server,
    /// not answered yet. Only a viewer's own queue holds it.
    MoveRequest,
    /// An edit that waits in the session folder of this viewer's server, and
    /// that this viewer has not answered. Only a viewer's own queue holds it.
    WaitingEdit {
        /// The number of the edit in the folder's outbox.
        entry_number: u64,
        /// What the entry asks.
        waiting_edit_question: WaitingEditQuestion,
    },
    /// Every saved file that waits for the answer whether to send it, on this
    /// viewer's server. Only a viewer's own queue holds it.
    WaitingEditSummary,
}

/// What an entry about a waiting edit of a session folder asks.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WaitingEditQuestion {
    /// Whether to send the edit.
    SendEdit,
    /// Whether to delete the server's file, which is deleted on this machine.
    SendDeletion,
    /// Which file wins: the server's file changed since the edit started.
    ReplaceChangedFile {
        /// The name of the server that the answers show.
        server_reference: String,
        /// The file name the edit gets when it is saved beside the server's
        /// file, such as `report (laptop).pdf`.
        copy_file_name: String,
    },
    /// Where the edit goes: the server's file is gone.
    RestoreDeletedFile,
    /// Where the edit goes: the server never saves it.
    KeepRefusedEdit,
    /// Whether to keep an edit whose stored files do not read.
    KeepUnreadableEdit,
}

/// One run of a queue owner: a new value each time an owner starts a queue
/// with no entries carried from an earlier run.
///
/// A session that replaces its process image keeps its epoch; a session
/// server that starts with no resume body, and every client process, start a
/// new one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct NotificationEpoch(Uuid);

impl NotificationEpoch {
    /// A new epoch, different from every other epoch.
    #[must_use]
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }
}

impl Default for NotificationEpoch {
    fn default() -> Self {
        Self::new()
    }
}

/// Names one entry: its queue's owner, the owner's epoch, and the entry's
/// place in that epoch, counted from 0. No two entries of any two queues share
/// an id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct NotificationId {
    /// The queue's owner.
    pub owner: NotificationQueueOwner,
    /// The owner's epoch when the entry was posted.
    pub epoch: NotificationEpoch,
    /// The entry's place in the epoch: the first entry is 0, the next 1.
    pub sequence: u64,
}

/// One notification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationEntry {
    /// The entry's id, assigned by its queue.
    pub notification_id: NotificationId,
    /// Who wrote the text, assigned by its queue.
    pub source: NotificationSource,
    /// How loud the entry is.
    pub severity: NotificationSeverity,
    /// The text, at most [`MAX_NOTIFICATION_TEXT_BYTE_COUNT`] bytes, with no
    /// character that [`sanitize_text_to_byte_count`] removes. A cut text ends
    /// in [`NOTIFICATION_CUT_MARK`] ([`fit_notification_text`]).
    pub text: String,
    /// When the newest post merged into this entry arrived, on the clock of
    /// the queue's owner.
    pub created_at: SystemTime,
    /// How many posts merged into this entry, from 1. Saturates at
    /// [`u32::MAX`].
    pub repeat_count: u32,
    /// What the entry reports on: `Client` for a join or leave notice,
    /// `Pane` for an attention raise of a pane, `DownloadOffer` for a pane
    /// download this viewer has not answered, `OpenRequest`,
    /// `ViewerSocketRequest`, `ClipboardReadRequest`, `ForwardStartRequest`,
    /// `RemoteActionRequest` or `WaitingEdit` for another question this viewer has not
    /// answered, and `None` for every other entry.
    pub subject: Option<NotificationSubject>,
}

impl NotificationEntry {
    /// The pane the entry is about: the `pane_id` of a
    /// [`NotificationSubject::Pane`] subject, or `None` for an entry about
    /// anything else and an entry with no subject.
    #[must_use]
    pub fn find_subject_pane_id(&self) -> Option<PaneId> {
        match self.subject {
            Some(NotificationSubject::Pane { pane_id, .. }) => Some(pane_id),
            Some(
                NotificationSubject::Client(_)
                | NotificationSubject::DownloadOffer { .. }
                | NotificationSubject::OpenRequest { .. }
                | NotificationSubject::ViewerSocketRequest { .. }
                | NotificationSubject::ClipboardReadRequest { .. }
                | NotificationSubject::ForwardStartRequest { .. }
                | NotificationSubject::RemoteActionRequest
                | NotificationSubject::MoveRequest
                | NotificationSubject::WaitingEdit { .. }
                | NotificationSubject::WaitingEditSummary,
            )
            | None => None,
        }
    }
}

/// A bounded queue of entries, oldest first, kept by one owner for one epoch.
///
/// The queue holds at most [`MAX_QUEUED_NOTIFICATION_COUNT`] entries. Each
/// post advances the queue's revision by 1. The sequences of the entries it
/// holds run without a gap, and the oldest entry's sequence counts the entries
/// the queue evicted for room: a queue whose oldest entry has sequence 40
/// evicted 40 entries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NotificationQueue {
    /// The process that keeps the queue.
    owner: NotificationQueueOwner,
    /// The owner's run that posted every entry.
    epoch: NotificationEpoch,
    /// How many posts the queue took in this epoch: 0 for a new queue.
    revision: u64,
    /// The entries, oldest first. Each entry's id names this queue's owner and
    /// epoch, and the sequences rise from oldest to newest.
    queued_entries: VecDeque<NotificationEntry>,
}

/// Why a queue another process sent cannot be taken.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NotificationQueueError {
    /// The queue holds more than [`MAX_QUEUED_NOTIFICATION_COUNT`] entries.
    TooManyEntries {
        /// How many entries it holds.
        queued_entry_count: usize,
    },
    /// An entry's id names another owner or another epoch than the queue.
    ForeignEntry {
        /// The entry's id.
        notification_id: NotificationId,
    },
}

impl std::fmt::Display for NotificationQueueError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NotificationQueueError::TooManyEntries { queued_entry_count } => write!(
                formatter,
                "the notification queue holds {queued_entry_count} entries, more than \
                 {MAX_QUEUED_NOTIFICATION_COUNT}"
            ),
            NotificationQueueError::ForeignEntry { notification_id } => write!(
                formatter,
                "notification {} names another queue",
                notification_id.sequence
            ),
        }
    }
}

impl std::error::Error for NotificationQueueError {}

impl NotificationQueue {
    /// An empty queue for `owner`, in a new epoch, at revision 0.
    #[must_use]
    pub fn from_owner(owner: NotificationQueueOwner) -> Self {
        NotificationQueue {
            owner,
            epoch: NotificationEpoch::new(),
            revision: 0,
            queued_entries: VecDeque::new(),
        }
    }

    /// The process that keeps the queue.
    #[must_use]
    pub fn get_owner(&self) -> NotificationQueueOwner {
        self.owner
    }

    /// The owner's run that posted every entry.
    #[must_use]
    pub fn get_epoch(&self) -> NotificationEpoch {
        self.epoch
    }

    /// How many posts the queue took in this epoch.
    #[must_use]
    pub fn get_revision(&self) -> u64 {
        self.revision
    }

    /// The entries, oldest first.
    pub fn list_queued_entries(&self) -> impl Iterator<Item = &NotificationEntry> {
        self.queued_entries.iter()
    }

    /// Post `text` from koshi itself at `severity` `post_count` times in a
    /// row, the last post arriving at `created_at`, and return the entry the
    /// posts made or changed. `subject` is what the entry reports on, or
    /// `None`.
    ///
    /// `text` becomes [`fit_notification_text`] of it. When the
    /// newest entry has the same source, severity, text and subject, the posts
    /// merge into it: its `repeat_count` rises by `post_count` and its
    /// `created_at` becomes `created_at`, and no entry is added. Otherwise a
    /// new entry with `repeat_count` `post_count` takes the next sequence,
    /// and a queue already holding [`MAX_QUEUED_NOTIFICATION_COUNT`] entries
    /// first evicts its oldest. Either way the revision rises by `post_count`.
    ///
    /// Example: posting `a`, `a`, `b`, `a` once each gives the entries `a` ×2,
    /// `b`, `a`. Posting `a` 3 times, then `a` once, gives the entry `a` ×4.
    pub fn post_core_entry(
        &mut self,
        severity: NotificationSeverity,
        text: &str,
        subject: Option<NotificationSubject>,
        post_count: NonZeroU32,
        created_at: SystemTime,
    ) -> &NotificationEntry {
        self.post_entry(
            NotificationSource::Core,
            severity,
            text,
            subject,
            post_count,
            created_at,
        )
    }

    /// Post `text` from the program in the pane labelled `pane_label` at
    /// `severity` once, arriving at `created_at`, and return the entry the
    /// post made or changed, as [`post_core_entry`](Self::post_core_entry)
    /// does with the source [`NotificationSource::Program`]. `pane_label`
    /// loses every character [`sanitize_text_to_byte_count`] removes and is
    /// cut to [`MAX_NOTIFICATION_PANE_LABEL_BYTE_COUNT`] bytes. A post merges
    /// only into an entry of the same pane label.
    ///
    /// Example: `cargo test` posting `build · failed — exit 101` twice gives
    /// one entry ×2 under the source `Program { pane_label: "cargo test" }`.
    pub fn post_program_entry(
        &mut self,
        pane_label: &str,
        severity: NotificationSeverity,
        text: &str,
        subject: Option<NotificationSubject>,
        created_at: SystemTime,
    ) -> &NotificationEntry {
        let source = NotificationSource::Program {
            pane_label: sanitize_text_to_byte_count(
                pane_label,
                MAX_NOTIFICATION_PANE_LABEL_BYTE_COUNT,
            ),
        };
        self.post_entry(source, severity, text, subject, NonZeroU32::MIN, created_at)
    }

    /// Post `text` from `source` at `severity` `post_count` times in a row,
    /// as [`post_core_entry`](Self::post_core_entry) states for koshi's own
    /// posts.
    fn post_entry(
        &mut self,
        source: NotificationSource,
        severity: NotificationSeverity,
        text: &str,
        subject: Option<NotificationSubject>,
        post_count: NonZeroU32,
        created_at: SystemTime,
    ) -> &NotificationEntry {
        let sanitized_text = fit_notification_text(text);
        self.revision += u64::from(post_count.get());
        let is_repeat = self.queued_entries.back().is_some_and(|newest_entry| {
            newest_entry.source == source
                && newest_entry.severity == severity
                && newest_entry.text == sanitized_text
                && newest_entry.subject == subject
        });
        if is_repeat {
            let newest_entry = self
                .queued_entries
                .back_mut()
                .expect("the entry read above");
            newest_entry.repeat_count = newest_entry.repeat_count.saturating_add(post_count.get());
            newest_entry.created_at = created_at;
            return newest_entry;
        }
        let next_sequence = self
            .queued_entries
            .back()
            .map_or(0, |newest_entry| newest_entry.notification_id.sequence + 1);
        if self.queued_entries.len() == MAX_QUEUED_NOTIFICATION_COUNT {
            self.queued_entries.pop_front();
        }
        self.queued_entries.push_back(NotificationEntry {
            notification_id: NotificationId {
                owner: self.owner,
                epoch: self.epoch,
                sequence: next_sequence,
            },
            source,
            severity,
            text: sanitized_text,
            created_at,
            repeat_count: post_count.get(),
            subject,
        });
        self.queued_entries.back().expect("the entry pushed above")
    }

    /// Post `text` from koshi at `severity` once, the post arriving at
    /// `created_at`, in the place of the newest entry when that entry is from
    /// koshi at `severity` and holds the text `replaced_text`, and return
    /// the entry the post made or changed. `subject` is what the entry
    /// reports on, or `None`.
    ///
    /// `text` and `replaced_text` become [`fit_notification_text`] of them. A post in the place of the
    /// newest entry gives that entry `text` and `subject`, raises its
    /// `repeat_count` by 1, and sets its `created_at` to `created_at`. No
    /// entry is added, and the revision rises by 1. Every other post is
    /// [`post_core_entry`](Self::post_core_entry) of `text` once.
    ///
    /// Example: with the newest entry `bob (2) disconnected` ×1, posting
    /// `bob (2) reconnected` in the place of `bob (2) disconnected` gives the
    /// newest entry `bob (2) reconnected` ×2. With the newest entry
    /// `carol (3) joined remotely`, the same post adds the entry
    /// `bob (2) reconnected`.
    pub fn post_core_entry_replacing(
        &mut self,
        severity: NotificationSeverity,
        text: &str,
        subject: Option<NotificationSubject>,
        replaced_text: &str,
        created_at: SystemTime,
    ) -> &NotificationEntry {
        let sanitized_replaced_text = fit_notification_text(replaced_text);
        let is_replacing = self.queued_entries.back().is_some_and(|newest_entry| {
            newest_entry.source == NotificationSource::Core
                && newest_entry.severity == severity
                && newest_entry.text == sanitized_replaced_text
        });
        if !is_replacing {
            return self.post_core_entry(severity, text, subject, NonZeroU32::MIN, created_at);
        }
        self.revision += 1;
        let newest_entry = self
            .queued_entries
            .back_mut()
            .expect("the entry read above");
        newest_entry.text = fit_notification_text(text);
        newest_entry.subject = subject;
        newest_entry.repeat_count = newest_entry.repeat_count.saturating_add(1);
        newest_entry.created_at = created_at;
        newest_entry
    }

    /// Check a queue another process sent: it holds at most
    /// [`MAX_QUEUED_NOTIFICATION_COUNT`] entries, and every entry's id names
    /// this queue's owner and epoch.
    ///
    /// # Errors
    /// [`NotificationQueueError::TooManyEntries`] for a queue past the bound,
    /// and [`NotificationQueueError::ForeignEntry`] for the first entry whose
    /// id names another owner or epoch.
    pub fn validate_queued_entries(&self) -> Result<(), NotificationQueueError> {
        if self.queued_entries.len() > MAX_QUEUED_NOTIFICATION_COUNT {
            return Err(NotificationQueueError::TooManyEntries {
                queued_entry_count: self.queued_entries.len(),
            });
        }
        match self.queued_entries.iter().find(|queued_entry| {
            queued_entry.notification_id.owner != self.owner
                || queued_entry.notification_id.epoch != self.epoch
        }) {
            Some(foreign_entry) => Err(NotificationQueueError::ForeignEntry {
                notification_id: foreign_entry.notification_id,
            }),
            None => Ok(()),
        }
    }
}

/// `message_text` as it ends on screen: with a `.` after it, unless it ends in
/// `.`, `?`, `!` or `…`, or in a line break. Example: `no tab here` gives
/// `no tab here.`, and `Open a.png?` stays.
#[must_use]
pub fn end_sentence(message_text: &str) -> String {
    let mut ended_text = message_text.to_string();
    if !message_text.is_empty() && !message_text.ends_with(['.', '?', '!', '…', '\n']) {
        ended_text.push('.');
    }
    ended_text
}

#[cfg(test)]
mod tests;
