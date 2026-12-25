//! Renderers for the remote access of this machine: why the port is not open,
//! the lines about the open port and `koshi.kdl`, the lines naming each grant a
//! revoke stopped, the warning before a revoke that also reaches a host-wide
//! grant, and the listing of every grant this machine has made.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use super::*;
use koshi_core::text::sanitize_reported_text;
use koshi_host::host_addresses::HostAddress;
use koshi_ipc::remote_tokens::{TokenEntry, TokenScope};
use koshi_ipc::router::{RemoteListenSetting, DEFAULT_REMOTE_LISTEN_PORT};

/// Whether another machine can connect to this one, once `koshi invite` asked
/// for the port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteReady {
    /// The `koshi.kdl` the router reads names no listen address, no port is
    /// open, and there is no terminal to ask in.
    NoTerminal {
        /// The `koshi.kdl` the router reads, or `None` when it reads none.
        router_config_file_path: Option<PathBuf>,
    },
    /// The operator answered no to letting other machines connect.
    Off,
    /// The router did not open the port on the address `koshi.kdl` names.
    Blocked {
        /// Whether remote access is switched on.
        is_remote_access_enabled: bool,
        /// Why, with no closing period.
        open_refusal: String,
        /// How to connect to the port that is still open, or `None` when none
        /// is.
        connect_target: Option<ConnectTarget>,
    },
    /// Remote access is on, and this is where it serves.
    On {
        /// How to connect to the open port.
        connect_target: ConnectTarget,
        /// What there is to say about the port and `koshi.kdl`, one line each,
        /// in this order.
        remote_listen_notes: Vec<RemoteListenNote>,
    },
}

/// An open remote port, and what an invite code for it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectTarget {
    /// The IP address and port remote clients are served on.
    pub remote_listen_address: SocketAddr,
    /// The addresses of this machine in the family of
    /// `remote_listen_address` when it is `0.0.0.0`, `[::ffff:0.0.0.0]` or
    /// `[::]`, in the order
    /// [`list_host_addresses`](koshi_host::host_addresses::list_host_addresses)
    /// gives. `[::ffff:0.0.0.0]` gives the IPv4 addresses. Empty for every
    /// other address.
    pub host_addresses: Vec<HostAddress>,
    /// The name this machine goes by, as
    /// [`get_local_hostname`](koshi_pty::working_directory::get_local_hostname)
    /// gives it, or `None` when the OS cannot say.
    pub host_name: Option<String>,
    /// The fingerprint of the certificate the remote listener presents,
    /// as 64 lowercase hex characters.
    pub certificate_fingerprint: String,
}

/// One line about the open port and `koshi.kdl`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteListenNote {
    /// [`DEFAULT_REMOTE_LISTEN_PORT`] could not be opened, so the router took a
    /// free port.
    DefaultPortTaken,
    /// The router wrote the open address in the `koshi.kdl` it reads.
    AddressSaved {
        /// That file.
        config_file_path: PathBuf,
    },
    /// The router could not write the open address in the `koshi.kdl` it reads.
    AddressNotSaved {
        /// That file.
        config_file_path: PathBuf,
        /// Why it was not changed.
        save_error: String,
    },
    /// The `koshi.kdl` the router reads does not name the open address.
    FileChanged {
        /// That file.
        config_file_path: PathBuf,
        /// What its `remote-listen` line says.
        remote_listen_setting: RemoteListenSetting,
    },
    /// The router has no config directory, so no `koshi.kdl` names the open
    /// address.
    RouterReadsNoFile,
}

/// Why the listen address of the running router is not the one `koshi.kdl`
/// names now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigMismatch {
    /// The running router reads `config_file_path`, and the `remote-listen`
    /// line of that file does not name the router's address.
    FileChanged {
        /// The `koshi.kdl` the router reads.
        config_file_path: PathBuf,
        /// What the `remote-listen` line of that file says now.
        remote_listen_setting: RemoteListenSetting,
    },
    /// The running router names no `koshi.kdl` that it reads, and the
    /// `remote-listen` line of this koshi's file does not name the router's
    /// address.
    UnnamedRouterFile {
        /// The `koshi.kdl` this koshi reads, or `None` when this koshi has no
        /// config directory.
        config_file_path: Option<PathBuf>,
        /// What the `remote-listen` line of `config_file_path` says.
        remote_listen_setting: RemoteListenSetting,
    },
}

/// The line for a router whose `koshi.kdl` names no listen address, with no
/// terminal to ask in, without a last newline. `router_config_file_path` is
/// that file, or `None` when the router reads none.
pub(crate) fn render_missing_listen_address(router_config_file_path: Option<&Path>) -> String {
    let config_file_description = match router_config_file_path {
        Some(router_config_file_path) => router_config_file_path.display().to_string(),
        None => "koshi.kdl".to_string(),
    };
    format!(
        "koshi.kdl names no remote listen address, and there is no terminal to ask in. Add \
         `remote-listen \"0.0.0.0:{DEFAULT_REMOTE_LISTEN_PORT}\"` to {config_file_description}, \
         then run `koshi invite`."
    )
}

/// The line for a port that did not open while no port is open, without a last
/// newline. `open_refusal` says why, with no closing period.
///
/// Example: remote access off and the refusal `the remote listener could not
/// open 192.0.2.20:7654: Address already in use` give `remote access stays off,
/// and the port did not open: the remote listener could not open
/// 192.0.2.20:7654: Address already in use. Run \`koshi invite\` once that is
/// fixed.`
pub(crate) fn render_port_refusal(is_remote_access_enabled: bool, open_refusal: &str) -> String {
    let remote_access_state = if is_remote_access_enabled {
        "remote access is on"
    } else {
        "remote access stays off"
    };
    format!(
        "{remote_access_state}, and the port did not open: {}. Run `koshi invite` once that is \
         fixed.",
        sanitize_reported_text(open_refusal)
    )
}

/// One line per entry of `remote_listen_notes`, for a port open on
/// `remote_listen_address`.
pub(crate) fn render_remote_listen_notes(
    remote_listen_notes: &[RemoteListenNote],
    remote_listen_address: SocketAddr,
) -> String {
    remote_listen_notes
        .iter()
        .map(|remote_listen_note| {
            render_remote_listen_note(remote_listen_note, remote_listen_address)
        })
        .collect()
}

/// The line for `remote_listen_note`, for a port open on
/// `remote_listen_address`.
fn render_remote_listen_note(
    remote_listen_note: &RemoteListenNote,
    remote_listen_address: SocketAddr,
) -> String {
    match remote_listen_note {
        RemoteListenNote::DefaultPortTaken => format!(
            "port {DEFAULT_REMOTE_LISTEN_PORT} could not be opened, so the router took port {}.\n",
            remote_listen_address.port()
        ),
        RemoteListenNote::AddressSaved { config_file_path } => format!(
            "saved `remote-listen \"{remote_listen_address}\"` in {}, so the port opens each time \
             koshi starts.\n",
            config_file_path.display()
        ),
        RemoteListenNote::AddressNotSaved {
            config_file_path,
            save_error,
        } => format!(
            "the port is open until the router ends, because {} was not changed: {save_error}. To \
             open it each time koshi starts, add `remote-listen \"{remote_listen_address}\"` to that \
             file.\n",
            config_file_path.display()
        ),
        RemoteListenNote::FileChanged {
            config_file_path,
            remote_listen_setting,
        } => render_file_changed_note(
            config_file_path,
            remote_listen_setting,
            remote_listen_address,
        ),
        RemoteListenNote::RouterReadsNoFile => {
            "the port is open until the router ends, because the router reads no koshi.kdl.\n"
                .to_string()
        }
    }
}

/// `the remote listen address <address>` for `Some`, `no remote listen
/// address` for `None`.
pub(crate) fn describe_listen_address(remote_listen_address: Option<SocketAddr>) -> String {
    match remote_listen_address {
        Some(remote_listen_address) => format!("the remote listen address {remote_listen_address}"),
        None => "no remote listen address".to_string(),
    }
}

/// What a `koshi.kdl` says about the listen address: `names the remote listen
/// address <address>`, `names no remote listen address`, or `gives no remote
/// listen address that can be used: <config error>`.
fn describe_remote_listen_setting(remote_listen_setting: &RemoteListenSetting) -> String {
    match remote_listen_setting {
        RemoteListenSetting::Unset => "names no remote listen address".to_string(),
        RemoteListenSetting::Address(named_address) => {
            format!("names the remote listen address {named_address}")
        }
        RemoteListenSetting::Invalid { config_error } => format!(
            "gives no remote listen address that can be used: {}",
            sanitize_reported_text(config_error)
        ),
    }
}

/// `the running router reads <router path>, not <path>, and only the router's
/// file sets the remote port`, with no closing period, for a router that reads
/// another `koshi.kdl` than this koshi.
///
/// `router_config_file_path` is the file the router reads, and
/// `config_file_path` is the file this koshi reads. `None` when either one is
/// `None`, and when both paths count as one file ([`is_one_config_file`]). Reads
/// neither file.
pub(crate) fn describe_other_router_file(
    router_config_file_path: Option<&Path>,
    config_file_path: Option<&Path>,
) -> Option<String> {
    let router_config_file_path = router_config_file_path?;
    let config_file_path = config_file_path?;
    if is_one_config_file(
        router_config_file_path,
        config_file_path,
        resolve_real_config_path,
    ) {
        return None;
    }
    Some(format!(
        "the running router reads {}, not {}, and only the router's file sets the remote port",
        router_config_file_path.display(),
        config_file_path.display()
    ))
}

/// How long [`is_one_config_file`] waits for the file system.
const PATH_LOOKUP_WAIT_DURATION: Duration = Duration::from_secs(1);

/// Whether `first_path` and `second_path` count as one file: both are equal, or
/// `resolve_path` gives one path for both. Equal paths are not looked up. With
/// [`resolve_real_config_path`], a symbolic link and its target count as one
/// file, and two hard links to one file count as two files.
///
/// `resolve_path` runs on a thread of its own. When it gives no answer within
/// [`PATH_LOOKUP_WAIT_DURATION`], such as for a path on a network mount that
/// stopped answering, two paths that are not equal count as two files.
pub(crate) fn is_one_config_file(
    first_path: &Path,
    second_path: &Path,
    resolve_path: impl Fn(&Path) -> PathBuf + Send + 'static,
) -> bool {
    if first_path == second_path {
        return true;
    }
    let (lookup_sender, lookup_receiver) = mpsc::channel();
    let first_path = first_path.to_path_buf();
    let second_path = second_path.to_path_buf();
    // A thread that cannot start drops the sender, which ends the wait.
    let _ = std::thread::Builder::new()
        .name("koshi-path-lookup".to_string())
        .spawn(move || {
            let _ = lookup_sender.send(resolve_path(&first_path) == resolve_path(&second_path));
        });
    lookup_receiver
        .recv_timeout(PATH_LOOKUP_WAIT_DURATION)
        .unwrap_or(false)
}

/// `config_file_path` with every symbolic link in it followed. For a file that
/// is absent, the links of its folder are followed. A path whose folder cannot
/// be resolved comes back as it is.
fn resolve_real_config_path(config_file_path: &Path) -> PathBuf {
    if let Ok(real_file_path) = std::fs::canonicalize(config_file_path) {
        return real_file_path;
    }
    match (config_file_path.parent(), config_file_path.file_name()) {
        (Some(folder_path), Some(file_name)) => match std::fs::canonicalize(folder_path) {
            Ok(real_folder_path) => real_folder_path.join(file_name),
            Err(_) => config_file_path.to_path_buf(),
        },
        _ => config_file_path.to_path_buf(),
    }
}

/// The facts behind `config_mismatch`, with no step and no closing period.
/// `router_listen_address` is the address the running router listens on while
/// `is_listening` holds, and else the one it read when it started.
///
/// - [`ConfigMismatch::FileChanged`]: `<path> <setting>, and the running
///   router listens on <address>`, or `and the running router read
///   <router address> from it when it started` while nothing listens.
/// - [`ConfigMismatch::UnnamedRouterFile`]: `the running router does not name
///   the koshi.kdl it reads, and listens on <address>`, or `and read <router
///   address> when it started` while nothing listens, then `; this koshi reads
///   <path>, which <setting>`, or `; this koshi reads no koshi.kdl`.
///
/// `<setting>` is `names the remote listen address <address>`, `names no remote
/// listen address`, or `gives no remote listen address that can be used:
/// <config error>`.
///
/// Example: `FileChanged` for `/home/user/.config/koshi/koshi.kdl` naming
/// `127.0.0.1:7654`, and a router that read none, gives
/// `/home/user/.config/koshi/koshi.kdl names the remote listen address
/// 127.0.0.1:7654, and the running router read no remote listen address from
/// it when it started`.
#[must_use]
pub fn render_config_mismatch_fact(
    config_mismatch: &ConfigMismatch,
    router_listen_address: Option<SocketAddr>,
    is_listening: bool,
) -> String {
    match config_mismatch {
        ConfigMismatch::FileChanged {
            config_file_path,
            remote_listen_setting,
        } => render_file_changed_fact(
            config_file_path,
            remote_listen_setting,
            router_listen_address,
            is_listening,
        ),
        ConfigMismatch::UnnamedRouterFile {
            config_file_path,
            remote_listen_setting,
        } => {
            let router_address_description = describe_listen_address(router_listen_address);
            let router_fact = if is_listening {
                format!("listens on {router_address_description}")
            } else {
                format!("read {router_address_description} when it started")
            };
            let config_file_description = match config_file_path {
                Some(config_file_path) => format!(
                    "{}, which {}",
                    config_file_path.display(),
                    describe_remote_listen_setting(remote_listen_setting)
                ),
                None => "no koshi.kdl".to_string(),
            };
            format!(
                "the running router does not name the koshi.kdl it reads, and {router_fact}; \
                 this koshi reads {config_file_description}"
            )
        }
    }
}

/// The [`ConfigMismatch::FileChanged`] text of [`render_config_mismatch_fact`].
fn render_file_changed_fact(
    config_file_path: &Path,
    remote_listen_setting: &RemoteListenSetting,
    router_listen_address: Option<SocketAddr>,
    is_listening: bool,
) -> String {
    let router_address_description = describe_listen_address(router_listen_address);
    let router_fact = if is_listening {
        format!("listens on {router_address_description}")
    } else {
        format!("read {router_address_description} from it when it started")
    };
    format!(
        "{} {}, and the running router {router_fact}",
        config_file_path.display(),
        describe_remote_listen_setting(remote_listen_setting)
    )
}

/// The line that says that `config_file_path`, the `koshi.kdl` the router
/// reads, does not name `remote_listen_address`, where the router listens, and
/// the step that brings them together. `remote_listen_setting` is what the
/// `remote-listen` line of that file says.
///
/// It is the text of [`render_file_changed_fact`], then one of these steps:
///
/// - An address: `Run `koshi invite` to listen on that address`.
/// - No `remote-listen` line: `Add `remote-listen "<remote_listen_address>"`
///   to that file to open the port each time koshi starts, or run `koshi
///   restart-servers` to close it`.
/// - A setting that is not valid: `Run `koshi invite` once that is fixed`.
fn render_file_changed_note(
    config_file_path: &Path,
    remote_listen_setting: &RemoteListenSetting,
    remote_listen_address: SocketAddr,
) -> String {
    let change_step = match remote_listen_setting {
        RemoteListenSetting::Address(_) => {
            "Run `koshi invite` to listen on that address".to_string()
        }
        RemoteListenSetting::Unset => format!(
            "Add `remote-listen \"{remote_listen_address}\"` to that file to open the port each \
             time koshi starts, or run `koshi restart-servers` to close it"
        ),
        RemoteListenSetting::Invalid { .. } => "Run `koshi invite` once that is fixed".to_string(),
    };
    format!(
        "{}. {change_step}.\n",
        render_file_changed_fact(
            config_file_path,
            remote_listen_setting,
            Some(remote_listen_address),
            true
        )
    )
}

/// Render a `koshi invite --revoke` answer: one line per grant that stopped working,
/// or the one line saying the identity held none.
#[must_use]
pub fn render_revoked_grants(scopes: &[TokenScope]) -> String {
    if scopes.is_empty() {
        return "this identity holds no grant.\n".to_string();
    }
    let mut rendered_output = String::new();
    for scope in scopes {
        rendered_output.push_str(&format!(
            "the grant on {} stopped working.\n",
            format_scope_cell(scope)
        ));
    }
    rendered_output
}

/// Render the warning `koshi invite --revoke --session` asks before it stops
/// anything, when `token_identity` also holds a host-wide grant.
///
/// `session_scope` is the session the revoke narrowed to. Names the wider grant that
/// reaches it, and what stopping both costs: a host-wide grant reaches every
/// session on this machine, so stopping it stops them all.
///
/// Example — `alice` and session `quiet-lake` render:
///
/// ```text
/// alice also holds a host-wide grant, which reaches quiet-lake.
/// stopping the grant on quiet-lake alone leaves alice reaching it through the
/// host-wide one.
/// stopping both leaves alice reaching no session on this machine, not just
/// quiet-lake.
/// ```
#[must_use]
pub fn render_revoke_host_wide_warning(token_identity: &str, session_scope: &TokenScope) -> String {
    let session_name = format_scope_cell(session_scope);
    format!(
        "{token_identity} also holds a host-wide grant, which reaches {session_name}.\n\
         stopping the grant on {session_name} alone leaves {token_identity} reaching it through the \
         host-wide one.\n\
         stopping both leaves {token_identity} reaching no session on this machine, not just \
         {session_name}.\n"
    )
}

/// Render a `koshi invite --list` answer.
#[must_use]
pub fn render_grant_list(token_entries: &[TokenEntry], output_format: OutputFormat) -> String {
    let grant_rows: Vec<GrantRow> = token_entries.iter().map(build_grant_row).collect();
    match output_format {
        OutputFormat::Json => render_json(&grant_rows),
        OutputFormat::Table => render_table(
            GRANT_HEADERS,
            grant_rows.iter().map(render_grant_row_cells).collect(),
        ),
    }
}

/// One grant as both formats of `koshi invite --list` print it.
#[derive(Serialize)]
struct GrantRow {
    /// Who the grant was handed to.
    identity: String,
    /// How far the grant reaches, as [`format_scope_cell`] names it.
    scope: String,
    /// When the grant was made, as [`format_utc_timestamp`] writes it.
    issued_at: String,
    /// When the grant stops working on its own, or `None` when it never does.
    expires_at: Option<String>,
    /// When a presented secret last reached a session through the grant, or
    /// `None` when none ever has.
    last_used_at: Option<String>,
    /// When an operator stopped the grant, or `None` while it still stands.
    revoked_at: Option<String>,
}

/// One [`TokenEntry`] as both formats print it, every time written by
/// [`format_utc_timestamp`].
fn build_grant_row(token_entry: &TokenEntry) -> GrantRow {
    GrantRow {
        identity: token_entry.identity.clone(),
        scope: format_scope_cell(&token_entry.scope),
        issued_at: format_utc_timestamp(token_entry.issued_at),
        expires_at: token_entry.expires_at.map(format_utc_timestamp),
        last_used_at: token_entry.last_used_at.map(format_utc_timestamp),
        revoked_at: token_entry.revoked_at.map(format_utc_timestamp),
    }
}

/// Column headers for [`GrantRow`] listings, matching [`render_grant_row_cells`].
const GRANT_HEADERS: &[&str] = &[
    "identity",
    "scope",
    "issued",
    "expires",
    "last_used",
    "revoked",
];

/// One [`GrantRow`] as table cells, in [`GRANT_HEADERS`] order.
fn render_grant_row_cells(grant_row: &GrantRow) -> Vec<String> {
    vec![
        sanitize_reported_text(&grant_row.identity),
        grant_row.scope.clone(),
        grant_row.issued_at.clone(),
        format_optional_cell(grant_row.expires_at.as_ref()),
        format_optional_cell(grant_row.last_used_at.as_ref()),
        format_optional_cell(grant_row.revoked_at.as_ref()),
    ]
}

/// A scope as a cell: `host` for every session on this machine, else the id
/// of the one session it reaches.
fn format_scope_cell(scope: &TokenScope) -> String {
    match scope {
        TokenScope::HostWide => "host".to_string(),
        TokenScope::Session(session_id) => session_id.to_string(),
    }
}
