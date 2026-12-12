//! The automatic forwards of one attached terminal: which pane listening
//! ports it forwards from this machine's localhost, which ports it leaves
//! out, and the notices each change posts. The forward worker thread owns
//! the book and runs the carrier calls that each plan names.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use koshi_core::forward::{ForwardRegisterRefusal, PaneListeningPort};
use koshi_core::ids::PaneId;
use koshi_core::notification::NotificationSeverity;
use koshi_ipc::forward_stream::{ForwardDirection, ForwardListenEnd};
use koshi_link::forward_client::format_forward_register_refusal;

#[cfg(test)]
mod tests;

/// The most automatic forwards one terminal holds: 64.
pub(super) const MAX_AUTOMATIC_FORWARD_COUNT: usize = 64;

/// The most starts one start walk hands out: 128, room for every slot
/// plus as many starts that do not stand.
pub(super) const MAX_AUTOMATIC_START_COUNT_PER_WALK: usize = 2 * MAX_AUTOMATIC_FORWARD_COUNT;

/// The event that makes the worker reconcile the automatic forwards. Each
/// trigger names the left-out ports that the reconcile starts again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AutomaticForwardTrigger {
    /// The session sent a whole set of pane listening ports. Refused ports
    /// and ports that failed on the link start again.
    ReceivedPorts,
    /// The consent this terminal sends changed. No left-out port starts
    /// again.
    ConsentChanged,
    /// The attach link or the forward link came back. Ports that failed
    /// on the link start again.
    LinkRestored,
    /// The router ended a forward this terminal held. No left-out port
    /// starts again.
    ForwardEnded,
    /// The wait after a transport failure ran out while the attach link
    /// stands. Ports that failed on the link start again.
    LinkRetryDue,
    /// Another koshi forward on this machine let go of a port this
    /// terminal was refused. That port starts again.
    PortReleased,
}

impl AutomaticForwardTrigger {
    /// Whether a reconcile for this trigger starts ports that failed on the
    /// link again: `true` for `ReceivedPorts`, `LinkRestored` and
    /// `LinkRetryDue`.
    pub(super) fn should_retry_link_failed(self) -> bool {
        matches!(
            self,
            AutomaticForwardTrigger::ReceivedPorts
                | AutomaticForwardTrigger::LinkRestored
                | AutomaticForwardTrigger::LinkRetryDue
        )
    }
}

/// One notice for the person at this terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ForwardNotice {
    /// How the notice shows.
    pub(super) severity: NotificationSeverity,
    /// The sentence the notice shows.
    pub(super) text: String,
}

/// The next step of the start walk that follows a plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum AutomaticStartStep {
    /// Start the automatic forward of this port, then note its outcome.
    Start(PaneListeningPort),
    /// The walk took every queued port, or the cap left the rest out.
    Finished {
        /// The cap notice. `Some` only on the first walk that leaves a
        /// port out by [`MAX_AUTOMATIC_FORWARD_COUNT`] since the last
        /// walk that left no port out.
        cap_notice: Option<ForwardNotice>,
    },
}

/// The automatic forwards of one attached terminal, and the ports it
/// leaves out.
#[derive(Debug)]
pub(super) struct AutomaticForwardBook {
    /// The name notices give the session's machine: the saved server's
    /// name, else its address.
    server_label: String,
    /// The pane listening ports this terminal forwards when it can, by
    /// port: the session's last set while the consent allows automatic
    /// forwards, else none.
    desired_port_by_port: BTreeMap<u16, PaneListeningPort>,
    /// The automatic forwards this terminal started and holds, by viewer
    /// port. Each connect host is the one its forward dials; the pane and
    /// the program follow the desired set.
    started_port_by_port: BTreeMap<u16, PaneListeningPort>,
    /// Desired ports whose last start was refused. Each one's notice
    /// stands posted until the port starts or leaves the desired set.
    refused_ports: BTreeSet<u16>,
    /// Desired ports whose last start failed on the link: no ticket, a
    /// failed dial, or a dropped link.
    link_failed_ports: BTreeSet<u16>,
    /// Desired ports whose automatic forward the router ended. Each one
    /// starts again only after it leaves the desired set and comes back.
    ended_ports: BTreeSet<u16>,
    /// Refused ports whose holder let go since the last plan. The next
    /// plan starts each one again, whatever its trigger.
    released_refused_ports: BTreeSet<u16>,
    /// The ports the last plan starts that the start walk did not take
    /// yet, in port order.
    queued_start_ports: VecDeque<PaneListeningPort>,
    /// The starts the walk of the last plan handed out.
    walk_start_count: usize,
    /// Whether the cap notice stands posted. A start walk that leaves no
    /// port out clears it.
    has_posted_cap_notice: bool,
}

impl AutomaticForwardBook {
    /// An empty book whose notices name the session's machine
    /// `server_label`.
    pub(super) fn new(server_label: String) -> AutomaticForwardBook {
        AutomaticForwardBook {
            server_label,
            desired_port_by_port: BTreeMap::new(),
            started_port_by_port: BTreeMap::new(),
            refused_ports: BTreeSet::new(),
            link_failed_ports: BTreeSet::new(),
            ended_ports: BTreeSet::new(),
            released_refused_ports: BTreeSet::new(),
            queued_start_ports: VecDeque::new(),
            walk_start_count: 0,
            has_posted_cap_notice: false,
        }
    }

    /// The name notices give the session's machine.
    pub(super) fn get_server_label(&self) -> &str {
        &self.server_label
    }

    /// Replace the desired set with `desired_ports`, and forget the
    /// refused, link-failed and ended marks of every port the new set
    /// does not hold.
    pub(super) fn set_desired_ports(&mut self, desired_ports: Vec<PaneListeningPort>) {
        self.desired_port_by_port = desired_ports
            .into_iter()
            .map(|desired_port| (desired_port.port, desired_port))
            .collect();
        let desired_port_by_port = &self.desired_port_by_port;
        self.refused_ports
            .retain(|port| desired_port_by_port.contains_key(port));
        self.link_failed_ports
            .retain(|port| desired_port_by_port.contains_key(port));
        self.ended_ports
            .retain(|port| desired_port_by_port.contains_key(port));
    }

    /// Note that the router ended the forward that listened on
    /// `listen_end` on the `direction` side. An automatic forward leaves
    /// the book, and its port is marked ended while it stays desired.
    /// Every other forward changes nothing.
    pub(super) fn note_forward_ended(
        &mut self,
        direction: ForwardDirection,
        listen_end: &ForwardListenEnd,
    ) {
        if direction != ForwardDirection::ViewerListen {
            return;
        }
        let ForwardListenEnd::Tcp {
            bind_address: None,
            port,
        } = listen_end
        else {
            return;
        };
        if self.started_port_by_port.remove(port).is_some()
            && self.desired_port_by_port.contains_key(port)
        {
            self.ended_ports.insert(*port);
        }
    }

    /// Plan one reconcile of the started forwards with the desired set, and
    /// return the viewer ports whose automatic forwards stop, in port
    /// order. `held_listen_ends` are the viewer listen ends the carrier
    /// holds.
    ///
    /// 1. A started port whose automatic listen end the carrier no longer
    ///    holds leaves the book.
    /// 2. A started port closes when the desired set does not hold it, or
    ///    holds it under another connect host. A started port whose pane
    ///    or program changed takes the new labels.
    /// 3. Each desired port is queued for the start walk, in port order,
    ///    unless a held listen end other than a closing one listens on its
    ///    port, it is marked ended, it is refused and neither `trigger` nor
    ///    a release of its holder starts it again, or it is link-failed and
    ///    `trigger` does not start it again. The queue replaces the one
    ///    before, and the releases are forgotten.
    pub(super) fn plan_reconcile(
        &mut self,
        held_listen_ends: &[ForwardListenEnd],
        trigger: AutomaticForwardTrigger,
    ) -> Vec<u16> {
        self.started_port_by_port
            .retain(|port, _| held_listen_ends.contains(&build_automatic_listen_end(*port)));
        let mut closing_ports: Vec<u16> = Vec::new();
        for (port, started_port) in &mut self.started_port_by_port {
            match self.desired_port_by_port.get(port) {
                Some(desired_port) if desired_port.connect_host == started_port.connect_host => {
                    *started_port = desired_port.clone();
                }
                _ => closing_ports.push(*port),
            }
        }
        for closing_port in &closing_ports {
            self.started_port_by_port.remove(closing_port);
        }
        let closing_listen_ends: Vec<ForwardListenEnd> = closing_ports
            .iter()
            .map(|closing_port| build_automatic_listen_end(*closing_port))
            .collect();
        let held_ports: BTreeSet<u16> = held_listen_ends
            .iter()
            .filter(|held_listen_end| !closing_listen_ends.contains(held_listen_end))
            .filter_map(|held_listen_end| match held_listen_end {
                ForwardListenEnd::Tcp { port, .. } => Some(*port),
                _ => None,
            })
            .collect();
        let should_retry_refused = trigger == AutomaticForwardTrigger::ReceivedPorts;
        let should_retry_link_failed = trigger.should_retry_link_failed();
        self.queued_start_ports.clear();
        for (port, desired_port) in &self.desired_port_by_port {
            if held_ports.contains(port) || self.ended_ports.contains(port) {
                continue;
            }
            if self.refused_ports.contains(port)
                && !should_retry_refused
                && !self.released_refused_ports.contains(port)
            {
                continue;
            }
            if self.link_failed_ports.contains(port) && !should_retry_link_failed {
                continue;
            }
            self.queued_start_ports.push_back(desired_port.clone());
        }
        self.released_refused_ports.clear();
        self.walk_start_count = 0;
        closing_ports
    }

    /// Note that another koshi forward on this machine let go of `port`.
    /// A refused port starts again at the next plan; any other port changes
    /// nothing.
    pub(super) fn note_forward_port_released(&mut self, port: u16) {
        if self.refused_ports.contains(&port) {
            self.released_refused_ports.insert(port);
        }
    }

    /// Take the next step of the start walk. The walk takes the queued
    /// ports in order while fewer than [`MAX_AUTOMATIC_FORWARD_COUNT`]
    /// automatic forwards stand, so a refused start leaves its slot to the
    /// next port, and while it handed out fewer than
    /// [`MAX_AUTOMATIC_START_COUNT_PER_WALK`] starts. A walk that meets
    /// either limit with ports still queued drops them and finishes with
    /// the cap notice mark raised. A walk that empties the queue finishes
    /// with the mark cleared.
    pub(super) fn take_next_start(&mut self) -> AutomaticStartStep {
        let has_room_for_start = self.started_port_by_port.len() < MAX_AUTOMATIC_FORWARD_COUNT
            && self.walk_start_count < MAX_AUTOMATIC_START_COUNT_PER_WALK;
        match self.queued_start_ports.pop_front() {
            None => AutomaticStartStep::Finished {
                cap_notice: self.update_cap_notice(false),
            },
            Some(starting_port) if has_room_for_start => {
                self.walk_start_count += 1;
                AutomaticStartStep::Start(starting_port)
            }
            Some(_) => {
                self.queued_start_ports.clear();
                AutomaticStartStep::Finished {
                    cap_notice: self.update_cap_notice(true),
                }
            }
        }
    }

    /// Set the cap notice mark from `has_port_left_out_by_cap`, and return
    /// the notice when the mark rises.
    fn update_cap_notice(&mut self, has_port_left_out_by_cap: bool) -> Option<ForwardNotice> {
        if !has_port_left_out_by_cap {
            self.has_posted_cap_notice = false;
            return None;
        }
        if self.has_posted_cap_notice {
            return None;
        }
        self.has_posted_cap_notice = true;
        Some(ForwardNotice {
            severity: NotificationSeverity::Warning,
            text: format!(
                "{} listens on more ports than koshi forwards by itself \
                 ({MAX_AUTOMATIC_FORWARD_COUNT}); koshi forward -L <port>",
                self.server_label
            ),
        })
    }

    /// Note that the automatic forward of `started_port` started, and
    /// return its notice. Example: `localhost:5173 → desk (pane …a1b2,
    /// node)`.
    pub(super) fn note_forward_started(
        &mut self,
        started_port: PaneListeningPort,
    ) -> ForwardNotice {
        let port = started_port.port;
        self.refused_ports.remove(&port);
        self.link_failed_ports.remove(&port);
        let text = format!(
            "localhost:{port} \u{2192} {} ({})",
            self.server_label,
            format_pane_program_label(started_port.pane_id, &started_port.program_name),
        );
        self.started_port_by_port.insert(port, started_port);
        ForwardNotice {
            severity: NotificationSeverity::Info,
            text,
        }
    }

    /// Note that the start of `refused_port` was refused with `refusal`.
    /// Returns the refusal notice when the port is not marked refused yet,
    /// and `None` when it is. A record that ended during its registration
    /// marks the port ended, with no notice.
    pub(super) fn note_forward_refused(
        &mut self,
        refused_port: &PaneListeningPort,
        refusal: &ForwardRegisterRefusal,
    ) -> Option<ForwardNotice> {
        let port = refused_port.port;
        if *refusal == ForwardRegisterRefusal::RecordEndedDuringRegistration {
            self.note_forward_ended_at_start(port);
            return None;
        }
        self.link_failed_ports.remove(&port);
        if !self.refused_ports.insert(port) {
            return None;
        }
        let text = match refusal {
            ForwardRegisterRefusal::ListenPortTaken { .. } => format!(
                "localhost:{port} is in use on this machine, so {}'s {port} ({}) is not \
                 forwarded; koshi forward -L {}:{port}",
                self.server_label,
                format_pane_program_label(refused_port.pane_id, &refused_port.program_name),
                compute_suggested_port_after_taken(port),
            ),
            ForwardRegisterRefusal::ListenPermissionDenied { .. } => format!(
                "this account cannot listen on port {port}; koshi forward -L {}:{port}",
                compute_suggested_port_after_permission_denied(port),
            ),
            other_refusal => format_forward_register_refusal(
                other_refusal,
                ForwardDirection::ViewerListen,
                port,
                &self.server_label,
            ),
        };
        Some(ForwardNotice {
            severity: NotificationSeverity::Warning,
            text,
        })
    }

    /// Note that the lock of `refused_port`'s loopback port could not be
    /// taken, with `failure_text`: the port is marked refused. Returns the
    /// notice when the port is not marked refused yet, and `None` when it
    /// is. Example: `desk's port 5173 is not forwarded: the lock of
    /// localhost:5173 could not be taken: Permission denied (os error 13)`.
    pub(super) fn note_forward_lock_failed(
        &mut self,
        refused_port: &PaneListeningPort,
        failure_text: &str,
    ) -> Option<ForwardNotice> {
        let port = refused_port.port;
        self.link_failed_ports.remove(&port);
        if !self.refused_ports.insert(port) {
            return None;
        }
        Some(ForwardNotice {
            severity: NotificationSeverity::Warning,
            text: format!(
                "{}'s port {port} is not forwarded: {failure_text}",
                self.server_label
            ),
        })
    }

    /// Note that the router ended the record of `port` while its start
    /// ran: the port is marked ended.
    pub(super) fn note_forward_ended_at_start(&mut self, port: u16) {
        self.link_failed_ports.remove(&port);
        self.ended_ports.insert(port);
    }

    /// Note that the start of `failed_port` failed on the link: it and
    /// every port still queued for the start walk are marked link-failed,
    /// and the queue empties. Returns the notice that names them with
    /// `failure_text` when at least one of them was not marked link-failed
    /// yet, and `None` when every one was. Example: `desk's ports 5173,
    /// 8000 are not forwarded: the forward link dropped`.
    pub(super) fn note_starts_failed_on_link(
        &mut self,
        failed_port: PaneListeningPort,
        failure_text: &str,
    ) -> Option<ForwardNotice> {
        let mut failed_ports: Vec<PaneListeningPort> = vec![failed_port];
        failed_ports.extend(self.queued_start_ports.drain(..));
        let mut has_new_failed_port = false;
        for failed_port in &failed_ports {
            if self.link_failed_ports.insert(failed_port.port) {
                has_new_failed_port = true;
            }
        }
        if !has_new_failed_port {
            return None;
        }
        let port_list_text = failed_ports
            .iter()
            .map(|failed_port| failed_port.port.to_string())
            .collect::<Vec<String>>()
            .join(", ");
        let text = if failed_ports.len() == 1 {
            format!(
                "{}'s port {port_list_text} is not forwarded: {failure_text}",
                self.server_label
            )
        } else {
            format!(
                "{}'s ports {port_list_text} are not forwarded: {failure_text}",
                self.server_label
            )
        };
        Some(ForwardNotice {
            severity: NotificationSeverity::Warning,
            text,
        })
    }
}

/// The listen end of the automatic forward on viewer port `port`: TCP on
/// the loopback addresses, with no bind address.
pub(super) fn build_automatic_listen_end(port: u16) -> ForwardListenEnd {
    ForwardListenEnd::Tcp {
        bind_address: None,
        port,
    }
}

/// The listen port a taken-port notice suggests instead of `port`:
/// `port + 1`, and `port - 1` for 65535. Example: 5173 gives 5174.
fn compute_suggested_port_after_taken(port: u16) -> u16 {
    if port == u16::MAX {
        port - 1
    } else {
        port + 1
    }
}

/// The listen port a permission notice suggests instead of `port`:
/// `port + 8000` below 1024, else `port + 1`, and `port - 1` for
/// 65535. Example: 80 gives 8080.
fn compute_suggested_port_after_permission_denied(port: u16) -> u16 {
    if port < 1024 {
        port + 8000
    } else if port == u16::MAX {
        port - 1
    } else {
        port + 1
    }
}

/// The pane-and-program label a forward notice names: the pane's short
/// label, with `, <program_name>` when the session named a program.
/// Example: `pane …a1b2, vite`, or `pane …a1b2` for an empty program
/// name.
fn format_pane_program_label(pane_id: PaneId, program_name: &str) -> String {
    if program_name.is_empty() {
        pane_id.format_short_label()
    } else {
        format!("{}, {program_name}", pane_id.format_short_label())
    }
}
