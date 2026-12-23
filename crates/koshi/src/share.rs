//! The `koshi share` commands: hand one identity a remote access token, stop
//! the tokens an identity holds, and list the grants this machine has made.
//!
//! Every verb reaches the router over the control plane, and the router is the
//! only writer of the token store. A `--session` flag names the one session a
//! grant reaches. The session is resolved here, through the same targeting the
//! discovery queries use: a name that matches no running session, or two of
//! them, is refused before the router is asked anything.
//!
//! A grant and `koshi share open` then make this machine reachable, in one
//! step they share. The router reads `koshi.kdl`, opens the port on the address
//! that file names, or moves an open port there, and its open connections stay.
//! With no address named and no port open, the step asks one question. On a yes
//! the router opens the port and saves the address in its `koshi.kdl`.
//!
//! The token of a grant is minted before that step: a grant that fails opens
//! no port. A granted token stands from the moment it is minted. Its secret is
//! printed once, whatever the step does, and nothing prints it again.
//!
//! `koshi share open` mints no token, and prints the connect commands a grant
//! prints. On a port that is already open on the named address it opens
//! nothing and prints the same commands, fingerprint included.
//!
//! A verb run outside every pane is never refused, the revoke that cuts a live
//! connection included. A verb run in a pane is refused while any client is
//! attached to that pane's session from another machine.
//!
//! A revoke naming one session, for an identity that also holds a host-wide
//! grant, asks before it stops anything: a yes stops both grants, a no stops
//! neither.

use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use koshi_core::client::ClientOrigin;
use koshi_core::discovery::{ClientDiscovery, SessionOverview};
use koshi_core::event::RejectReason;
use koshi_core::ids::SessionId;
use koshi_core::text::sanitize_reported_text;
use koshi_host::host_addresses::{self, HostAddress};
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_tokens::TokenScope;
use koshi_ipc::router::{
    is_open_where_named, CallerConfigFile, RemoteAddressSave, RemoteListenSetting, RemotePort,
    RouterConfigFile, RouterRequestKind, RouterResult, DEFAULT_REMOTE_LISTEN_PORT,
};
use koshi_ipc::wire::WireName;

use crate::cli::{Expiry, SessionReference, ShareCommand};
use crate::output::{ConfigMismatch, ConnectTarget, RemoteListenNote, RemoteReady};
use crate::{output, prompt, targeting};
use koshi_link::config::{load_remote_listen_setting, LoadedAppConfig, APP_CONFIG_FILE_NAME};
use koshi_link::error::CliError;
use koshi_link::in_session::InSessionContext;
use koshi_link::{ipc_client, router_client};
use koshi_pty::working_directory::get_local_hostname;

#[cfg(test)]
mod tests;

/// Whether any client attached to the session is on another machine: a row
/// naming [`ClientOrigin::Remote`].
fn has_client_from_another_machine(client_discoveries: &[ClientDiscovery]) -> bool {
    client_discoveries
        .iter()
        .any(|client_discovery| matches!(client_discovery.origin, ClientOrigin::Remote { .. }))
}

/// Refuse a `share` verb run in a pane of a session that a client on another
/// machine is attached to.
///
/// `in_session_context` is the pane environment the calling CLI inherited.
/// [`run_share_command`] calls this only when it has one; a run outside every
/// pane is never refused. `fetch_session_overview` asks one session to
/// describe itself; the command passes
/// [`discovery::fetch_session_overview`](koshi_link::discovery::fetch_session_overview).
///
/// # Errors
/// [`CliError::CommandRejected`] with [`RejectReason::Unauthorized`] on two
/// conditions: the session lists a client of [`ClientOrigin::Remote`], and
/// `fetch_session_overview` fails, an answer that does not decode included.
/// Nothing is read from or written to the token store.
fn refuse_while_watched_from_another_machine(
    in_session_context: &InSessionContext,
    fetch_session_overview: impl FnOnce(SessionId) -> Result<SessionOverview, CliError>,
) -> Result<(), CliError> {
    let session_overview = fetch_session_overview(in_session_context.session_id)
        .map_err(|overview_error| CliError::CommandRejected {
        reason: RejectReason::Unauthorized,
        help: Some(format!(
            "this session could not say who is attached to it, so whether anyone sees this \
             pane from another machine is unknown: {overview_error}. Run `koshi share` from a terminal \
             outside koshi."
        )),
    })?;
    if !has_client_from_another_machine(&session_overview.clients) {
        return Ok(());
    }
    Err(CliError::CommandRejected {
        reason: RejectReason::Unauthorized,
        help: Some(
            "someone is attached to this session from another machine, and they see this \
             pane. Run `koshi share` from a terminal outside koshi."
                .to_string(),
        ),
    })
}

/// Run one `share` verb: resolve the scope it names, ask the router, and
/// print the rendered answer.
///
/// A grant with no `--session` reaches every session on this machine; a
/// revoke or a listing with no `--session` covers every scope. A router that
/// refuses the request is [`CliError::Runtime`] carrying the router's own
/// message. `config_directory` holds the `koshi.kdl` this koshi reads, and
/// `loaded_app_config` is that file as the start of this koshi read it. A grant
/// and an open hand both to `resolve_remote_access_ready`. `None` names no file.
///
/// An open that leaves the port shut prints nothing on standard output and is
/// [`CliError::Runtime`] carrying the block [`output::render_remote_ready`]
/// gives, without its last newline.
pub fn run_share_command(
    command: &ShareCommand,
    in_session_context: Option<&InSessionContext>,
    config_directory: Option<&Path>,
    loaded_app_config: &LoadedAppConfig,
) -> Result<(), CliError> {
    let runtime_directory = ipc_client::resolve_runtime_directory()?;
    let config_file_path: Option<PathBuf> =
        config_directory.map(|config_directory| config_directory.join(APP_CONFIG_FILE_NAME));
    if let Some(in_session_context) = in_session_context {
        // The pane's own session advertises in this user's runtime directory.
        refuse_while_watched_from_another_machine(in_session_context, |session_id| {
            koshi_link::discovery::fetch_session_overview(
                &runtime_directory,
                None,
                session_id,
                None,
                None,
            )
        })?;
    }
    let open_remote_access = || {
        resolve_remote_access_ready(
            config_file_path.as_deref(),
            loaded_app_config.get_remote_listen_setting(),
            get_local_hostname(),
            prompt::read_default_yes_answer,
            |router_request_kind| {
                router_client::submit_router_request(&runtime_directory, router_request_kind)
            },
        )
    };
    match command {
        ShareCommand::Grant {
            identity,
            session_reference,
            token_expiry,
        } => {
            let token_scope = resolve_token_scope(&runtime_directory, session_reference.as_ref())?
                .unwrap_or(TokenScope::HostWide);
            let expiration_duration = match token_expiry {
                Expiry::After(expiration_duration) => Some(*expiration_duration),
                Expiry::Never => None,
            };
            let router_request_kind = RouterRequestKind::GrantToken {
                identity: identity.clone(),
                scope: token_scope.clone(),
                expires_in: expiration_duration,
            };
            match router_client::submit_router_request(&runtime_directory, router_request_kind)? {
                RouterResult::Granted {
                    connection_token,
                    has_replaced_active_grant,
                } => {
                    let mut output_writer = io::stdout();
                    write_share_grant(
                        &mut output_writer,
                        &connection_token,
                        identity,
                        &token_scope,
                        has_replaced_active_grant,
                        || resolve_remote_ready_or_unknown(open_remote_access()),
                    )
                    .map_err(|write_error| CliError::Runtime {
                        detail: format!("the grant could not be printed: {write_error}"),
                    })
                }
                unexpected_router_result => Err(build_router_refusal(&unexpected_router_result)),
            }
        }
        ShareCommand::Open => {
            let remote_ready = open_remote_access()?;
            let rendered_remote_ready = output::render_remote_ready(None, &remote_ready);
            match remote_ready {
                RemoteReady::On { .. } => {
                    print!("{rendered_remote_ready}");
                    Ok(())
                }
                RemoteReady::NoTerminal { .. }
                | RemoteReady::Off
                | RemoteReady::Unknown
                | RemoteReady::Blocked { .. } => Err(CliError::Runtime {
                    detail: rendered_remote_ready.trim_end().to_string(),
                }),
            }
        }
        ShareCommand::Revoke {
            identity,
            session_reference,
        } => {
            let token_scope = resolve_token_scope(&runtime_directory, session_reference.as_ref())?;
            revoke_share_grants(
                identity,
                token_scope.as_ref(),
                prompt::read_yes_answer,
                |router_request_kind| {
                    router_client::submit_router_request(&runtime_directory, router_request_kind)
                },
            )
        }
        ShareCommand::List {
            session_reference,
            output_format,
        } => {
            let token_scope = resolve_token_scope(&runtime_directory, session_reference.as_ref())?;
            match router_client::submit_router_request(
                &runtime_directory,
                RouterRequestKind::ListTokens { scope: token_scope },
            )? {
                RouterResult::Tokens(token_entries) => {
                    print!(
                        "{}",
                        output::render_share_list(&token_entries, *output_format)
                    );
                    Ok(())
                }
                unexpected_router_result => Err(build_router_refusal(&unexpected_router_result)),
            }
        }
    }
}

/// Stop the grants `identity` holds, narrowed to one session when `token_scope`
/// names one, and print what stopped.
///
/// A revoke naming no session stops every grant the identity holds.
///
/// A revoke naming one session first asks the router for `identity`'s grants.
/// When a host-wide grant still stands, this names it and asks whether to stop
/// both. A yes stops the session grant and then the host-wide one, in two
/// requests. A no stops neither and prints `nothing was revoked.`; the grants
/// are left exactly as they were.
///
/// Grants on other sessions are never touched: each request names one scope.
///
/// `confirm_revoke` is asked once, with the warning and the question to print;
/// `prompt::read_yes_answer` is what the command passes, which prints both on
/// standard error. `request_router` carries one control-plane request to the router
/// and hands back its answer; the command passes
/// [`router_client::submit_router_request`].
///
/// # Errors
/// Whatever the router reports for the listing, and for the first revoke. A
/// refusal of the second revoke prints what the first one stopped, then reports
/// that the host-wide grant is still standing and names the command that stops
/// it.
fn revoke_share_grants(
    identity: &str,
    token_scope: Option<&TokenScope>,
    confirm_revoke: impl FnOnce(&str) -> bool,
    mut request_router: impl FnMut(RouterRequestKind) -> Result<RouterResult, CliError>,
) -> Result<(), CliError> {
    let Some(session_scope @ TokenScope::Session(_)) = token_scope else {
        print!(
            "{}",
            output::render_share_revoke(&revoke_token_scope(
                &mut request_router,
                identity,
                token_scope,
            )?)
        );
        return Ok(());
    };
    if !has_active_host_wide_grant(&mut request_router, identity)? {
        print!(
            "{}",
            output::render_share_revoke(&revoke_token_scope(
                &mut request_router,
                identity,
                Some(session_scope),
            )?)
        );
        return Ok(());
    }

    if !confirm_revoke(&format!(
        "{}stop both the grant on that session and {identity}'s host-wide grant? [y/N] ",
        output::render_revoke_host_wide_warning(identity, session_scope)
    )) {
        println!("nothing was revoked.");
        return Ok(());
    }
    let revoked_session_scopes =
        revoke_token_scope(&mut request_router, identity, Some(session_scope))?;
    match revoke_token_scope(&mut request_router, identity, Some(&TokenScope::HostWide)) {
        Ok(revoked_host_wide_scopes) => {
            let revoked_scopes: Vec<TokenScope> = revoked_session_scopes
                .into_iter()
                .chain(revoked_host_wide_scopes)
                .collect();
            print!("{}", output::render_share_revoke(&revoked_scopes));
            Ok(())
        }
        Err(host_wide_revoke_error) => {
            print!("{}", output::render_share_revoke(&revoked_session_scopes));
            Err(CliError::Runtime {
                detail: format!(
                    "{identity}'s host-wide grant is still standing, and still reaches that \
                     session: {host_wide_revoke_error}\n  run `koshi share revoke {identity}` to stop it"
                ),
            })
        }
    }
}

/// Ask the router to stop `identity`'s grants, narrowed to `token_scope` when it
/// names one, and hand back the scope of each grant that stopped.
///
/// # Errors
/// Whatever the router answers other than [`RouterResult::Revoked`].
fn revoke_token_scope(
    request_router: &mut impl FnMut(RouterRequestKind) -> Result<RouterResult, CliError>,
    identity: &str,
    token_scope: Option<&TokenScope>,
) -> Result<Vec<TokenScope>, CliError> {
    let router_request_kind = RouterRequestKind::RevokeToken {
        identity: identity.to_string(),
        scope: token_scope.cloned(),
    };
    match request_router(router_request_kind)? {
        RouterResult::Revoked(revoked_scopes) => Ok(revoked_scopes),
        unexpected_router_result => Err(build_router_refusal(&unexpected_router_result)),
    }
}

/// Whether `identity` holds a host-wide grant that still stands right now.
///
/// # Errors
/// Whatever the router answers other than [`RouterResult::Tokens`].
fn has_active_host_wide_grant(
    request_router: &mut impl FnMut(RouterRequestKind) -> Result<RouterResult, CliError>,
    identity: &str,
) -> Result<bool, CliError> {
    let active_token_entries = match request_router(RouterRequestKind::ListTokens { scope: None })?
    {
        RouterResult::Tokens(token_entries) => token_entries,
        unexpected_router_result => return Err(build_router_refusal(&unexpected_router_result)),
    };
    let current_time = SystemTime::now();
    Ok(active_token_entries.iter().any(|token_entry| {
        token_entry.identity == identity
            && token_entry.scope == TokenScope::HostWide
            && token_entry.is_active_at(current_time)
    }))
}

/// Write a share grant to `output_writer`: the secret first, then what it can reach.
///
/// Writes the secret block, flushes `output_writer`, calls `resolve_remote_ready`, then writes what
/// `resolve_remote_ready` returned. It may prompt and may fail; nothing it does happens
/// before the flush.
///
/// # Errors
/// Whatever `output_writer` reports.
fn write_share_grant<Writer: Write>(
    output_writer: &mut Writer,
    connection_token: &ConnectionToken,
    identity: &str,
    token_scope: &TokenScope,
    has_replaced_active_grant: bool,
    resolve_remote_ready: impl FnOnce() -> RemoteReady,
) -> io::Result<()> {
    write!(
        output_writer,
        "{}",
        output::render_share_grant(
            connection_token,
            identity,
            token_scope,
            has_replaced_active_grant,
        )
    )?;
    output_writer.flush()?;
    let remote_ready = resolve_remote_ready();
    write!(
        output_writer,
        "{}",
        output::render_remote_ready(Some(identity), &remote_ready)
    )
}

/// What a grant closes with, given what asking the router produced.
///
/// `Ok` passes the answer through. `Err` writes the error to stderr and returns
/// [`RemoteReady::Unknown`], never [`RemoteReady::Off`].
fn resolve_remote_ready_or_unknown(
    remote_ready_result: Result<RemoteReady, CliError>,
) -> RemoteReady {
    match remote_ready_result {
        Ok(remote_ready) => remote_ready,
        Err(remote_ready_error) => {
            eprintln!("remote access was left as it is: {remote_ready_error}");
            RemoteReady::Unknown
        }
    }
}

/// Make this machine reachable from another machine, and say what a fresh grant
/// can reach.
///
/// Sends [`RouterRequestKind::OpenRemotePortFromConfig`] with
/// `config_file_path`, the `koshi.kdl` this koshi reads, and
/// `configured_setting`, what its `remote-listen` line says. The router decides
/// the address, opens the port and saves the address, as that request states.
///
/// A [`RouterResult::RemotePortQuestion`] asks `confirm_open` once: `Let other
/// machines connect to <host_name> on port 7654? [Y/n]`. A yes sends the
/// request again with the approval, and the router reads its file again. This
/// koshi's file is read again before that when it is another file. A no is
/// [`RemoteReady::Off`]. `None`, no terminal to ask in, is
/// [`RemoteReady::NoTerminal`].
///
/// An open port is [`RemoteReady::On`], and a refusal is
/// [`RemoteReady::Blocked`]. `host_name` is the name this machine goes by, or
/// `None` when the OS cannot say; the question then reads `this machine`.
///
/// `request_router` carries one control-plane request to the router and hands
/// back its answer; the command passes
/// [`router_client::submit_router_request`].
///
/// # Errors
/// Whatever `request_router` reports. [`CliError::Runtime`] when the router
/// refuses the request itself, such as one of another build.
/// [`CliError::IpcUnavailable`] when an answer names a result its request
/// cannot produce.
fn resolve_remote_access_ready(
    config_file_path: Option<&Path>,
    mut configured_setting: RemoteListenSetting,
    host_name: Option<String>,
    confirm_open: impl FnOnce(&str) -> Option<bool>,
    mut request_router: impl FnMut(RouterRequestKind) -> Result<RouterResult, CliError>,
) -> Result<RemoteReady, CliError> {
    let build_open_request = |remote_listen_setting: &RemoteListenSetting,
                              is_default_port_approved| {
        RouterRequestKind::OpenRemotePortFromConfig {
            caller_config_file: config_file_path.map(|config_file_path| CallerConfigFile {
                displayed_path: config_file_path.display().to_string(),
                remote_listen_setting: remote_listen_setting.clone(),
            }),
            is_default_port_approved,
        }
    };
    let mut open_result = request_router(build_open_request(&configured_setting, false))?;
    if let RouterResult::RemotePortQuestion {
        config_file_path: router_config_file_path,
    } = open_result
    {
        let machine_name = match &host_name {
            Some(host_name) => sanitize_reported_text(host_name),
            None => "this machine".to_string(),
        };
        match confirm_open(&format!(
            "Let other machines connect to {machine_name} on port {DEFAULT_REMOTE_LISTEN_PORT}? \
             [Y/n] "
        )) {
            Some(true) => {}
            Some(false) => return Ok(RemoteReady::Off),
            None => {
                return Ok(RemoteReady::NoTerminal {
                    router_config_file_path,
                })
            }
        }
        if let Some(config_file_path) = config_file_path {
            if router_config_file_path.as_deref() != Some(config_file_path) {
                configured_setting = load_remote_listen_setting(config_file_path);
            }
        }
        open_result = request_router(build_open_request(&configured_setting, true))?;
    }

    let build_connect_target = |remote_port: RemotePort| ConnectTarget {
        host_addresses: list_host_addresses_for_listen_address(
            remote_port.remote_listen_address,
            host_addresses::list_host_addresses,
        ),
        host_name,
        remote_listen_address: remote_port.remote_listen_address,
        certificate_fingerprint: remote_port.certificate_fingerprint,
    };
    match open_result {
        RouterResult::RemotePortOpen {
            remote_port,
            has_default_port_failed,
            config_file: router_config_file,
        } => {
            let mut remote_listen_notes = Vec::new();
            if has_default_port_failed {
                remote_listen_notes.push(RemoteListenNote::DefaultPortTaken);
            }
            remote_listen_notes.extend(list_config_file_notes(
                remote_port.remote_listen_address,
                router_config_file.as_deref(),
                config_file_path,
                &configured_setting,
            ));
            Ok(RemoteReady::On {
                connect_target: build_connect_target(remote_port),
                remote_listen_notes,
            })
        }
        RouterResult::RemotePortRefused {
            open_refusal,
            is_remote_access_enabled,
            remote_port,
        } => Ok(RemoteReady::Blocked {
            is_remote_access_enabled,
            open_refusal,
            connect_target: remote_port.map(build_connect_target),
        }),
        unexpected_router_result => Err(build_router_refusal(&unexpected_router_result)),
    }
}

/// What to say about the `koshi.kdl` files, for a port open on
/// `remote_listen_address`.
///
/// `router_config_file` is what the router answered: the file it reads, and
/// whether it wrote the `remote-listen` line of that file. `config_file_path`
/// is the `koshi.kdl` this koshi reads, and `configured_setting` is what its
/// `remote-listen` line says.
///
/// A line that could not be written gives that one note. Else a saved line
/// gives one note, and a file that does not name the open address gives one
/// ([`find_config_mismatch`]). A router that names no file gives
/// [`RemoteListenNote::NoConfigFile`], or nothing when this koshi's file names
/// the open address.
fn list_config_file_notes(
    remote_listen_address: SocketAddr,
    router_config_file: Option<&RouterConfigFile>,
    config_file_path: Option<&Path>,
    configured_setting: &RemoteListenSetting,
) -> Vec<RemoteListenNote> {
    let mut remote_listen_notes = Vec::new();
    let router_config_file_path =
        router_config_file.map(|router_config_file| router_config_file.config_file_path.as_path());
    let router_setting = match router_config_file {
        None => RemoteListenSetting::Unset,
        Some(RouterConfigFile {
            config_file_path: router_config_file_path,
            address_save,
        }) => match address_save {
            RemoteAddressSave::Unneeded(router_setting) => router_setting.clone(),
            RemoteAddressSave::Failed { save_error } => {
                return vec![RemoteListenNote::AddressNotSaved {
                    config_file_path: router_config_file_path.clone(),
                    save_error: save_error.clone(),
                }]
            }
            RemoteAddressSave::Saved => {
                remote_listen_notes.push(RemoteListenNote::AddressSaved {
                    config_file_path: router_config_file_path.clone(),
                });
                RemoteListenSetting::Address(remote_listen_address)
            }
        },
    };
    let config_mismatch = find_config_mismatch(
        Some(remote_listen_address),
        true,
        router_config_file_path,
        &router_setting,
        config_file_path,
        configured_setting,
    );
    remote_listen_notes.extend(config_mismatch.map(
        |config_mismatch| match router_config_file_path {
            Some(_) => RemoteListenNote::ConfigMismatched(config_mismatch),
            None => RemoteListenNote::NoConfigFile,
        },
    ));
    remote_listen_notes
}

/// Why the listen address of the running router is not the one `koshi.kdl`
/// names, or `None` when they agree.
///
/// `router_listen_address`, `is_listening` and `router_config_file_path` are
/// what the router answered: its address, whether a port is open on it, and the
/// `koshi.kdl` it reads. `router_setting` is what the `remote-listen` line of
/// that file says now. `config_file_path` is the `koshi.kdl` this koshi reads,
/// and `configured_setting` is what its line says. It is not looked at when
/// both read one file.
///
/// A line agrees with an open port as [`is_open_where_named`] states, and with
/// the address a router read at its start when both are equal. A file with no
/// line agrees with a router that has no address. A line that is not valid
/// never agrees.
///
/// 1. The router names no file: a `configured_setting` that does not agree is
///    [`ConfigMismatch::OtherFile`] with no router file.
/// 2. A `router_setting` that does not agree is
///    [`ConfigMismatch::FileChanged`].
/// 3. The router's file is another one than this koshi's: a
///    `configured_setting` that does not agree is
///    [`ConfigMismatch::OtherFile`].
///
/// Example: a router that read no address from
/// `/home/user/.config/koshi/koshi.kdl`, which now names `127.0.0.1:7654`,
/// gives `FileChanged` naming that file and `127.0.0.1:7654`.
pub(crate) fn find_config_mismatch(
    router_listen_address: Option<SocketAddr>,
    is_listening: bool,
    router_config_file_path: Option<&Path>,
    router_setting: &RemoteListenSetting,
    config_file_path: Option<&Path>,
    configured_setting: &RemoteListenSetting,
) -> Option<ConfigMismatch> {
    let is_followed = |remote_listen_setting: &RemoteListenSetting| match (
        remote_listen_setting,
        router_listen_address,
    ) {
        (RemoteListenSetting::Unset, None) => true,
        (RemoteListenSetting::Address(named_address), Some(router_listen_address)) => {
            if is_listening {
                is_open_where_named(*named_address, router_listen_address)
            } else {
                *named_address == router_listen_address
            }
        }
        _ => false,
    };
    if let Some(router_config_file_path) = router_config_file_path {
        if !is_followed(router_setting) {
            return Some(ConfigMismatch::FileChanged {
                config_file_path: router_config_file_path.to_path_buf(),
                remote_listen_setting: router_setting.clone(),
            });
        }
        if config_file_path == Some(router_config_file_path) {
            return None;
        }
    }
    if is_followed(configured_setting) {
        return None;
    }
    Some(ConfigMismatch::OtherFile {
        router_config_file_path: router_config_file_path.map(Path::to_path_buf),
        config_file_path: config_file_path.map(Path::to_path_buf),
        remote_listen_setting: configured_setting.clone(),
    })
}

/// The addresses of this machine a client on another machine can connect to
/// when the remote listener serves on `remote_listen_address`.
///
/// `0.0.0.0` and `[::ffff:0.0.0.0]` give the IPv4 entries of
/// `list_machine_addresses()`, and `[::]` its IPv6 entries, in the order it
/// gives them. Every other address gives none and does not call
/// `list_machine_addresses`. The command passes
/// [`host_addresses::list_host_addresses`].
///
/// Example: `0.0.0.0:7654` on a machine with `192.0.2.20` and `2001:db8::20`
/// gives `192.0.2.20`.
fn list_host_addresses_for_listen_address(
    remote_listen_address: SocketAddr,
    list_machine_addresses: impl FnOnce() -> Vec<HostAddress>,
) -> Vec<HostAddress> {
    let listen_ip_address = remote_listen_address.ip().to_canonical();
    if !listen_ip_address.is_unspecified() {
        return Vec::new();
    }
    list_machine_addresses()
        .into_iter()
        .filter(|host_address| host_address.ip_address.is_ipv4() == listen_ip_address.is_ipv4())
        .collect()
}

/// The scope a `--session` flag names: `None` when the flag is absent, else
/// the id of the one running session the flag resolves to.
///
/// A name matching no running session, or two of them, comes back as the
/// targeting layer's own refusal. The running sessions are those
/// `runtime_directory` advertises: a session another user of this machine
/// started is not found. `<user id>/<session id>` is
/// [`CliError::SessionNotFound`] naming it, or [`CliError::InvalidArgs`] when
/// the user id is this user's.
fn resolve_token_scope(
    runtime_directory: &Path,
    session_reference: Option<&SessionReference>,
) -> Result<Option<TokenScope>, CliError> {
    let Some(session_reference) = session_reference else {
        return Ok(None);
    };
    let discovered_sessions =
        targeting::resolve_session_scope(runtime_directory, None, Some(session_reference))?;
    let session_overview =
        discovered_sessions
            .sessions
            .first()
            .ok_or_else(|| CliError::SessionNotFound {
                session_name: session_reference.to_string(),
            })?;
    Ok(Some(TokenScope::Session(
        session_overview.session.session_id,
    )))
}

/// The failure behind an answer that is not the one the request asks for: the
/// router's own message when it refused, else the reply naming a result the
/// request cannot produce.
fn build_router_refusal(router_result: &RouterResult) -> CliError {
    match router_result {
        RouterResult::Error(error_payload) => CliError::Runtime {
            detail: error_payload.message.clone(),
        },
        unexpected_router_result => CliError::IpcUnavailable {
            detail: format!(
                "the router answered with an unexpected {} reply",
                unexpected_router_result.get_wire_name()
            ),
        },
    }
}
