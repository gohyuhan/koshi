//! Whether the link to a session on another machine still answers, and when
//! this machine changed its network or slept.
//!
//! [`LinkCheck`] waits for the answer to typed input and to each heartbeat.
//! After 3 seconds with no byte from the session it asks for a check, a
//! `MeasureRoundTrip` request. After 5 seconds the tabline reads
//! `no answer for 5s`, and the number counts up. Any byte from the session ends
//! the wait.
//!
//! [`NetworkWatch`] reports each change of the addresses of this machine.
//! [`MachineSleepClock`] tells whether the machine slept during a wait. After
//! either one, a link that leaves from an address this machine no longer has is
//! dead, and any other link must answer a check within 2 seconds plus the last
//! round trip. Bytes from the session start those seconds again.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use koshi_host::address_watch::{
    is_address_usable, AddressNotice, AddressWatch, FollowedAddresses,
};
use koshi_ipc::machine_uptime::MachineUptime;
use koshi_ipc::transport::FrameReader;

use super::Incoming;

#[cfg(test)]
mod tests;

/// How long input waits for a byte of the session before a check goes out: 3
/// seconds.
const CHECK_WAIT_DURATION: Duration = Duration::from_secs(3);

/// How long input waits for a byte of the session before the tabline says so: 5
/// seconds.
const NO_ANSWER_TAG_WAIT_DURATION: Duration = Duration::from_secs(5);

/// How long a link has to answer after a change of the network, on top of its
/// last round trip: 2 seconds.
const NETWORK_CHANGE_ANSWER_DURATION: Duration = Duration::from_secs(2);

/// How much longer than its wait a machine that did not sleep can be away: 5
/// seconds.
const MIN_SLEEP_DURATION: Duration = Duration::from_secs(5);

/// The wait for one answer of the session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AnswerWait {
    /// When the wait started, or when a byte last arrived after it.
    quiet_since: Instant,
    /// The read count of the link at that time.
    seen_read_count: u64,
    /// The `MeasureRoundTrip` request that asks the session, once one went
    /// out.
    check_request_id: Option<u64>,
    /// When the link counts as dead, set by a change of the network.
    dead_at: Option<Instant>,
}

/// What the caller does after [`LinkCheck::take_due_step`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LinkCheckStep {
    /// Nothing is due.
    Wait,
    /// Send a `MeasureRoundTrip` request.
    SendCheck,
    /// Leave the link: it gave no answer after a change of the network.
    LeaveLink,
}

/// The answer check of one link to a session on another machine.
#[derive(Debug)]
pub(super) struct LinkCheck {
    /// The address of this machine that the link leaves from.
    local_address: SocketAddr,
    /// How many reads of the link gave bytes. The link's reader thread counts
    /// it.
    received_read_count: Arc<AtomicU64>,
    /// The wait that runs, or `None` while nothing waits for the session.
    answer_wait: Option<AnswerWait>,
}

impl LinkCheck {
    /// The check of a new link that leaves from `local_address`, and
    /// `frame_reader`, the reading half of that link, which counts its reads for
    /// the check from here on.
    pub(super) fn start(
        frame_reader: FrameReader,
        local_address: SocketAddr,
    ) -> (FrameReader, Self) {
        let received_read_count = Arc::new(AtomicU64::new(0));
        (
            frame_reader.count_received_reads(Arc::clone(&received_read_count)),
            LinkCheck {
                local_address,
                received_read_count,
                answer_wait: None,
            },
        )
    }

    /// Note that a request that the session answers went out at `sent_at`, and
    /// start the wait when none runs. `round_trip_request_id` is its id when it
    /// is a `MeasureRoundTrip`, and `None` for typed input.
    pub(super) fn note_request_sent(
        &mut self,
        round_trip_request_id: Option<u64>,
        sent_at: Instant,
    ) {
        let answer_wait = self.start_wait(sent_at);
        if round_trip_request_id.is_some() {
            answer_wait.check_request_id = round_trip_request_id;
        }
    }

    /// The wait that runs, started at `current_time` when none does.
    fn start_wait(&mut self, current_time: Instant) -> &mut AnswerWait {
        self.answer_wait.get_or_insert(AnswerWait {
            quiet_since: current_time,
            seen_read_count: self.received_read_count.load(Ordering::SeqCst),
            check_request_id: None,
            dead_at: None,
        })
    }

    /// End the wait when `request_id` is its check: the session answered it.
    pub(super) fn note_round_trip_answer(&mut self, request_id: u64) {
        if self
            .answer_wait
            .is_some_and(|answer_wait| answer_wait.check_request_id == Some(request_id))
        {
            self.answer_wait = None;
        }
    }

    /// Note a change of the network, or a sleep of this machine, at
    /// `current_time`. Returns whether the link can still answer: `false` when
    /// this machine no longer has the address that the link leaves from.
    ///
    /// A link that can answer has until 2 seconds plus `round_trip_duration`
    /// to answer a check. A second change before that leaves the time as it is.
    pub(super) fn note_network_change(
        &mut self,
        round_trip_duration: Duration,
        current_time: Instant,
    ) -> bool {
        if !is_address_usable(self.local_address) {
            return false;
        }
        let answer_wait = self.start_wait(current_time);
        if answer_wait.dead_at.is_none() {
            answer_wait.quiet_since = current_time;
            answer_wait.dead_at =
                Some(current_time + NETWORK_CHANGE_ANSWER_DURATION + round_trip_duration);
        }
        true
    }

    /// Count the bytes that arrived, and return what is due at
    /// `current_time`.
    ///
    /// `last_written_request_id` is the newest request that the link took. A
    /// check that still waits behind other requests is no sign of a dead link,
    /// and its time starts again.
    pub(super) fn take_due_step(
        &mut self,
        round_trip_duration: Duration,
        last_written_request_id: u64,
        current_time: Instant,
    ) -> LinkCheckStep {
        let received_read_count = self.received_read_count.load(Ordering::SeqCst);
        let Some(answer_wait) = &mut self.answer_wait else {
            return LinkCheckStep::Wait;
        };
        let next_dead_at = current_time + NETWORK_CHANGE_ANSWER_DURATION + round_trip_duration;
        if received_read_count != answer_wait.seen_read_count {
            if answer_wait.dead_at.is_none() {
                self.answer_wait = None;
                return LinkCheckStep::Wait;
            }
            answer_wait.seen_read_count = received_read_count;
            answer_wait.quiet_since = current_time;
            answer_wait.dead_at = Some(next_dead_at);
        }
        let Some(check_request_id) = answer_wait.check_request_id else {
            let is_check_due = answer_wait.dead_at.is_some()
                || current_time >= answer_wait.quiet_since + CHECK_WAIT_DURATION;
            return if is_check_due {
                LinkCheckStep::SendCheck
            } else {
                LinkCheckStep::Wait
            };
        };
        if answer_wait
            .dead_at
            .is_none_or(|dead_at| current_time < dead_at)
        {
            return LinkCheckStep::Wait;
        }
        if last_written_request_id < check_request_id {
            answer_wait.dead_at = Some(next_dead_at);
            return LinkCheckStep::Wait;
        }
        LinkCheckStep::LeaveLink
    }

    /// The whole seconds since the last byte of the session, as the tabline
    /// draws them in `no answer for 5s`. `None` with no wait, and before 5
    /// seconds.
    pub(super) fn find_no_answer_seconds(&self, current_time: Instant) -> Option<u32> {
        let quiet_duration = current_time.saturating_duration_since(self.answer_wait?.quiet_since);
        if quiet_duration < NO_ANSWER_TAG_WAIT_DURATION {
            return None;
        }
        Some(u32::try_from(quiet_duration.as_secs()).unwrap_or(u32::MAX))
    }

    /// How long after `current_time` the next check, the next number of the tag
    /// or the end of the link is due, whichever comes first. `None` with no
    /// wait.
    pub(super) fn compute_next_wakeup(&self, current_time: Instant) -> Option<Duration> {
        let answer_wait = self.answer_wait?;
        let quiet_duration = current_time.saturating_duration_since(answer_wait.quiet_since);
        let next_tag_duration = if quiet_duration < NO_ANSWER_TAG_WAIT_DURATION {
            NO_ANSWER_TAG_WAIT_DURATION
        } else {
            Duration::from_secs(quiet_duration.as_secs() + 1)
        };
        let mut next_wakeup_at = answer_wait.quiet_since + next_tag_duration;
        if answer_wait.check_request_id.is_none() {
            next_wakeup_at = next_wakeup_at.min(answer_wait.quiet_since + CHECK_WAIT_DURATION);
        }
        if let Some(dead_at) = answer_wait.dead_at {
            next_wakeup_at = next_wakeup_at.min(dead_at);
        }
        Some(next_wakeup_at.saturating_duration_since(current_time))
    }
}

/// Reports each change of the addresses of this machine to the attachment loop.
pub(super) struct NetworkWatch {
    /// Whether an address changed since the last
    /// [`take_network_change`](Self::take_network_change).
    has_unread_change: Arc<AtomicBool>,
    /// The watch of the system. `None` when it could not start, and then no
    /// change is reported.
    _address_watch: Option<AddressWatch>,
}

impl NetworkWatch {
    /// Watch every address of this machine. Each change also puts
    /// [`Incoming::NetworkChanged`] on `incoming_sender` when the channel has
    /// room.
    pub(super) fn start(incoming_sender: mpsc::SyncSender<Incoming>) -> Self {
        let has_unread_change = Arc::new(AtomicBool::new(false));
        let noted_change = Arc::clone(&has_unread_change);
        let watch_result =
            AddressWatch::start(
                FollowedAddresses::Every,
                move |address_notice| match address_notice {
                    AddressNotice::AddressesChanged => {
                        noted_change.store(true, Ordering::SeqCst);
                        let _ = incoming_sender.try_send(Incoming::NetworkChanged);
                    }
                    AddressNotice::WatchEnded { watch_error } => {
                        tracing::warn!(%watch_error, "the watch of this machine's addresses ended");
                    }
                },
            );
        NetworkWatch {
            has_unread_change,
            _address_watch: watch_result
                .inspect_err(|watch_error| {
                    tracing::warn!(%watch_error, "could not watch this machine's addresses");
                })
                .ok(),
        }
    }

    /// Whether an address changed since the last call.
    pub(super) fn take_network_change(&self) -> bool {
        self.has_unread_change.swap(false, Ordering::SeqCst)
    }
}

/// The clocks read before one wait of the attachment loop.
pub(super) struct MachineSleepClock {
    /// The clock at the start of the wait.
    started_at: Instant,
    /// The uptime at the start of the wait, the time asleep included.
    started_uptime: Option<MachineUptime>,
    /// The longest time the wait can take, or `None` for no limit.
    wait_duration: Option<Duration>,
}

impl MachineSleepClock {
    /// Read the clocks at the start of a wait of at most `wait_duration`.
    pub(super) fn start(wait_duration: Option<Duration>) -> Self {
        MachineSleepClock {
            started_at: Instant::now(),
            started_uptime: MachineUptime::read(),
            wait_duration,
        }
    }

    /// How long this machine slept since the wait started. `None` when it did not,
    /// and when the system gives no uptime.
    pub(super) fn find_sleep_duration(&self) -> Option<Duration> {
        let (started_uptime, ended_uptime) = self.started_uptime.zip(MachineUptime::read())?;
        let uptime_duration = Duration::from_millis(
            ended_uptime
                .get_millis()
                .saturating_sub(started_uptime.get_millis()),
        );
        find_sleep_in_wait(
            uptime_duration,
            self.started_at.elapsed(),
            self.wait_duration,
        )
    }
}

/// How long the machine slept in a wait of at most `wait_duration`, or `None`
/// when it was away no longer than [`MIN_SLEEP_DURATION`].
/// `uptime_duration` is how long the wait took with the time asleep, and
/// `clock_duration` is how long [`Instant`] says it took, which leaves that
/// time out on Linux and macOS.
///
/// Example: a wait of at most 10 seconds that took 600 seconds of uptime holds
/// a sleep of 590 seconds or more on every system.
fn find_sleep_in_wait(
    uptime_duration: Duration,
    clock_duration: Duration,
    wait_duration: Option<Duration>,
) -> Option<Duration> {
    let awake_duration = match wait_duration {
        Some(wait_duration) => clock_duration.min(wait_duration),
        None => clock_duration,
    };
    uptime_duration
        .checked_sub(awake_duration)
        .filter(|sleep_duration| *sleep_duration > MIN_SLEEP_DURATION)
}
