//! Renderers for the `share` answers: the grant block printed once after a
//! token is handed out, the block naming what a fresh grant or a `share open`
//! can reach, the lines naming each grant a revoke stopped, the warning a
//! `share revoke --session` asks before it stops anything, and the listing of
//! every grant this machine has made.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use super::*;
use koshi_core::client::sanitize_client_label;
use koshi_core::text::sanitize_reported_text;
use koshi_host::host_addresses::HostAddress;
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_tokens::{TokenEntry, TokenScope};
use koshi_ipc::router::{RemoteListenSetting, DEFAULT_REMOTE_LISTEN_PORT};
use koshi_ipc::tls::format_certificate_fingerprint;

/// What this machine's remote access leaves a fresh grant able to do, which
/// decides the block a `share grant` and a `share open` close with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteReady {
    /// The `koshi.kdl` the router reads names no listen address, no port is
    /// open, and there is no terminal to ask in.
    NoTerminal {
        /// The `koshi.kdl` the router reads, or `None` when it reads none.
        router_config_file_path: Option<PathBuf>,
    },
    /// The router and this koshi read two `koshi.kdl` files, and the
    /// `remote-listen` line of this koshi's file does not say what the router's
    /// file says. Nothing opened, and nothing moved.
    ConfigFilesDisagree {
        /// The `koshi.kdl` the router reads, or `None` when it reads none.
        router_config_file_path: Option<PathBuf>,
        /// What the `remote-listen` line of that file says.
        router_setting: RemoteListenSetting,
        /// The `koshi.kdl` this koshi reads.
        config_file_path: PathBuf,
        /// What the `remote-listen` line of `config_file_path` says. Never
        /// [`RemoteListenSetting::Unset`].
        configured_setting: RemoteListenSetting,
        /// How to connect to the port that is still open, or `None` when none
        /// is.
        connect_target: Option<ConnectTarget>,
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
        /// What the block says about the port and `koshi.kdl`, one line each,
        /// in this order.
        remote_listen_notes: Vec<RemoteListenNote>,
    },
}

/// An open remote port, and what the commands that connect to it name.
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
    /// gives it, or `None` when the OS cannot say. Each connect command
    /// offers it as `--save-as` when it starts with an ASCII letter or
    /// digit, holds only ASCII letters, digits, `.`, `-` and `_`, has no
    /// dot-separated part that reads `localhost` in any case, and passes
    /// [`validate_saved_server_name`](koshi_link::remote_client::validate_saved_server_name).
    /// Example — `desk` gives `--save-as desk`; `localhost.localdomain`,
    /// `-desk`, `my desk` and `desk$(id)` give no `--save-as`.
    pub host_name: Option<String>,
    /// The fingerprint of the certificate the remote listener presents,
    /// as 64 lowercase hex characters. The connect commands print it as
    /// `sha256:` followed by those characters.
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
    /// A `koshi.kdl` does not name the open address.
    ConfigMismatched(ConfigMismatch),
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
    /// The running router and this koshi read two `koshi.kdl` files that
    /// disagree, as
    /// [`CommandConfigFile::has_router_file_disagreement`](koshi_ipc::router::CommandConfigFile::has_router_file_disagreement)
    /// states.
    FilesDisagree {
        /// The `koshi.kdl` the router reads.
        router_config_file_path: PathBuf,
        /// What the `remote-listen` line of that file says now.
        router_setting: RemoteListenSetting,
        /// The `koshi.kdl` this koshi reads.
        config_file_path: PathBuf,
        /// What the `remote-listen` line of `config_file_path` says.
        configured_setting: RemoteListenSetting,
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

/// Render the secret a `share grant` minted: the block printed once, holding
/// the secret itself, then the line naming what the people attached to a
/// session the grant reaches see a client of this grant called.
///
/// Carries no connect instructions; those are [`render_remote_ready`].
///
/// `has_replaced_grant` opens the block with the line naming the grant that stopped
/// working.
///
/// The name is [`sanitize_client_label`] of `token_identity`: `bob` gives
/// `Everyone attached to a session this grant reaches sees the name bob.`, and
/// `"Bob\tSmith"` gives `... sees the name Bob Smith.`. An identity that leaves
/// no shown character, such as `"   "` or `"\u{200B}"`, gives `Everyone attached to a session this grant
/// reaches sees a generated name.`
#[must_use]
pub fn render_share_grant(
    connection_token: &ConnectionToken,
    token_identity: &str,
    scope: &TokenScope,
    has_replaced_grant: bool,
) -> String {
    let mut rendered_output = String::new();
    if has_replaced_grant {
        rendered_output.push_str(&format!(
            "the token {token_identity} already held on {} stopped working.\n",
            format_scope_cell(scope)
        ));
    }
    rendered_output.push_str("anyone holding this token can run anything you can.\n");
    rendered_output.push_str(connection_token.expose_secret());
    rendered_output.push('\n');
    let client_label = sanitize_client_label(token_identity);
    if client_label.is_empty() {
        rendered_output
            .push_str("Everyone attached to a session this grant reaches sees a generated name.\n");
    } else {
        rendered_output.push_str(&format!(
            "Everyone attached to a session this grant reaches sees the name {client_label}.\n"
        ));
    }
    rendered_output
}

/// The sentence a grant's block ends with while the port is not open.
const TOKEN_WAITS_FOR_PORT_SENTENCE: &str =
    " This token cannot be used to connect until the port opens.";

/// What a grant prints in place of the block of [`render_remote_ready`] when the
/// router gave no answer that says whether the port is open. The reason is on
/// standard error.
pub const UNKNOWN_REMOTE_ACCESS_TEXT: &str =
    "this machine's remote access could not be read, so whether this token can connect is \
     unknown; check the reason printed above, then run `koshi share open`, which prints how to \
     connect.\n";

/// Render what a fresh grant, or a `share open`, can reach: the block that
/// follows the secret, once this machine's remote access has answered for
/// itself.
///
/// `token_identity` names the grant the block follows, or is `None` for the
/// block `koshi share open` prints. One block per [`RemoteReady`] case.
/// [`RemoteReady::On`] renders what `render_connect_commands` gives, then one
/// line per note. The secret never appears in it.
///
/// [`RemoteReady::Blocked`] and [`RemoteReady::ConfigFilesDisagree`] with a port
/// still open name that port and render its connect commands below the reason.
///
/// Example: [`RemoteReady::Blocked`] with remote access off, no port open, and
/// the refusal `the remote listener could not open 192.0.2.20:7654: Address
/// already in use`, after a grant to `alice`, renders `remote access stays off,
/// and the port did not open: the remote listener could not open
/// 192.0.2.20:7654: Address already in use. Run `koshi share open` once that is
/// fixed. This token cannot be used to connect until the port opens.`
#[must_use]
pub fn render_remote_ready(token_identity: Option<&str>, remote_ready: &RemoteReady) -> String {
    let token_sentence = match token_identity {
        Some(_) => TOKEN_WAITS_FOR_PORT_SENTENCE,
        None => "",
    };
    match remote_ready {
        RemoteReady::NoTerminal {
            router_config_file_path,
        } => {
            let config_file_description = match router_config_file_path {
                Some(router_config_file_path) => router_config_file_path.display().to_string(),
                None => "koshi.kdl".to_string(),
            };
            format!(
                "koshi.kdl names no remote listen address, and there is no terminal to ask in. Add \
                 `remote-listen \"0.0.0.0:{DEFAULT_REMOTE_LISTEN_PORT}\"` to \
                 {config_file_description}, then run `koshi share open`.{token_sentence}\n"
            )
        }
        RemoteReady::ConfigFilesDisagree {
            router_config_file_path,
            router_setting,
            config_file_path,
            configured_setting,
            connect_target,
        } => {
            let config_files_fact = format!(
                "The running router reads {}; this koshi reads {}",
                describe_config_file(router_config_file_path.as_deref(), router_setting),
                describe_config_file(Some(config_file_path), configured_setting)
            );
            let config_files_step = match router_config_file_path {
                Some(router_config_file_path) => format!(
                    "To make the two files agree, {}, then run `koshi share open`.",
                    describe_agreement_step(
                        router_config_file_path,
                        config_file_path,
                        configured_setting
                    )
                ),
                None => "End the koshi router process, then run `koshi share open`. Every session \
                         keeps running, and the router that starts reads that file."
                    .to_string(),
            };
            match connect_target {
                Some(connect_target) => format!(
                    "the port did not move. {config_files_fact}. {config_files_step}\nthe port is \
                     still open on {}.\n{}",
                    connect_target.remote_listen_address,
                    render_connect_commands(token_identity, connect_target)
                ),
                None => format!(
                    "the port stays closed. {config_files_fact}. \
                     {config_files_step}{token_sentence}\n"
                ),
            }
        }
        RemoteReady::Off => {
            format!("the port stays closed. Run `koshi share open` to open it.{token_sentence}\n")
        }
        RemoteReady::Blocked {
            is_remote_access_enabled,
            open_refusal,
            connect_target,
        } => {
            let open_refusal = sanitize_reported_text(open_refusal);
            let remote_access_state = if *is_remote_access_enabled {
                "remote access is on"
            } else {
                "remote access stays off"
            };
            match connect_target {
                Some(connect_target) => format!(
                    "{remote_access_state}, and the port did not move: {open_refusal}. Run `koshi \
                     share open` once that is fixed.\nthe port is still open on {}.\n{}",
                    connect_target.remote_listen_address,
                    render_connect_commands(token_identity, connect_target)
                ),
                None => format!(
                    "{remote_access_state}, and the port did not open: {open_refusal}. Run `koshi \
                     share open` once that is fixed.{token_sentence}\n"
                ),
            }
        }
        RemoteReady::On {
            connect_target,
            remote_listen_notes,
        } => {
            let mut rendered_output = render_connect_commands(token_identity, connect_target);
            for remote_listen_note in remote_listen_notes {
                rendered_output.push_str(&render_remote_listen_note(
                    remote_listen_note,
                    connect_target.remote_listen_address,
                ));
            }
            rendered_output
        }
    }
}

/// The line `remote_listen_note` prints below the connect commands of a port
/// open on `remote_listen_address`.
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
        RemoteListenNote::ConfigMismatched(config_mismatch) => {
            render_config_mismatch_note(config_mismatch, remote_listen_address)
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

/// `<path>, which <setting>` for a `koshi.kdl` this koshi reads, with the
/// words of [`describe_remote_listen_setting`], or `no koshi.kdl` when
/// `config_file_path` is `None`.
fn describe_config_file(
    config_file_path: Option<&Path>,
    remote_listen_setting: &RemoteListenSetting,
) -> String {
    match config_file_path {
        Some(config_file_path) => format!(
            "{}, which {}",
            config_file_path.display(),
            describe_remote_listen_setting(remote_listen_setting)
        ),
        None => "no koshi.kdl".to_string(),
    }
}

/// The step that makes two `koshi.kdl` files agree, with no capital and no
/// closing period. `router_config_file_path` is the file the router reads, and
/// `configured_setting` is what the `remote-listen` line of
/// `config_file_path`, the file this koshi reads, says.
///
/// - An address: `write `remote-listen "<address>"` in <router path>, or delete
///   the `remote-listen` line from <path>`.
/// - A setting that is not valid: `fix <path>`.
pub(crate) fn describe_agreement_step(
    router_config_file_path: &Path,
    config_file_path: &Path,
    configured_setting: &RemoteListenSetting,
) -> String {
    match configured_setting {
        RemoteListenSetting::Address(named_address) => format!(
            "write `remote-listen \"{named_address}\"` in {}, or delete the `remote-listen` line \
             from {}",
            router_config_file_path.display(),
            config_file_path.display()
        ),
        RemoteListenSetting::Unset | RemoteListenSetting::Invalid { .. } => {
            format!("fix {}", config_file_path.display())
        }
    }
}

/// The facts behind `config_mismatch`, with no step and no closing period.
/// `router_listen_address` is the address the running router listens on while
/// `is_listening` holds, and else the one it read when it started.
///
/// - [`ConfigMismatch::FileChanged`]: `<path> <setting>, and the running
///   router listens on <address>`, or `and the running router read
///   <router address> from it when it started` while nothing listens.
/// - [`ConfigMismatch::FilesDisagree`]: `the running router reads <router
///   path>, which <setting>, and listens on <address>`, or `and read <router
///   address> when it started` while nothing listens, then `; this koshi reads
///   <path>, which <setting>`.
/// - [`ConfigMismatch::UnnamedRouterFile`]: the same, with `does not name the
///   koshi.kdl it reads` in place of `reads <router path>, which <setting>`.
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
    let router_address_description = describe_listen_address(router_listen_address);
    let router_address_fact = if is_listening {
        format!("listens on {router_address_description}")
    } else {
        format!("read {router_address_description} when it started")
    };
    match config_mismatch {
        ConfigMismatch::FileChanged {
            config_file_path,
            remote_listen_setting,
        } => {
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
        ConfigMismatch::FilesDisagree {
            router_config_file_path,
            router_setting,
            config_file_path,
            configured_setting,
        } => format!(
            "the running router reads {}, and {router_address_fact}; this koshi reads {}",
            describe_config_file(Some(router_config_file_path), router_setting),
            describe_config_file(Some(config_file_path), configured_setting)
        ),
        ConfigMismatch::UnnamedRouterFile {
            config_file_path,
            remote_listen_setting,
        } => format!(
            "the running router does not name the koshi.kdl it reads, and {router_address_fact}; \
             this koshi reads {}",
            describe_config_file(config_file_path.as_deref(), remote_listen_setting)
        ),
    }
}

/// The line that says why the router, which listens on
/// `remote_listen_address`, and `koshi.kdl` do not agree, and the step that
/// brings them together. It is the text of [`render_config_mismatch_fact`],
/// then one of these steps:
///
/// - [`ConfigMismatch::FileChanged`] with an address: `Run `koshi share open`
///   to listen on that address`.
/// - [`ConfigMismatch::FileChanged`] with no `remote-listen` line: `Add
///   `remote-listen "<remote_listen_address>"` to that file to open the port
///   each time koshi starts, or run `koshi restart-servers` to close it`.
/// - [`ConfigMismatch::FileChanged`] with a setting that is not valid: `Run
///   `koshi share open` once that is fixed`.
/// - [`ConfigMismatch::FilesDisagree`]: `To make the two files agree, <step>,
///   then run `koshi share open``, with the step of
///   [`describe_agreement_step`].
///
/// [`ConfigMismatch::UnnamedRouterFile`] gives `the port is open
/// until the router ends, because the router names no koshi.kdl that it reads.`
/// alone.
fn render_config_mismatch_note(
    config_mismatch: &ConfigMismatch,
    remote_listen_address: SocketAddr,
) -> String {
    let mismatch_step = match config_mismatch {
        ConfigMismatch::FileChanged {
            remote_listen_setting,
            ..
        } => match remote_listen_setting {
            RemoteListenSetting::Address(_) => {
                "Run `koshi share open` to listen on that address".to_string()
            }
            RemoteListenSetting::Unset => format!(
                "Add `remote-listen \"{remote_listen_address}\"` to that file to open the port each \
                 time koshi starts, or run `koshi restart-servers` to close it"
            ),
            RemoteListenSetting::Invalid { .. } => {
                "Run `koshi share open` once that is fixed".to_string()
            }
        },
        ConfigMismatch::FilesDisagree {
            router_config_file_path,
            config_file_path,
            configured_setting,
            ..
        } => format!(
            "To make the two files agree, {}, then run `koshi share open`",
            describe_agreement_step(
                router_config_file_path,
                config_file_path,
                configured_setting
            )
        ),
        ConfigMismatch::UnnamedRouterFile { .. } => {
            return "the port is open until the router ends, because the router names no koshi.kdl \
                    that it reads.\n"
                .to_string()
        }
    };
    format!(
        "{}. {mismatch_step}.\n",
        render_config_mismatch_fact(config_mismatch, Some(remote_listen_address), true)
    )
}

/// The line naming where the secret goes after a grant, written after the
/// connect commands of every block that names one.
const REMOTE_SECRET_LINE: &str =
    "set KOSHI_REMOTE_SECRET to the secret above, or paste it when asked.\n";

/// The line naming where the secret goes after a `share open`, written after
/// the connect commands of every block that names one.
const GRANTED_SECRET_LINE: &str =
    "set KOSHI_REMOTE_SECRET to the secret `koshi share grant` printed, or paste it when asked.\n";

/// Render the commands that connect to `connect_target`. Each command carries
/// `--certificate-fingerprint sha256:{certificate_fingerprint}`, and
/// `--save-as {host_name}` when [`ConnectTarget`] states that it offers
/// `host_name`.
/// A `token_identity` of `None`, for `koshi share open`, makes the secret line
/// name the secret `koshi share grant` printed in place of the secret above.
/// An IPv4-mapped IPv6 address,
/// such as `[::ffff:192.0.2.20]`, is read as its IPv4 form, `192.0.2.20`, and
/// a command names that form.
///
/// - `0.0.0.0` or `[::]`: one command per entry of `host_addresses`, each
///   ending in `# <interface name>`. No entry gives one command with
///   `<this machine's address>` in place of the address.
/// - A loopback address, such as `127.0.0.1:7654`: one command with it,
///   under `connect from this machine:`, and a line saying that no other
///   machine can connect to it and naming `0.0.0.0:<port>` as a
///   `remote-listen` value that lets another machine connect after `koshi
///   share open`.
/// - Any other address, such as `192.0.2.20:7654`: one command with it, and
///   a line saying this machine accepts connections on that address only.
///
/// Example: `0.0.0.0:7654`, `192.0.2.20` on `en0`, the host name `desk`, and
/// the fingerprint `9c1e` give one line: two spaces, this command, three
/// spaces, and `# en0`:
///
/// `koshi attach --remote 192.0.2.20:7654 --certificate-fingerprint sha256:9c1e --save-as desk [SESSION]`
fn render_connect_commands(token_identity: Option<&str>, connect_target: &ConnectTarget) -> String {
    let ConnectTarget {
        remote_listen_address,
        host_addresses,
        host_name,
        certificate_fingerprint,
    } = connect_target;
    let secret_line = match token_identity {
        Some(_) => REMOTE_SECRET_LINE,
        None => GRANTED_SECRET_LINE,
    };
    let connect_options = format!(
        " --certificate-fingerprint {}{}",
        format_certificate_fingerprint(certificate_fingerprint),
        build_save_as_option(host_name.as_deref())
    );
    let listen_ip_address = remote_listen_address.ip().to_canonical();
    let listen_port = remote_listen_address.port();
    if !listen_ip_address.is_unspecified() {
        let connect_command = format!(
            "  koshi attach --remote {}{connect_options} [SESSION]\n",
            SocketAddr::new(listen_ip_address, listen_port)
        );
        if listen_ip_address.is_loopback() {
            return format!(
                "connect from this machine:\n\
                 {connect_command}\
                 {secret_line}\
                 the router listens on {remote_listen_address}, a loopback address, so no other \
                 machine can connect to it. To let another machine connect, set remote-listen in \
                 koshi.kdl to an address of this machine, such as 0.0.0.0:{listen_port}, then run \
                 `koshi share open`.\n"
            );
        }
        return format!(
            "connect from another machine:\n\
             {connect_command}\
             {secret_line}\
             this machine accepts connections on {listen_ip_address} only; the other machine \
             must connect to that address.\n"
        );
    }
    if host_addresses.is_empty() {
        return format!(
            "this machine has no network address right now. Connect from another machine with:\n  \
             koshi attach --remote <this machine's address>:{listen_port}{connect_options} [SESSION]\n\
             {secret_line}"
        );
    }
    let mut rendered_output =
        "connect from another machine, at the address of this one it can reach:\n".to_string();
    for host_address in host_addresses {
        let connect_address = SocketAddr::new(host_address.ip_address, listen_port);
        rendered_output.push_str(&format!(
            "  koshi attach --remote {connect_address}{connect_options} [SESSION]   # {}\n",
            sanitize_reported_text(&host_address.interface_name)
        ));
    }
    rendered_output.push_str(secret_line);
    rendered_output
}

/// The ` --save-as <host_name>` the connect command carries, or an empty
/// string when `host_name` is `None` or is not offered, as
/// [`ConnectTarget`] states for its `host_name`.
fn build_save_as_option(host_name: Option<&str>) -> String {
    let Some(host_name) = host_name else {
        return String::new();
    };
    let is_first_character_alphanumeric =
        host_name.starts_with(|first_character: char| first_character.is_ascii_alphanumeric());
    let has_only_host_name_characters = host_name.chars().all(|host_name_character| {
        host_name_character.is_ascii_alphanumeric()
            || matches!(host_name_character, '.' | '-' | '_')
    });
    let has_localhost_part = host_name
        .split('.')
        .any(|host_name_part| host_name_part.eq_ignore_ascii_case("localhost"));
    if !is_first_character_alphanumeric
        || !has_only_host_name_characters
        || has_localhost_part
        || koshi_link::remote_client::validate_saved_server_name(host_name).is_err()
    {
        return String::new();
    }
    format!(" --save-as {host_name}")
}

/// Render a `share revoke` answer: one line per grant that stopped working,
/// or the one line saying the identity held none.
#[must_use]
pub fn render_share_revoke(scopes: &[TokenScope]) -> String {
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

/// Render the warning a `share revoke --session` asks before it stops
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

/// Render a `share list` answer.
#[must_use]
pub fn render_share_list(token_entries: &[TokenEntry], output_format: OutputFormat) -> String {
    let grant_rows: Vec<GrantRow> = token_entries.iter().map(build_grant_row).collect();
    match output_format {
        OutputFormat::Json => render_json(&grant_rows),
        OutputFormat::Table => render_table(
            SHARE_HEADERS,
            grant_rows.iter().map(render_share_row_cells).collect(),
        ),
    }
}

/// One grant as both formats of `share list` print it.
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

/// Column headers for [`GrantRow`] listings, matching [`render_share_row_cells`].
const SHARE_HEADERS: &[&str] = &[
    "identity",
    "scope",
    "issued",
    "expires",
    "last_used",
    "revoked",
];

/// One [`GrantRow`] as table cells, in [`SHARE_HEADERS`] order.
fn render_share_row_cells(grant_row: &GrantRow) -> Vec<String> {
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
