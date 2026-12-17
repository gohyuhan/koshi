//! The mount lifetime of one session folder: first use mounts it,
//! attached terminals hold it, and an idle folder with an empty outbox
//! unmounts when the system allows it.

use std::time::{Duration, Instant};

/// The tracks of one folder's mount lifetime.
#[derive(Debug, Clone)]
pub(crate) struct SessionFolderMountLifetime {
    idle_duration: Duration,
    is_mounted: bool,
    attached_terminal_count: u32,
    idle_since: Option<Instant>,
}

impl SessionFolderMountLifetime {
    /// Start unmounted with an idle duration of `idle_minutes`.
    pub(crate) fn new(idle_minutes: u32) -> SessionFolderMountLifetime {
        SessionFolderMountLifetime {
            idle_duration: Duration::from_secs(u64::from(idle_minutes) * 60),
            is_mounted: false,
            attached_terminal_count: 0,
            idle_since: None,
        }
    }

    /// The idle minutes this folder waits before an unmount.
    pub(crate) fn idle_minutes(&self) -> u32 {
        u32::try_from(self.idle_duration.as_secs() / 60).unwrap_or(u32::MAX)
    }

    /// Whether the folder is mounted.
    pub(crate) fn is_mounted(&self) -> bool {
        self.is_mounted
    }

    /// The number of attached terminals that hold the folder.
    pub(crate) fn attached_terminal_count(&self) -> u32 {
        self.attached_terminal_count
    }

    /// Mount the folder at its first use: an open, a folder link, or
    /// `koshi folder`.
    pub(crate) fn note_first_use(&mut self, now: Instant) {
        if self.is_mounted {
            return;
        }
        self.is_mounted = true;
        if self.attached_terminal_count == 0 {
            self.idle_since = Some(now);
        }
    }

    /// Attach one terminal and hold the folder mounted.
    pub(crate) fn attach_terminal(&mut self, now: Instant) {
        self.note_first_use(now);
        self.attached_terminal_count = self.attached_terminal_count.saturating_add(1);
        self.idle_since = None;
    }

    /// Detach one terminal. When none remains, the idle time starts.
    pub(crate) fn detach_terminal(&mut self, now: Instant) {
        self.attached_terminal_count = self.attached_terminal_count.saturating_sub(1);
        if self.attached_terminal_count == 0 {
            self.idle_since = Some(now);
        }
    }

    /// The time the folder becomes idle enough to unmount.
    pub(crate) fn next_idle_unmount_at(&self, is_outbox_empty: bool) -> Option<Instant> {
        if !self.is_mounted || self.attached_terminal_count != 0 || !is_outbox_empty {
            return None;
        }
        let idle_since = self.idle_since?;
        idle_since.checked_add(self.idle_duration)
    }

    /// Whether the folder may attempt to unmount now: mounted, no
    /// attached terminal, an empty outbox, and the idle time passed.
    pub(crate) fn should_attempt_unmount(&self, now: Instant, is_outbox_empty: bool) -> bool {
        if !self.is_mounted || self.attached_terminal_count != 0 || !is_outbox_empty {
            return false;
        }
        match self.idle_since {
            Some(idle_since) => now.saturating_duration_since(idle_since) >= self.idle_duration,
            None => false,
        }
    }

    /// The system refused the unmount because a program holds a file
    /// open. Retry after the next idle period.
    pub(crate) fn note_unmount_refused(&mut self, now: Instant) {
        self.idle_since = Some(now);
    }

    /// The unmount completed.
    pub(crate) fn note_unmounted(&mut self) {
        self.is_mounted = false;
        self.attached_terminal_count = 0;
        self.idle_since = None;
    }

    /// Whether a grant end forces an unmount now. A mounted folder
    /// unmounts at once regardless of attached terminals or outbox.
    pub(crate) fn should_force_unmount_on_grant_end(&self) -> bool {
        self.is_mounted
    }
}

#[cfg(test)]
mod tests;
