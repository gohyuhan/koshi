//! Automatic forwards of the ports pane programs listen on: which
//! attached clients may receive the port set, the one scan thread per
//! session server, and the loop's one-second scan schedule. The loop
//! owns the schedule through its wakeup deadline; the scan thread owns
//! the [`ListeningPortScanner`] and posts every finished scan; the loop
//! alone compares it with the set it holds. This process serves one session (genesis
//! seeds exactly one), and every send filters the set to the panes of
//! the receiving client's session. Pane output is read for printed ports only
//! while an eligible client reads the session. The first such client starts one
//! read of the text that each pane shows.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::net::IpAddr;
use std::sync::mpsc::{Receiver, Sender};
use std::time::{Duration, Instant};

use koshi_core::client::ClientOrigin;
use koshi_core::forward::PaneListeningPort;
use koshi_core::ids::{ClientId, PaneId};
use koshi_host::process_tree::{list_process_records, ProcessTreeIndex};
use koshi_host::socket_table::ListeningPortScanner;

use crate::runtime::command::port_detection::port_hint::PortHints;
use crate::runtime::event::RuntimeEvent;
use crate::server::Server;

pub(crate) mod port_hint;
#[cfg(test)]
mod tests;

/// How often the session scans while an eligible client reads it: 1 s.
pub(crate) const PORT_SCAN_INTERVAL_DURATION: Duration = Duration::from_secs(1);

/// One scan order from the loop to the scan thread: the pane roots at
/// send time.
#[derive(Debug, Clone)]
pub struct PaneListeningPortScanRequest {
    /// Each live pane root: pane id and root process id.
    pub(crate) pane_roots: Vec<(PaneId, u32)>,
    /// The ports the panes printed with a loopback address.
    pub(crate) hinted_ports: BTreeSet<u16>,
}

/// What one scan of a session server found.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PaneListeningPortScanResult {
    /// The ports the processes under the panes listen on, in port order.
    pub pane_listening_ports: Vec<PaneListeningPort>,
    /// The printed ports the scan looked for.
    pub hinted_ports: BTreeSet<u16>,
    /// The listen address of each of those ports that this user listens on.
    pub hinted_address_by_port: BTreeMap<u16, IpAddr>,
}

/// The owner one indexed process gives a listening socket: its pane
/// and its program name, as the process table read them at load time.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PaneListeningPortOwner {
    /// The pane the process runs under.
    pane_id: PaneId,
    /// The file name of the process's program. Empty when the system
    /// did not tell it.
    program_name: String,
}

/// Start the one scan thread of a session server. It posts every
/// finished scan to `inbox_sender` as
/// [`RuntimeEvent::ListeningPortScanFinished`]. It ends when the
/// returned sender drops.
pub fn spawn_listening_port_scan_thread(
    inbox_sender: Sender<RuntimeEvent>,
) -> Sender<PaneListeningPortScanRequest> {
    let (request_sender, request_receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        run_listening_port_scan_thread(request_receiver, inbox_sender);
    });
    request_sender
}

/// Run scan requests in order until the queue closes. Every finished
/// scan posts its result; the loop alone compares it with the set it
/// holds.
fn run_listening_port_scan_thread(
    request_receiver: Receiver<PaneListeningPortScanRequest>,
    inbox_sender: Sender<RuntimeEvent>,
) {
    let mut scanner = ListeningPortScanner::new();
    while let Ok(scan_request) = request_receiver.recv() {
        let PaneListeningPortScanRequest {
            pane_roots,
            hinted_ports,
        } = scan_request;
        let root_process_ids: HashSet<u32> = pane_roots
            .iter()
            .map(|(_, root_process_id)| *root_process_id)
            .collect();
        let scan_result = scanner
            .scan_listening_ports(&root_process_ids, &hinted_ports, &mut || {
                load_pane_listening_port_owners(&pane_roots)
            })
            .map(|listening_port_scan| PaneListeningPortScanResult {
                pane_listening_ports: listening_port_scan
                    .pane_ports
                    .into_iter()
                    .map(|(listening_port, owner)| {
                        build_pane_listening_port(
                            owner.pane_id,
                            listening_port.port,
                            listening_port.listen_address,
                            owner.program_name,
                        )
                    })
                    .collect(),
                hinted_ports,
                hinted_address_by_port: listening_port_scan.hinted_address_by_port,
            });
        let finished_event = RuntimeEvent::ListeningPortScanFinished { scan_result };
        if inbox_sender.send(finished_event).is_err() {
            break;
        }
    }
}

/// The entry for a listener of `pane_id` on `port`, with the address a
/// connection to `listen_address` dials.
fn build_pane_listening_port(
    pane_id: PaneId,
    port: u16,
    listen_address: IpAddr,
    program_name: String,
) -> PaneListeningPort {
    PaneListeningPort {
        pane_id,
        port,
        connect_host: koshi_host::socket_table::compute_listening_port_connect_host(listen_address)
            .to_string(),
        program_name,
    }
}

/// Load the owner of each process under `pane_roots` from one read of
/// the process table and one index of it, keyed by process id. A process
/// two roots both reach keeps the first root's pane. `None` when the
/// process table does not read.
fn load_pane_listening_port_owners(
    pane_roots: &[(PaneId, u32)],
) -> Option<HashMap<u32, PaneListeningPortOwner>> {
    let all_process_records = list_process_records().ok()?;
    let process_tree_index = ProcessTreeIndex::build(&all_process_records);
    let mut owner_by_process_id: HashMap<u32, PaneListeningPortOwner> = HashMap::new();
    for &(pane_id, root_process_id) in pane_roots {
        for process_id in list_member_process_ids_of_pane(root_process_id, &process_tree_index) {
            let Some(process_record) = process_tree_index.find_record(process_id) else {
                continue;
            };
            owner_by_process_id
                .entry(process_id)
                .or_insert_with(|| PaneListeningPortOwner {
                    pane_id,
                    program_name: process_record.executable_name.clone(),
                });
        }
    }
    Some(owner_by_process_id)
}

/// The member process ids of the pane whose root is `root_process_id`,
/// root included, read from `process_tree_index`. Empty when the index
/// holds no record of the root.
pub(crate) fn list_member_process_ids_of_pane(
    root_process_id: u32,
    process_tree_index: &ProcessTreeIndex<'_>,
) -> HashSet<u32> {
    let Some(root_record) = process_tree_index.find_record(root_process_id) else {
        return HashSet::new();
    };
    let member_records = process_tree_index.list_member_records(std::slice::from_ref(root_record));
    let mut process_ids: HashSet<u32> = HashSet::from([root_process_id]);
    for member_record in &member_records {
        process_ids.insert(member_record.process_id);
    }
    process_ids
}

impl Server {
    /// Whether `client_id` may receive automatic forwards of pane
    /// listening ports: a whole-machine remote client, reading this
    /// session, whose consent allows machine actions and automatic
    /// forwards.
    pub(crate) fn is_client_eligible_for_port_detection(&self, client_id: ClientId) -> bool {
        if self.client_ids_awaiting_reconnect.contains(&client_id) {
            return false;
        }
        let Some(session) = self.get_session_for_client(client_id) else {
            return false;
        };
        let Some(client) = session.clients.get_client_by_id(client_id) else {
            return false;
        };
        if client.get_origin()
            != (ClientOrigin::Remote {
                has_whole_machine_grant: true,
            })
        {
            return false;
        }
        let Some(viewer_consent) = self.viewer_consent_by_client_id.get(&client_id) else {
            return false;
        };
        if !viewer_consent.can_server_act_on_viewer || !viewer_consent.should_auto_forward_ports {
            return false;
        }
        let Some(subscriber_id) = self.find_subscriber_id_by_client_id(client_id) else {
            return false;
        };
        !self.event_bus.is_awaiting_attach_answer(subscriber_id)
    }

    /// Every attached client that may receive automatic forwards, in
    /// session order.
    pub(crate) fn list_port_detection_eligible_client_ids(&self) -> Vec<ClientId> {
        let mut eligible_client_ids = Vec::new();
        for session in self.session_by_id.values() {
            for client in session.clients.list_attached_clients() {
                let client_id = client.get_client_id();
                if self.is_client_eligible_for_port_detection(client_id) {
                    eligible_client_ids.push(client_id);
                }
            }
        }
        eligible_client_ids
    }

    /// The whole set of pane listening ports this session holds for
    /// `client_id`, in port order and filtered to its session, when
    /// the client may receive automatic forwards and the session holds
    /// a set; `None` otherwise.
    pub(crate) fn find_client_pane_listening_ports(
        &self,
        client_id: ClientId,
    ) -> Option<Vec<PaneListeningPort>> {
        if !self.is_client_eligible_for_port_detection(client_id) {
            return None;
        }
        self.pane_listening_ports
            .as_ref()
            .map(|pane_listening_ports| {
                self.filter_pane_listening_ports_for_client(client_id, pane_listening_ports)
            })
    }

    /// The entries of `pane_listening_ports` whose pane belongs to
    /// `client_id`'s session.
    fn filter_pane_listening_ports_for_client(
        &self,
        client_id: ClientId,
        pane_listening_ports: &[PaneListeningPort],
    ) -> Vec<PaneListeningPort> {
        let Some(client_session_id) = self
            .get_session_for_client(client_id)
            .map(|session| session.session_id)
        else {
            return Vec::new();
        };
        pane_listening_ports
            .iter()
            .filter(|pane_listening_port| {
                self.get_session_for_pane(pane_listening_port.pane_id)
                    .is_some_and(|session| session.session_id == client_session_id)
            })
            .cloned()
            .collect()
    }

    /// Send the set `pane_listening_ports` holds to every eligible
    /// client attached to this session, filtered per client.
    pub(crate) fn send_pane_listening_ports_to_eligible_clients(
        &mut self,
        pane_listening_ports: &[PaneListeningPort],
    ) {
        for client_id in self.list_port_detection_eligible_client_ids() {
            let Some(subscriber_id) = self.find_subscriber_id_by_client_id(client_id) else {
                continue;
            };
            let client_pane_listening_ports =
                self.filter_pane_listening_ports_for_client(client_id, pane_listening_ports);
            self.event_bus
                .send_pane_listening_ports(subscriber_id, client_pane_listening_ports);
        }
    }

    /// Note that `client_id` may newly receive automatic forwards, or
    /// may no longer: a newly eligible client takes the current set at
    /// once when one exists, and a client that stopped being eligible
    /// stops the scan when no eligible client is left.
    /// `is_port_detection_eligible_before_change` names its state before the change.
    pub(crate) fn note_client_port_detection_eligibility_change(
        &mut self,
        client_id: ClientId,
        is_port_detection_eligible_before_change: bool,
    ) {
        let is_now_eligible = self.is_client_eligible_for_port_detection(client_id);
        if is_now_eligible && !is_port_detection_eligible_before_change {
            if let Some(pane_listening_ports) = self.pane_listening_ports.clone() {
                if let Some(subscriber_id) = self.find_subscriber_id_by_client_id(client_id) {
                    let client_pane_listening_ports = self
                        .filter_pane_listening_ports_for_client(client_id, &pane_listening_ports);
                    self.event_bus
                        .send_pane_listening_ports(subscriber_id, client_pane_listening_ports);
                }
            }
            if self.next_port_scan_deadline.is_none() {
                self.next_port_scan_deadline = Some(Instant::now());
                self.read_shown_port_hints();
            }
        }
        if is_port_detection_eligible_before_change && !is_now_eligible {
            self.note_port_detection_eligible_client_lost();
        }
    }

    /// Note that an eligible client stopped being eligible or left: with
    /// none left the scan stops and the last set clears. The clients left
    /// take nothing.
    pub(crate) fn note_port_detection_eligible_client_lost(&mut self) {
        if self.list_port_detection_eligible_client_ids().is_empty() {
            self.pane_listening_ports = None;
            self.stop_port_detection();
        }
    }

    /// Stop the scans: no due time, no scan thread, and no printed port
    /// looked for. Pane output is not read for printed ports until a client
    /// becomes eligible again.
    fn stop_port_detection(&mut self) {
        self.next_port_scan_deadline = None;
        self.port_scan_sender = None;
        self.port_hints = PortHints::default();
    }

    /// Read the text that each pane shows, its history included, for printed
    /// loopback addresses, as output that the panes wrote before this call.
    ///
    /// Example: a pane that printed `Local: http://localhost:5173/` before the
    /// first eligible client attached looks for port 5173.
    fn read_shown_port_hints(&mut self) {
        for (pane_id, terminal_engine) in &self.terminal_engine_by_pane_id {
            let text_view = terminal_engine.get_terminal_state().get_text_view();
            let mut shown_text = String::new();
            for row_index in text_view.get_first_row_index()..=text_view.get_last_row_index() {
                shown_text.push_str(&text_view.read_row_text(row_index));
                if !text_view.is_soft_wrapped(row_index) {
                    shown_text.push('\n');
                }
            }
            self.port_hints.read_shown_pane_text(*pane_id, &shown_text);
        }
    }

    /// Send one scan order at its due time. A missing or future due
    /// time returns at once, before any client is read. The due time
    /// stands only while an eligible client reads the session. A due
    /// time that finds a scan running sends nothing.
    pub(crate) fn run_due_port_detection_scan(&mut self, current_time: Instant) {
        let Some(next_port_scan_deadline) = self.next_port_scan_deadline else {
            return;
        };
        if current_time < next_port_scan_deadline || self.is_port_scan_in_flight {
            return;
        }
        if self.list_port_detection_eligible_client_ids().is_empty() {
            self.stop_port_detection();
            return;
        }
        self.ensure_port_scan_thread();
        let Some(scan_sender) = &self.port_scan_sender else {
            self.stop_port_detection();
            return;
        };
        let pane_roots: Vec<(PaneId, u32)> = self
            .list_live_pane_records()
            .into_iter()
            .map(|carried_pane| (carried_pane.pane_id, carried_pane.process_id))
            .collect();
        let scan_request = PaneListeningPortScanRequest {
            pane_roots,
            hinted_ports: self.port_hints.list_ports(),
        };
        if scan_sender.send(scan_request).is_ok() {
            self.is_port_scan_in_flight = true;
        } else {
            self.port_scan_sender = None;
        }
        self.next_port_scan_deadline = Some(current_time + PORT_SCAN_INTERVAL_DURATION);
    }

    /// Start the scan thread at the first eligible client, when an
    /// inbox sender stands attached. Its queue drops again when no
    /// eligible client is left.
    fn ensure_port_scan_thread(&mut self) {
        if self.port_scan_sender.is_some() {
            return;
        }
        let Some(inbox_sender) = &self.runtime_inbox_sender else {
            return;
        };
        self.port_scan_sender = Some(spawn_listening_port_scan_thread(inbox_sender.clone()));
    }

    /// The earliest scan due time, for the dispatch pass's wait. `None`
    /// while a scan runs: its finished event wakes the pass.
    pub(crate) fn find_next_port_scan_deadline(&self) -> Option<Instant> {
        if self.is_port_scan_in_flight {
            return None;
        }
        self.next_port_scan_deadline
    }

    /// Apply one finished scan: clear the in-flight mark. A failed
    /// scan keeps the last set and sends nothing. A scanned set the
    /// loop already holds sends nothing; a new one stands and goes to
    /// every eligible client. A result that lands after the last
    /// eligible client left is discarded.
    pub(crate) fn handle_port_scan_finished(
        &mut self,
        scan_result: Result<
            PaneListeningPortScanResult,
            koshi_host::socket_table::ListeningPortScanError,
        >,
    ) {
        self.is_port_scan_in_flight = false;
        if self.list_port_detection_eligible_client_ids().is_empty() {
            self.stop_port_detection();
            return;
        }
        self.next_port_scan_deadline = Some(Instant::now() + PORT_SCAN_INTERVAL_DURATION);
        let Ok(scan_result) = scan_result else {
            return;
        };
        let scanned_pane_listening_ports = self.merge_hinted_ports(scan_result);
        if self.pane_listening_ports.as_ref() != Some(&scanned_pane_listening_ports) {
            self.pane_listening_ports = Some(scanned_pane_listening_ports.clone());
            self.send_pane_listening_ports_to_eligible_clients(&scanned_pane_listening_ports);
        }
    }

    /// The ports of `scan_result` in port order: those of the processes under
    /// the panes, and each hinted port that this user listens on, as a port of
    /// the pane that printed it, with no program name. Counts the scan against
    /// the hints.
    fn merge_hinted_ports(
        &mut self,
        scan_result: PaneListeningPortScanResult,
    ) -> Vec<PaneListeningPort> {
        let answered_ports = scan_result.hinted_address_by_port.keys().copied().collect();
        self.port_hints
            .note_scan(&scan_result.hinted_ports, &answered_ports);
        let mut pane_listening_ports = scan_result.pane_listening_ports;
        let process_ports: HashSet<u16> = pane_listening_ports
            .iter()
            .map(|pane_listening_port| pane_listening_port.port)
            .collect();
        for (port, listen_address) in scan_result.hinted_address_by_port {
            if process_ports.contains(&port) {
                continue;
            }
            let Some(pane_id) = self.port_hints.find_pane_id(port) else {
                continue;
            };
            pane_listening_ports.push(build_pane_listening_port(
                pane_id,
                port,
                listen_address,
                String::new(),
            ));
        }
        pane_listening_ports.sort_by_key(|pane_listening_port| pane_listening_port.port);
        pane_listening_ports
    }
}
