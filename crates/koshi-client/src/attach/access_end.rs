//! The warning before the access to the server of a remote attachment ends.
//!
//! 1. The server says on each connection how long the grant still works
//!    ([`AccessTerm`]).
//! 2. One card warns when a tenth of the grant's lifetime is left: 2 hours 24
//!    minutes before the end of a grant of 24 hours.
//! 3. A connection that opens in that last tenth warns at once, unless a card
//!    already warned.
//! 4. A connection that opens before that last tenth, as after a new invite,
//!    starts the count again. A grant with no end warns never.

use std::num::NonZeroU32;
use std::time::{Duration, SystemTime};

use koshi_core::notification::NotificationSeverity;
use koshi_ipc::machine_uptime::MachineUptime;
use koshi_ipc::remote_tokens::MAX_TOKEN_LIFETIME_DURATION;
use koshi_ipc::remote_wire::AccessTerm;

use super::paste_upload::format_time_left;
use crate::Client;

#[cfg(test)]
mod tests;

/// The part of a grant's lifetime that is left when the card warns: one tenth.
const WARNING_LIFETIME_DIVISOR: u64 = 10;

/// When the access of one remote attachment ends, and whether a card warned.
#[derive(Debug, Default)]
pub(super) struct AccessEndWatch {
    /// The warning that is not due yet, or `None` for access with no end and
    /// after the card.
    waiting_warning: Option<WaitingWarning>,
    /// Whether a card warned of the end of the grant.
    is_warning_posted: bool,
}

/// A warning that waits for its time. Both times are on this machine's uptime
/// clock, which counts the time that the machine sleeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WaitingWarning {
    /// When the card is due.
    due_at: MachineUptime,
    /// When the access ends.
    access_ends_at: MachineUptime,
}

impl AccessEndWatch {
    /// Take `access_term`, what the server said on the connection it admitted at
    /// `admitted_at`. `None` is a grant with no end.
    pub(super) fn take_access_term(
        &mut self,
        access_term: Option<AccessTerm>,
        admitted_at: MachineUptime,
    ) {
        self.waiting_warning = None;
        let Some(access_term) = access_term else {
            self.is_warning_posted = false;
            return;
        };
        let longest_lifetime_ms = MAX_TOKEN_LIFETIME_DURATION.as_secs() * 1_000;
        let time_left_ms = access_term.time_left_ms.min(longest_lifetime_ms);
        let warning_time_left_ms = access_term.lifetime_ms / WARNING_LIFETIME_DIVISOR;
        let warning_wait_ms = time_left_ms.saturating_sub(warning_time_left_ms);
        if warning_wait_ms > 0 {
            self.is_warning_posted = false;
        }
        if self.is_warning_posted {
            return;
        }
        let admitted_at_ms = admitted_at.get_millis();
        self.waiting_warning = Some(WaitingWarning {
            due_at: MachineUptime::from_millis(admitted_at_ms.saturating_add(warning_wait_ms)),
            access_ends_at: MachineUptime::from_millis(admitted_at_ms.saturating_add(time_left_ms)),
        });
    }

    /// How long until the card is due, or `None` when no card waits.
    pub(super) fn compute_next_wakeup(&self) -> Option<Duration> {
        let waiting_warning = self.waiting_warning?;
        let current_uptime = MachineUptime::read()?;
        Some(compute_time_until(waiting_warning.due_at, current_uptime))
    }

    /// The time that the access still has at `current_uptime`, when the card is
    /// due then, else `None`. It gives each warning once.
    fn take_due_warning(&mut self, current_uptime: MachineUptime) -> Option<Duration> {
        let waiting_warning = self
            .waiting_warning
            .take_if(|waiting_warning| waiting_warning.due_at <= current_uptime)?;
        self.is_warning_posted = true;
        Some(compute_time_until(
            waiting_warning.access_ends_at,
            current_uptime,
        ))
    }

    /// Post the card on `client` when it is due. `server_label` names the server.
    /// `granted_session_name` names the one session that the grant reaches, and
    /// is `None` for a grant for the whole machine.
    pub(super) fn post_due_warning(
        &mut self,
        client: &mut Client,
        server_label: &str,
        granted_session_name: Option<&str>,
    ) {
        if self.waiting_warning.is_none() {
            return;
        }
        let Some(time_left_duration) =
            MachineUptime::read().and_then(|current_uptime| self.take_due_warning(current_uptime))
        else {
            return;
        };
        client.post_core_notification(
            NotificationSeverity::Warning,
            &format_access_end_warning(server_label, granted_session_name, time_left_duration),
            NonZeroU32::MIN,
            SystemTime::now(),
        );
    }
}

/// The time from `current_uptime` to `later_uptime`, or zero once it passed.
fn compute_time_until(later_uptime: MachineUptime, current_uptime: MachineUptime) -> Duration {
    Duration::from_millis(
        later_uptime
            .get_millis()
            .saturating_sub(current_uptime.get_millis()),
    )
}

/// The text of the card.
///
/// Example: `desk`, a grant for the whole machine and 2 hours 24 minutes give
/// ``Access to desk ends in 2h 24m. After that, a lost link does not come back.
/// To keep access, run `koshi invite` on desk, then `koshi join --invite`
/// here. `koshi invite --expires never` gives access with no end``.
fn format_access_end_warning(
    server_label: &str,
    granted_session_name: Option<&str>,
    time_left_duration: Duration,
) -> String {
    let access_end_text = if time_left_duration.is_zero() {
        format!("Access to {server_label} ended. A lost link does not come back")
    } else {
        let left_second_count =
            u64::try_from(time_left_duration.as_millis().div_ceil(1_000)).unwrap_or(u64::MAX);
        format!(
            "Access to {server_label} ends in {}. After that, a lost link does not come back",
            format_time_left(left_second_count)
        )
    };
    let invite_steps_text = match granted_session_name {
        Some(session_name) => format!(
            "run `koshi invite --session {session_name}` on {server_label}, then `koshi join \
             --invite` here"
        ),
        None => format!(
            "run `koshi invite` on {server_label}, then `koshi join --invite` here. `koshi \
             invite --expires never` gives access with no end"
        ),
    };
    format!("{access_end_text}. To keep access, {invite_steps_text}.")
}
