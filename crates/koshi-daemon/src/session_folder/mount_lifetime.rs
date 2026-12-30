//! The mount lifetime of one session folder: first use mounts it,
//! attached terminals hold it, and an idle folder with an empty outbox
//! unmounts when the system allows it.

use std::time::{Duration, Instant};

/// The tracks of one folder's mount lifetime.
#[derive(Debug, Clone)]
pub(crate) struct SessionFolderMountLifetime {
    idle_duration: Duration,
    is_mounted: bool,
    attached_terminal_count: usize,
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

    /// Whether a terminal is attached.
    pub(crate) fn has_attached_terminal(&self) -> bool {
        self.attached_terminal_count > 0
    }

    /// Record that `attached_terminal_count` terminals are attached. The idle
    /// time starts when the last one detaches, and stops while any is attached.
    pub(crate) fn set_attached_terminal_count(
        &mut self,
        attached_terminal_count: usize,
        now: Instant,
    ) {
        if attached_terminal_count > 0 {
            self.idle_since = None;
        } else if self.attached_terminal_count > 0 {
            self.idle_since = Some(now);
        }
        self.attached_terminal_count = attached_terminal_count;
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
}

#[cfg(test)]
mod tests;
