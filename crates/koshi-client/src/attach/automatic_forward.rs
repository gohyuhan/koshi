//! The automatic forwards of one attached terminal: which pane listening
//! ports it forwards from this machine's localhost, on which localhost port
//! each one listens, which ports it leaves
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

/// How many localhost ports in a row a forward tries, its own number first: 20.
pub(super) const MOVED_PORT_CANDIDATE_COUNT: u16 = 20;

/// What a privileged port is moved up by when this account cannot listen on
/// it: port 80 tries 8080 next.
const UNPRIVILEGED_PORT_OFFSET: u16 = 8000;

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

/// One automatic forward that stands.
#[derive(Debug, Clone, PartialEq, Eq)]
struct StartedForward {
    /// The listening port it forwards. Its connect host is the one the
    /// forward dials; the pane and the program follow the desired set.
    listening_port: PaneListeningPort,
    /// The localhost port of this machine that it listens on.
    viewer_port: u16,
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
    /// The automatic forwards this terminal started and holds, by the
    /// session machine's port.
    started_port_by_port: BTreeMap<u16, StartedForward>,
    /// The localhost port the last automatic forward of each desired port
    /// listened on. The next start of that port tries it first.
    viewer_port_by_port: BTreeMap<u16, u16>,
    /// Desired ports whose last start was refused. Each one's notice
    /// stands posted until the port starts or leaves the desired set.
    refused_ports: BTreeSet<u16>,
    /// Desired ports whose last start failed on the link: no ticket, a
    /// failed dial, or a dropped link.
    link_failed_ports: BTreeSet<u16>,
    /// Desired ports whose automatic forward the router ended. Each one
    /// starts again only after it leaves the desired set and comes back.
    ended_ports: BTreeSet<u16>,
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
            viewer_port_by_port: BTreeMap::new(),
            refused_ports: BTreeSet::new(),
            link_failed_ports: BTreeSet::new(),
            ended_ports: BTreeSet::new(),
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
        self.viewer_port_by_port
            .retain(|port, _| desired_port_by_port.contains_key(port));
    }

    /// The localhost port the last automatic forward of `port` listened on,
    /// while the port stays desired.
    pub(super) fn find_last_viewer_port(&self, port: u16) -> Option<u16> {
        self.viewer_port_by_port.get(&port).copied()
    }

    /// Whether `port` is a desired port of the session's machine.
    pub(super) fn is_desired_port(&self, port: u16) -> bool {
        self.desired_port_by_port.contains_key(&port)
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
        let Some(ended_port) = self
            .started_port_by_port
            .iter()
            .find(|(_, started_forward)| started_forward.viewer_port == *port)
            .map(|(&remote_port, _)| remote_port)
        else {
            return;
        };
        self.started_port_by_port.remove(&ended_port);
        if self.desired_port_by_port.contains_key(&ended_port) {
            self.ended_ports.insert(ended_port);
        }
    }

    /// Plan one reconcile of the started forwards with the desired set, and
    /// return the localhost ports whose automatic forwards stop, in the order
    /// of the ports they forward. `held_listen_ends` are the viewer listen
    /// ends the carrier holds, and `localhost_routes` the localhost port and
    /// the session machine's port of each viewer forward `localhost` reaches.
    ///
    /// 1. A started port whose automatic listen end the carrier no longer
    ///    holds leaves the book.
    /// 2. A started port closes when the desired set does not hold it, or
    ///    holds it under another connect host. A started port whose pane
    ///    or program changed takes the new labels.
    /// 3. Each desired port is queued for the start walk, in port order,
    ///    unless it stands started, a viewer forward other than a closing one
    ///    reaches it, it is marked ended, it is refused and `trigger` does
    ///    not start it again, or it is link-failed and `trigger` does not
    ///    start it again. The queue replaces the one before.
    pub(super) fn plan_reconcile(
        &mut self,
        held_listen_ends: &[ForwardListenEnd],
        localhost_routes: &[(u16, u16)],
        trigger: AutomaticForwardTrigger,
    ) -> Vec<u16> {
        self.started_port_by_port.retain(|_, started_forward| {
            held_listen_ends.contains(&build_automatic_listen_end(started_forward.viewer_port))
        });
        let mut closing_ports: Vec<u16> = Vec::new();
        let mut closing_viewer_ports: Vec<u16> = Vec::new();
        for (port, started_forward) in &mut self.started_port_by_port {
            match self.desired_port_by_port.get(port) {
                Some(desired_port)
                    if desired_port.connect_host == started_forward.listening_port.connect_host =>
                {
                    started_forward.listening_port = desired_port.clone();
                }
                _ => {
                    closing_ports.push(*port);
                    closing_viewer_ports.push(started_forward.viewer_port);
                }
            }
        }
        for closing_port in &closing_ports {
            self.started_port_by_port.remove(closing_port);
        }
        let reached_ports: BTreeSet<u16> = localhost_routes
            .iter()
            .filter(|(viewer_port, _)| !closing_viewer_ports.contains(viewer_port))
            .map(|&(_, port)| port)
            .collect();
        let should_retry_refused = trigger == AutomaticForwardTrigger::ReceivedPorts;
        let should_retry_link_failed = trigger.should_retry_link_failed();
        self.queued_start_ports.clear();
        for (port, desired_port) in &self.desired_port_by_port {
            if self.started_port_by_port.contains_key(port)
                || reached_ports.contains(port)
                || self.ended_ports.contains(port)
            {
                continue;
            }
            if self.refused_ports.contains(port) && !should_retry_refused {
                continue;
            }
            if self.link_failed_ports.contains(port) && !should_retry_link_failed {
                continue;
            }
            self.queued_start_ports.push_back(desired_port.clone());
        }
        self.walk_start_count = 0;
        closing_viewer_ports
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

    /// Note that the automatic forward of `started_port` started on the
    /// localhost port `viewer_port`, and return its notice. Examples:
    /// `localhost:5173 → desk (pane …a1b2, node)`, and
    /// `localhost:5174 → desk port 5173 (pane …a1b2, node)`.
    pub(super) fn note_forward_started(
        &mut self,
        started_port: PaneListeningPort,
        viewer_port: u16,
    ) -> ForwardNotice {
        let port = started_port.port;
        self.refused_ports.remove(&port);
        self.link_failed_ports.remove(&port);
        let text = format!(
            "{} ({})",
            format_forward_route(viewer_port, &self.server_label, port),
            format_pane_program_label(started_port.pane_id, &started_port.program_name),
        );
        self.viewer_port_by_port.insert(port, viewer_port);
        self.started_port_by_port.insert(
            port,
            StartedForward {
                listening_port: started_port,
                viewer_port,
            },
        );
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
                "localhost:{port} and the ports koshi tries after it are in use on this machine, \
                 so {}'s {port} ({}) is not forwarded; koshi forward -L <free port>:{port}",
                self.server_label,
                format_pane_program_label(refused_port.pane_id, &refused_port.program_name),
            ),
            ForwardRegisterRefusal::ListenPermissionDenied { .. } => format!(
                "this account cannot listen on port {port} or the ports koshi tries after it; \
                 koshi forward -L <free port>:{port}"
            ),
            other_refusal => format_forward_register_refusal(
                other_refusal,
                ForwardDirection::ViewerListen,
                port,
                "this machine",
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

/// The words for a forward from `localhost:<viewer_port>` to `port` of the
/// machine `server_label`: `localhost:5173 → desk`, and
/// `localhost:5174 → desk port 5173` when the two ports differ.
pub(super) fn format_forward_route(viewer_port: u16, server_label: &str, port: u16) -> String {
    if viewer_port == port {
        format!("localhost:{viewer_port} \u{2192} {server_label}")
    } else {
        format!("localhost:{viewer_port} \u{2192} {server_label} port {port}")
    }
}

/// The `MOVED_PORT_CANDIDATE_COUNT` ports from `first_port` up, stopping at
/// 65535.
fn list_ports_from(first_port: u16) -> impl Iterator<Item = u16> {
    (first_port..=u16::MAX).take(usize::from(MOVED_PORT_CANDIDATE_COUNT))
}

/// The localhost ports a forward of `port` tries, in order: `remembered_port`,
/// then `port` and the ports after it, without the ones `is_avoided` names
/// besides `port` itself.
pub(super) fn list_viewer_port_candidates(
    port: u16,
    remembered_port: Option<u16>,
    is_avoided: impl Fn(u16) -> bool,
) -> VecDeque<u16> {
    let moved_ports = list_ports_from(port).filter(|&candidate_port| {
        Some(candidate_port) != remembered_port
            && (candidate_port == port || !is_avoided(candidate_port))
    });
    remembered_port.into_iter().chain(moved_ports).collect()
}

/// The localhost ports a forward of the privileged `port` tries after this
/// account could not listen on it: from `port` plus 8000 up.
pub(super) fn list_unprivileged_port_candidates(
    port: u16,
    is_avoided: impl Fn(u16) -> bool,
) -> VecDeque<u16> {
    list_ports_from(port + UNPRIVILEGED_PORT_OFFSET)
        .filter(|&candidate_port| !is_avoided(candidate_port))
        .collect()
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
