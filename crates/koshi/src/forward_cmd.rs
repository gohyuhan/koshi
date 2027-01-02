//! The `koshi forward` commands. In a pane, the attached terminal that
//! last typed in the pane carries each forward and the command returns
//! at once. In a shell, this process carries the forwards, prints each
//! started line, dials again after a dropped link, and runs until a signal
//! ends it, every forward it started ended, or the server refused its secret
//! for good. Its records then leave the server. `list`
//! and `close` ask the router: from a pane over the local control plane,
//! from a shell over a short forward connection under the saved
//! server's grant secret.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use koshi_core::forward::{
    ForwardConnectEnd, ForwardDirection, ForwardListenEnd, ForwardRecordRow, ForwardRecordState,
};
use koshi_core::ids::PaneId;
use koshi_ipc::forward_stream::find_loopback_url_port;
use koshi_ipc::protocol::IpcResult;
use koshi_ipc::remote_wire::{ForwardCredential, RemoteRequest, RemoteRequestAnswer};
use koshi_ipc::router::{RouterRequestKind, RouterResult};
use koshi_ipc::wire::WireName;
use koshi_link::error::CliError;
use koshi_link::forward_client::carrier::{AttachedForwardCarrier, CarrierForwardError};
use koshi_link::forward_client::listener::StartForwardError;
use koshi_link::forward_client::{format_forward_register_refusal, RegisteredForward};
use koshi_link::in_session::InSessionContext;
use koshi_link::ipc_client;
use koshi_link::remote_client::{self, SavedServerHandle};
use koshi_link::router_client::submit_router_request;

use crate::cli::{parse_pane_id, ForwardCommand};
use crate::command_end::CommandEndWatch;
use koshi_core::command_target::SessionReference;

#[cfg(test)]
mod tests;

/// One parsed `-L`/`-R` spec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForwardSpec {
    /// Which machine listens.
    pub direction: ForwardDirection,
    /// The listen end.
    pub listen_end: ForwardListenEnd,
    /// The end a connection through the forward connects to.
    pub connect_end: ForwardConnectEnd,
}

/// What `koshi forward open` was handed.
#[derive(Debug, Clone, PartialEq, Eq)]
enum OpenTarget {
    /// A port number to forward with the same number.
    Port(u16),
    /// A pane id whose listening ports are asked about.
    Pane(PaneId),
}

/// Parse one `-L`/`-R` spec in the ssh grammar:
/// `[bind_address:]port`, `[bind_address:]port:host:port`,
/// `listen_port:connect_port`, or a socket path pair
/// (`/tmp/docker.sock:/var/run/docker.sock`, a named pipe pair on
/// Windows). A bracketed IPv6 bind address keeps its brackets.
///
/// # Errors
/// [`CliError::InvalidArgs`] naming the forms the spec may take.
pub fn parse_forward_spec(
    spec_text: &str,
    direction: ForwardDirection,
) -> Result<ForwardSpec, CliError> {
    let invalid = || CliError::InvalidArgs {
        detail: format!(
            "forward spec `{spec_text}` is not a port, a bind:port pair, a \
             port:host:port triple, a bind:port:host:port quadruple, or a socket path pair"
        ),
    };
    let parts = split_spec_parts(spec_text);
    match parts.as_slice() {
        [only_part] => {
            let port = parse_spec_port(only_part)
                .filter(|port| *port != 0)
                .ok_or_else(invalid)?;
            Ok(ForwardSpec {
                direction,
                listen_end: ForwardListenEnd::Tcp {
                    bind_address: None,
                    port,
                },
                connect_end: ForwardConnectEnd::Tcp {
                    host: "localhost".to_string(),
                    port,
                },
            })
        }
        [listen_part, connect_part] => {
            if let (Some(listen_port), Some(connect_port)) =
                (parse_spec_port(listen_part), parse_spec_port(connect_part))
            {
                if connect_port == 0 {
                    return Err(invalid());
                }
                return Ok(ForwardSpec {
                    direction,
                    listen_end: ForwardListenEnd::Tcp {
                        bind_address: None,
                        port: listen_port,
                    },
                    connect_end: ForwardConnectEnd::Tcp {
                        host: "localhost".to_string(),
                        port: connect_port,
                    },
                });
            }
            if is_valid_bind_address(listen_part) {
                let port = parse_spec_port(connect_part)
                    .filter(|port| *port != 0)
                    .ok_or_else(invalid)?;
                return Ok(ForwardSpec {
                    direction,
                    listen_end: ForwardListenEnd::Tcp {
                        bind_address: Some(listen_part.clone()),
                        port,
                    },
                    connect_end: ForwardConnectEnd::Tcp {
                        host: "localhost".to_string(),
                        port,
                    },
                });
            }
            let listen_end = parse_listen_path_part(listen_part).ok_or_else(invalid)?;
            let connect_end = parse_connect_part(connect_part).ok_or_else(invalid)?;
            Ok(ForwardSpec {
                direction,
                listen_end,
                connect_end,
            })
        }
        [listen_part, connect_host, connect_port_text] => {
            let connect_port = parse_spec_port(connect_port_text)
                .filter(|port| *port != 0)
                .ok_or_else(invalid)?;
            let listen_end = if let Some(listen_port) = parse_spec_port(listen_part) {
                ForwardListenEnd::Tcp {
                    bind_address: None,
                    port: listen_port,
                }
            } else if is_valid_bind_address(listen_part) {
                // `[bind_address:]port:host:port` needs four parts; a
                // bind with three parts names its listen port as the
                // second part only when the first part is a bind.
                return Err(invalid());
            } else if let Some(path_listen_end) = parse_listen_path_part(listen_part) {
                path_listen_end
            } else {
                return Err(invalid());
            };
            Ok(ForwardSpec {
                direction,
                listen_end,
                connect_end: ForwardConnectEnd::Tcp {
                    host: parse_connect_host(connect_host).ok_or_else(invalid)?,
                    port: connect_port,
                },
            })
        }
        [bind_address, listen_port_text, connect_host, connect_port_text] => {
            let listen_port = parse_spec_port(listen_port_text).ok_or_else(invalid)?;
            let connect_port = parse_spec_port(connect_port_text)
                .filter(|port| *port != 0)
                .ok_or_else(invalid)?;
            if !is_valid_bind_address(bind_address) {
                return Err(invalid());
            }
            Ok(ForwardSpec {
                direction,
                listen_end: ForwardListenEnd::Tcp {
                    bind_address: Some(bind_address.clone()),
                    port: listen_port,
                },
                connect_end: ForwardConnectEnd::Tcp {
                    host: parse_connect_host(connect_host).ok_or_else(invalid)?,
                    port: connect_port,
                },
            })
        }
        _ => Err(invalid()),
    }
}

/// The host one spec part names: the text inside the brackets of a
/// bracketed IPv6 literal, else the part as written. `None` for an empty
/// host or one that holds a colon outside brackets.
///
/// Example — `[::1]` gives `::1`, `db` gives `db`.
fn parse_connect_host(host_text: &str) -> Option<String> {
    let host = match host_text.strip_prefix('[') {
        Some(bracketed) => {
            let inside_brackets = bracketed.strip_suffix(']')?;
            inside_brackets.parse::<std::net::Ipv6Addr>().ok()?;
            inside_brackets
        }
        None if host_text.contains(':') => return None,
        None => host_text,
    };
    if host.is_empty() {
        return None;
    }
    Some(host.to_string())
}

/// Split one spec on colons outside square brackets.
fn split_spec_parts(spec_text: &str) -> Vec<String> {
    let mut parts: Vec<String> = Vec::new();
    let mut current_part = String::new();
    let mut bracket_depth: u32 = 0;
    for character in spec_text.chars() {
        match character {
            '[' => {
                bracket_depth += 1;
                current_part.push(character);
            }
            ']' => {
                bracket_depth = bracket_depth.saturating_sub(1);
                current_part.push(character);
            }
            ':' if bracket_depth == 0 => {
                parts.push(std::mem::take(&mut current_part));
            }
            _ => current_part.push(character),
        }
    }
    parts.push(current_part);
    parts
}

/// The port one spec part names, or `None` when it is not a number in
/// `0..=65535`.
fn parse_spec_port(part_text: &str) -> Option<u16> {
    if part_text.is_empty() || !part_text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    part_text.parse().ok()
}

/// Whether a spec part names a socket path: an absolute Unix path or a
/// named pipe path.
fn is_path_part(part_text: &str) -> bool {
    part_text.starts_with('/') || part_text.starts_with(r"\\.\pipe\")
}

/// Whether a spec part may stand as a bind address: `*`, an IP literal
/// (bracketed or not), or a host name without a colon.
fn is_valid_bind_address(part_text: &str) -> bool {
    if part_text.is_empty() {
        return false;
    }
    if part_text == "*" {
        return true;
    }
    let unbracketed = part_text
        .strip_prefix('[')
        .and_then(|text| text.strip_suffix(']'))
        .unwrap_or(part_text);
    unbracketed.parse::<std::net::IpAddr>().is_ok()
        || (!unbracketed.contains(':')
            && unbracketed.parse::<u16>().is_err()
            && !is_path_part(part_text))
}

/// The listen end a path part names.
fn parse_listen_path_part(part_text: &str) -> Option<ForwardListenEnd> {
    if let Some(pipe_name) = part_text.strip_prefix(r"\\.\pipe\") {
        if pipe_name.is_empty() || pipe_name.contains('\\') {
            return None;
        }
        return Some(ForwardListenEnd::NamedPipe {
            pipe_name: pipe_name.to_string(),
        });
    }
    if let Some(socket_path_names) = parse_unix_socket_path_names(part_text) {
        return Some(ForwardListenEnd::UnixSocket { socket_path_names });
    }
    None
}

/// The connect end one spec part names: a path, or `localhost:<port>`.
fn parse_connect_part(part_text: &str) -> Option<ForwardConnectEnd> {
    if let Some(pipe_name) = part_text.strip_prefix(r"\\.\pipe\") {
        if pipe_name.is_empty() || pipe_name.contains('\\') {
            return None;
        }
        return Some(ForwardConnectEnd::NamedPipe {
            pipe_name: pipe_name.to_string(),
        });
    }
    if let Some(socket_path_names) = parse_unix_socket_path_names(part_text) {
        return Some(ForwardConnectEnd::UnixSocket { socket_path_names });
    }
    let port = parse_spec_port(part_text).filter(|port| *port != 0)?;
    Some(ForwardConnectEnd::Tcp {
        host: "localhost".to_string(),
        port,
    })
}

/// The path names of an absolute Unix socket path: its components from
/// the root, each a legal name.
fn parse_unix_socket_path_names(path_text: &str) -> Option<Vec<String>> {
    if !path_text.starts_with('/') {
        return None;
    }
    let mut socket_path_names = Vec::new();
    for component in path_text
        .split('/')
        .filter(|component| !component.is_empty())
    {
        if component == "." || component == ".." || component.contains('\0') {
            return None;
        }
        socket_path_names.push(component.to_string());
    }
    if socket_path_names.is_empty() {
        return None;
    }
    Some(socket_path_names)
}

/// Classify one `koshi forward open` target.
fn parse_open_target(target_text: &str) -> Result<OpenTarget, CliError> {
    if let Ok(pane_id) = parse_pane_id(target_text) {
        return Ok(OpenTarget::Pane(pane_id));
    }
    if target_text.contains("://") {
        return match find_loopback_url_port(target_text) {
            Some(port) => Ok(OpenTarget::Port(port)),
            None => Err(CliError::InvalidArgs {
                detail: format!(
                    "`koshi forward open {target_text}` needs a loopback URL (localhost, 127.0.0.1 or [::1])"
                ),
            }),
        };
    }
    match target_text.parse::<u16>() {
        Ok(0) => Err(CliError::InvalidArgs {
            detail:
                "`koshi forward open` needs a port from 1 to 65535, a loopback URL, or a pane id"
                    .to_string(),
        }),
        Ok(port) => Ok(OpenTarget::Port(port)),
        Err(_) => Err(CliError::InvalidArgs {
            detail:
                "`koshi forward open` needs a port from 1 to 65535, a loopback URL, or a pane id"
                    .to_string(),
        }),
    }
}

/// Same-number `-L` spec for one port.
fn same_number_spec(port: u16) -> ForwardSpec {
    ForwardSpec {
        direction: ForwardDirection::ViewerListen,
        listen_end: ForwardListenEnd::Tcp {
            bind_address: None,
            port,
        },
        connect_end: ForwardConnectEnd::Tcp {
            host: "localhost".to_string(),
            port,
        },
    }
}

/// Run one `koshi forward` invocation.
pub fn run_forward_command(
    local_specs: &[String],
    remote_specs: &[String],
    server_reference: Option<&str>,
    session_reference: Option<&SessionReference>,
    command: Option<&ForwardCommand>,
) -> Result<(), CliError> {
    if command.is_some() && (!local_specs.is_empty() || !remote_specs.is_empty()) {
        return Err(CliError::InvalidArgs {
            detail:
                "`koshi forward` takes -L/-R specs or a verb (list, close, open, ssh-agent), not both"
                    .to_string(),
        });
    }
    if command.is_none() && local_specs.is_empty() && remote_specs.is_empty() {
        return Err(CliError::InvalidArgs {
            detail: "`koshi forward` needs -L/-R specs, or a list, close, open or ssh-agent verb"
                .to_string(),
        });
    }
    if matches!(command, Some(ForwardCommand::SshAgent)) {
        let Some(server_reference_text) = server_reference else {
            return Err(CliError::InvalidArgs {
                detail: "`koshi forward ssh-agent` runs on the viewer with `--remote <server>`"
                    .to_string(),
            });
        };
        let saved_server = resolve_saved_server_for_forward(server_reference_text)?;
        let server_label = remote_client::format_saved_server_label(&saved_server);
        return run_viewer_ssh_agent(&saved_server, &server_label);
    }
    if let Some(ForwardCommand::Close {
        should_close_all,
        forward_id,
    }) = command
    {
        if *should_close_all && forward_id.is_some() {
            return Err(CliError::InvalidArgs {
                detail: "`koshi forward close` takes a forward id or --all, not both".to_string(),
            });
        }
        if !*should_close_all && forward_id.is_none() {
            return Err(CliError::InvalidArgs {
                detail: "`koshi forward close` needs a forward id or --all".to_string(),
            });
        }
    }
    match server_reference {
        Some(server_reference_text) => run_viewer_forward_command(
            local_specs,
            remote_specs,
            server_reference_text,
            session_reference,
            command,
        ),
        None => match InSessionContext::from_env()? {
            Some(in_session_context) => {
                run_pane_forward_command(&in_session_context, local_specs, remote_specs, command)
            }
            None => Err(CliError::InvalidArgs {
                detail: "`koshi forward` needs `--remote <server>` outside a pane".to_string(),
            }),
        },
    }
}

/// The refusal `CliError` for one answered forward start: the
/// session's or the router's sentence, verbatim.
fn forward_refusal_error(message: String) -> CliError {
    CliError::Runtime { detail: message }
}

/// Print one started line.
fn print_started_line(
    direction: ForwardDirection,
    bound_listen_end: &ForwardListenEnd,
    connect_end: &ForwardConnectEnd,
    viewer_label: Option<&str>,
    router_label: &str,
) {
    println!(
        "{}",
        format_started_line(
            direction,
            bound_listen_end,
            connect_end,
            viewer_label,
            router_label
        )
    );
}

/// The line a started forward prints. `router_label` names the session
/// machine. `viewer_label` names the viewer machine, and `None` leaves
/// the viewer side unnamed: the command runs there.
///
/// Example — `-R 0:3000` started from a pane, with viewer label `alice`
/// and router label `this machine`, prints
/// `this machine:41234 → alice:localhost:3000`.
fn format_started_line(
    direction: ForwardDirection,
    bound_listen_end: &ForwardListenEnd,
    connect_end: &ForwardConnectEnd,
    viewer_label: Option<&str>,
    router_label: &str,
) -> String {
    match direction {
        ForwardDirection::ViewerListen => {
            let listen_text = match viewer_label {
                Some(viewer_label) => format_labelled_listen_text(bound_listen_end, viewer_label),
                None => format_listen_end_text(bound_listen_end),
            };
            format!("{listen_text} → {router_label}")
        }
        ForwardDirection::RouterListen => {
            let connect_text = match viewer_label {
                Some(viewer_label) => {
                    format!("{viewer_label}:{}", format_connect_end_text(connect_end))
                }
                None => format_connect_end_text(connect_end),
            };
            format!(
                "{} → {connect_text}",
                format_labelled_listen_text(bound_listen_end, router_label)
            )
        }
    }
}

/// One `list` row: id, state, listen end, connect end, and the open mark.
fn format_forward_row(forward_row: &ForwardRecordRow, server_label: &str) -> String {
    let state_text = match forward_row.state {
        ForwardRecordState::Active => "active",
        ForwardRecordState::Away => "away",
    };
    let mut row_text = format!(
        "{}  {}  {} → {}",
        forward_row.forward_id,
        state_text,
        match forward_row.direction {
            ForwardDirection::ViewerListen => {
                format_listen_end_text(&forward_row.bound_listen_end)
            }
            ForwardDirection::RouterListen => {
                format_labelled_listen_text(&forward_row.bound_listen_end, server_label)
            }
        },
        format_connect_end_text(&forward_row.connect_end)
    );
    if forward_row.is_open_to_other_machines {
        row_text.push_str("  open to other machines");
    }
    row_text
}

/// The text of a router-side listen end with its server label.
fn format_labelled_listen_text(listen_end: &ForwardListenEnd, server_label: &str) -> String {
    match listen_end {
        ForwardListenEnd::Tcp { bind_address, port } => match bind_address {
            None => format!("{server_label}:{port}"),
            Some(bind_address_text) => format!("{server_label}:{bind_address_text}:{port}"),
        },
        ForwardListenEnd::UnixSocket { socket_path_names } => {
            format!("{server_label}:/{}", socket_path_names.join("/"))
        }
        ForwardListenEnd::NamedPipe { pipe_name } => {
            format!(r"{server_label}:\\.\pipe\{pipe_name}")
        }
    }
}

/// The text of one listen end.
fn format_listen_end_text(listen_end: &ForwardListenEnd) -> String {
    match listen_end {
        ForwardListenEnd::Tcp { bind_address, port } => match bind_address {
            None => format!("localhost:{port}"),
            Some(bind_address_text) => format!("{bind_address_text}:{port}"),
        },
        ForwardListenEnd::UnixSocket { socket_path_names } => {
            format!("/{}", socket_path_names.join("/"))
        }
        ForwardListenEnd::NamedPipe { pipe_name } => format!(r"\\.\pipe\{pipe_name}"),
    }
}

/// The text of one connect end.
fn format_connect_end_text(connect_end: &ForwardConnectEnd) -> String {
    match connect_end {
        ForwardConnectEnd::Tcp { host, port } if host.contains(':') => format!("[{host}]:{port}"),
        ForwardConnectEnd::Tcp { host, port } => format!("{host}:{port}"),
        ForwardConnectEnd::UnixSocket { socket_path_names } => {
            format!("/{}", socket_path_names.join("/"))
        }
        ForwardConnectEnd::NamedPipe { pipe_name } => format!(r"\\.\pipe\{pipe_name}"),
    }
}

/// The connect port of one spec, for refusal suggestions.
fn spec_connect_port(connect_end: &ForwardConnectEnd) -> u16 {
    match connect_end {
        ForwardConnectEnd::Tcp { port, .. } => *port,
        _ => 0,
    }
}

/// Run the pane door: the session asks the pane's last typist to start
/// each spec, and the local router answers listings and closes.
fn run_pane_forward_command(
    in_session_context: &InSessionContext,
    local_specs: &[String],
    remote_specs: &[String],
    command: Option<&ForwardCommand>,
) -> Result<(), CliError> {
    match command {
        Some(ForwardCommand::List) => {
            let runtime_directory = koshi_link::ipc_client::resolve_runtime_directory()?;
            match submit_router_request(&runtime_directory, RouterRequestKind::ListForwards)? {
                RouterResult::ForwardsListed { forward_rows } => {
                    print_forward_rows(&forward_rows, "this machine");
                    Ok(())
                }
                RouterResult::Error(refusal) => Err(forward_refusal_error(refusal.message)),
                unexpected_result => Err(unexpected_router_result(unexpected_result)),
            }
        }
        Some(ForwardCommand::Close {
            should_close_all,
            forward_id,
        }) => {
            let runtime_directory = koshi_link::ipc_client::resolve_runtime_directory()?;
            let close_forward_id = if *should_close_all { None } else { *forward_id };
            match submit_router_request(
                &runtime_directory,
                RouterRequestKind::CloseForward {
                    forward_id: close_forward_id,
                },
            )? {
                RouterResult::ForwardsClosed { closed_forward_ids } => {
                    report_closed_forwards(close_forward_id, &closed_forward_ids)
                }
                RouterResult::Error(refusal) => Err(forward_refusal_error(refusal.message)),
                unexpected_result => Err(unexpected_router_result(unexpected_result)),
            }
        }
        Some(ForwardCommand::SshAgent) => unreachable!(),
        Some(ForwardCommand::Open { target }) => run_pane_forward_open(in_session_context, target),
        None => {
            let mut specs: Vec<ForwardSpec> = Vec::new();
            for spec_text in local_specs {
                specs.push(parse_forward_spec(
                    spec_text,
                    ForwardDirection::ViewerListen,
                )?);
            }
            for spec_text in remote_specs {
                specs.push(parse_forward_spec(
                    spec_text,
                    ForwardDirection::RouterListen,
                )?);
            }
            for forward_spec in &specs {
                start_forward_in_pane(in_session_context, forward_spec)?;
            }
            Ok(())
        }
    }
}

/// Print forward rows, or the empty sentence.
fn print_forward_rows(forward_rows: &[ForwardRecordRow], server_label: &str) {
    if forward_rows.is_empty() {
        println!("no forwards.");
        return;
    }
    for forward_row in forward_rows {
        println!("{}", format_forward_row(forward_row, server_label));
    }
}

/// Print one line per closed forward, or `no forwards closed`.
///
/// # Errors
/// `no forward with id <id>` when `asked_forward_id` names a forward that did not
/// close.
fn report_closed_forwards(
    asked_forward_id: Option<u64>,
    closed_forward_ids: &[u64],
) -> Result<(), CliError> {
    match (asked_forward_id, closed_forward_ids) {
        (Some(asked_forward_id), []) => {
            return Err(forward_refusal_error(format!(
                "no forward with id {asked_forward_id}"
            )))
        }
        (None, []) => println!("no forwards closed."),
        (_, closed_forward_ids) => {
            for closed_forward_id in closed_forward_ids {
                println!("closed forward {closed_forward_id}.");
            }
        }
    }
    Ok(())
}

/// The error for an unexpected router answer.
fn unexpected_router_result(router_result: RouterResult) -> CliError {
    CliError::IpcUnavailable {
        detail: format!("the router answered a forward request with {router_result:?}"),
    }
}

/// Start one spec through the session and print its started line.
fn start_forward_in_pane(
    in_session_context: &InSessionContext,
    forward_spec: &ForwardSpec,
) -> Result<(), CliError> {
    let answer_result = ipc_client::submit_in_session_forward_start(
        in_session_context,
        in_session_context.pane_id,
        forward_spec.direction,
        forward_spec.listen_end.clone(),
        forward_spec.connect_end.clone(),
    )?;
    match answer_result {
        IpcResult::ForwardStarted {
            bound_listen_end,
            receiving_client_label,
            ..
        } => {
            print_started_line(
                forward_spec.direction,
                &bound_listen_end,
                &forward_spec.connect_end,
                Some(&receiving_client_label),
                "this machine",
            );
            Ok(())
        }
        IpcResult::ForwardRefused { message } => Err(forward_refusal_error(message)),
        unexpected_result => Err(CliError::IpcUnavailable {
            detail: format!(
                "the session answered a forward start with {}",
                unexpected_result.get_wire_name()
            ),
        }),
    }
}

/// The pane door of `koshi forward open`.
fn run_pane_forward_open(
    in_session_context: &InSessionContext,
    target_text: &str,
) -> Result<(), CliError> {
    match parse_open_target(target_text)? {
        OpenTarget::Port(port) => {
            start_forward_in_pane(in_session_context, &same_number_spec(port))
        }
        OpenTarget::Pane(pane_id) => {
            let ports = list_pane_ports_in_pane(in_session_context, pane_id)?;
            match ports.as_slice() {
                [] => Err(forward_refusal_error(format!(
                    "pane {pane_id} listens on no port"
                ))),
                [only_port] => {
                    start_forward_in_pane(in_session_context, &same_number_spec(*only_port))
                }
                several_ports => Err(forward_refusal_error(format!(
                    "pane {pane_id} listens on {}. `koshi forward open <port>` forwards one",
                    several_ports
                        .iter()
                        .map(|port| port.to_string())
                        .collect::<Vec<String>>()
                        .join(", ")
                ))),
            }
        }
    }
}

/// Ask the session which ports `pane_id` listens on, from a pane.
fn list_pane_ports_in_pane(
    in_session_context: &InSessionContext,
    pane_id: PaneId,
) -> Result<Vec<u16>, CliError> {
    match ipc_client::list_in_session_pane_listening_ports(in_session_context, pane_id)? {
        IpcResult::PaneListeningPorts { ports } => Ok(ports),
        IpcResult::ForwardRefused { message } => Err(forward_refusal_error(message)),
        unexpected_result => Err(CliError::IpcUnavailable {
            detail: format!(
                "the session answered a pane port list with {}",
                unexpected_result.get_wire_name()
            ),
        }),
    }
}

/// The saved server `server_reference_text` names, without requiring a
/// certificate fingerprint. A join that is pending in it is finished first.
fn resolve_saved_server_for_forward(
    server_reference_text: &str,
) -> Result<koshi_ipc::remote_servers::SavedServer, CliError> {
    let saved_server = remote_client::resolve_server(server_reference_text)?;
    Ok(remote_client::prepare_saved_server(&saved_server, None)?)
}

/// Hold the ssh agent share marker of `saved_server` open until a signal ends the
/// command ([`CommandEndWatch`]).
fn run_viewer_ssh_agent(
    saved_server: &koshi_ipc::remote_servers::SavedServer,
    server_label: &str,
) -> Result<(), CliError> {
    let server_reference = saved_server.get_server_reference();
    let runtime_directory = ipc_client::resolve_runtime_directory()?;
    let lock_path = koshi_ipc::endpoint::resolve_forward_ssh_agent_lock_path(
        &runtime_directory,
        server_reference,
    );
    let marker_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|io_error| CliError::IpcUnavailable {
            detail: format!(
                "cannot open the ssh agent share marker {}: {io_error}",
                lock_path.display()
            ),
        })?;
    marker_file
        .lock_shared()
        .map_err(|io_error| CliError::IpcUnavailable {
            detail: format!("cannot hold the ssh agent share marker: {io_error}"),
        })?;
    println!("this machine's ssh agent is shared with {server_label} while this command runs.");
    CommandEndWatch::start()?.wait();
    drop(marker_file);
    Ok(())
}

/// Run the viewer door: this process carries the forwards under the
/// saved server's grant secret.
fn run_viewer_forward_command(
    local_specs: &[String],
    remote_specs: &[String],
    server_reference_text: &str,
    session_reference: Option<&SessionReference>,
    command: Option<&ForwardCommand>,
) -> Result<(), CliError> {
    let saved_server = resolve_saved_server_for_forward(server_reference_text)?;
    let server_label = remote_client::format_saved_server_label(&saved_server);
    let Some(certificate_fingerprint) = saved_server.certificate_fingerprint.clone() else {
        return Err(remote_client::build_missing_fingerprint_error(
            &server_label,
        ));
    };
    let port_lock_directory =
        koshi_link::forward_client::port_lock::resolve_forward_port_lock_directory().ok_or_else(
            || CliError::InvalidArgs {
                detail: "this machine has no state folder for forward port locks".to_string(),
            },
        )?;
    let mut forward_carrier = AttachedForwardCarrier::new(
        SavedServerHandle::from_user_store(
            saved_server.server_addresses.clone(),
            saved_server.certificate_fingerprint.clone(),
        )?,
        certificate_fingerprint,
        port_lock_directory,
    );
    forward_carrier.set_report_line(Arc::new(|line| eprintln!("{line}")));
    let grant_credential = ForwardCredential::GrantSecret(saved_server.connection_token.clone());
    match command {
        Some(ForwardCommand::List) => {
            let forward_rows = forward_carrier
                .list_forwards(grant_credential)
                .map_err(|carrier_error| carrier_forward_cli_error(carrier_error, &server_label))?;
            print_forward_rows(&forward_rows, &server_label);
            Ok(())
        }
        Some(ForwardCommand::Close {
            should_close_all,
            forward_id,
        }) => {
            let close_forward_id = if *should_close_all { None } else { *forward_id };
            let closed_forward_ids = forward_carrier
                .close_forward(grant_credential, close_forward_id)
                .map_err(|carrier_error| carrier_forward_cli_error(carrier_error, &server_label))?;
            report_closed_forwards(close_forward_id, &closed_forward_ids)
        }
        Some(ForwardCommand::SshAgent) => unreachable!(),
        Some(ForwardCommand::Open { target }) => run_viewer_forward_open(
            &mut forward_carrier,
            grant_credential,
            server_reference_text,
            &server_label,
            session_reference,
            target,
        ),
        None => {
            let mut specs: Vec<ForwardSpec> = Vec::new();
            for spec_text in local_specs {
                specs.push(parse_forward_spec(
                    spec_text,
                    ForwardDirection::ViewerListen,
                )?);
            }
            for spec_text in remote_specs {
                specs.push(parse_forward_spec(
                    spec_text,
                    ForwardDirection::RouterListen,
                )?);
            }
            let mut command_end_watch = None;
            for forward_spec in &specs {
                start_forward_in_viewer_shell(
                    &mut forward_carrier,
                    grant_credential.clone(),
                    forward_spec,
                    &server_label,
                )?;
                if command_end_watch.is_none() {
                    command_end_watch = Some(CommandEndWatch::start()?);
                }
            }
            match command_end_watch {
                Some(command_end_watch) => {
                    wait_for_viewer_forwards_end(command_end_watch, &forward_carrier, &server_label)
                }
                None => Ok(()),
            }
        }
    }
}

/// Block until a signal ends `command_end_watch`, or `forward_carrier` holds
/// no forward any more. A carrier that every forward left prints
/// `koshi forward: every forward of this command ended` and gives `Ok`.
///
/// # Errors
/// The refusal of the grant secret that ended `forward_carrier`
/// ([`AttachedForwardCarrier::take_lasting_refusal`]).
fn wait_for_viewer_forwards_end(
    command_end_watch: CommandEndWatch,
    forward_carrier: &AttachedForwardCarrier,
    server_label: &str,
) -> Result<(), CliError> {
    let is_carrier_empty = Arc::new(AtomicBool::new(false));
    let is_carrier_empty_for_reporter = Arc::clone(&is_carrier_empty);
    let end_sender = command_end_watch.clone_end_sender();
    forward_carrier.set_empty_reporter(Arc::new(move || {
        is_carrier_empty_for_reporter.store(true, Ordering::SeqCst);
        let _ = end_sender.send(());
    }));
    command_end_watch.wait();
    if let Some(lasting_refusal) = forward_carrier.take_lasting_refusal() {
        return Err(carrier_forward_cli_error(lasting_refusal, server_label));
    }
    if is_carrier_empty.load(Ordering::SeqCst) {
        eprintln!("koshi forward: every forward of this command ended");
    }
    Ok(())
}

/// The CLI error for one carrier failure.
fn carrier_forward_cli_error(carrier_error: CarrierForwardError, server_label: &str) -> CliError {
    match carrier_error {
        CarrierForwardError::NotAdmitted(lasting_refusal) => lasting_refusal,
        CarrierForwardError::Refused(message) => forward_refusal_error(message),
        CarrierForwardError::LinkDropped => CliError::IpcUnavailable {
            detail: format!("the forward link to {server_label} dropped"),
        },
        CarrierForwardError::Dial(dial_error) => CliError::IpcUnavailable {
            detail: dial_error.to_string(),
        },
        CarrierForwardError::Start(start_error) => CliError::Runtime {
            detail: start_error.to_string(),
        },
    }
}

/// Start one spec in this process and print its started line.
fn start_forward_in_viewer_shell(
    forward_carrier: &mut AttachedForwardCarrier,
    credential: ForwardCredential,
    forward_spec: &ForwardSpec,
    server_label: &str,
) -> Result<RegisteredForward, CliError> {
    let registered_forward = forward_carrier
        .start_forward(
            credential,
            forward_spec.direction,
            &forward_spec.listen_end,
            &forward_spec.connect_end,
        )
        .map_err(|carrier_error| {
            carrier_start_cli_error(carrier_error, forward_spec, server_label)
        })?;
    print_started_line(
        forward_spec.direction,
        &registered_forward.bound_listen_end,
        &forward_spec.connect_end,
        None,
        server_label,
    );
    Ok(registered_forward)
}

/// The CLI error of one failed start, with the refusal sentence the
/// listener or the router gave.
fn carrier_start_cli_error(
    carrier_error: CarrierForwardError,
    forward_spec: &ForwardSpec,
    server_label: &str,
) -> CliError {
    match carrier_error {
        CarrierForwardError::Start(StartForwardError::BindRefused(refusal))
        | CarrierForwardError::Start(StartForwardError::RegisterRefused(refusal)) => {
            forward_refusal_error(format_forward_register_refusal(
                &refusal,
                forward_spec.direction,
                spec_connect_port(&forward_spec.connect_end),
                match forward_spec.direction {
                    ForwardDirection::ViewerListen => "this machine",
                    ForwardDirection::RouterListen => server_label,
                },
            ))
        }
        other_carrier_error => carrier_forward_cli_error(other_carrier_error, server_label),
    }
}

/// The viewer door of `koshi forward open`.
fn run_viewer_forward_open(
    forward_carrier: &mut AttachedForwardCarrier,
    credential: ForwardCredential,
    server_reference: &str,
    server_label: &str,
    session_reference: Option<&SessionReference>,
    target_text: &str,
) -> Result<(), CliError> {
    match parse_open_target(target_text)? {
        OpenTarget::Port(port) => {
            start_forward_in_viewer_shell(
                forward_carrier,
                credential.clone(),
                &same_number_spec(port),
                server_label,
            )?;
            wait_for_viewer_forwards_end(CommandEndWatch::start()?, forward_carrier, server_label)
        }
        OpenTarget::Pane(pane_id) => {
            let ports =
                list_pane_ports_in_viewer_shell(server_reference, pane_id, session_reference)?;
            match ports.as_slice() {
                [] => Err(forward_refusal_error(format!(
                    "pane {pane_id} listens on no port"
                ))),
                [only_port] => {
                    start_forward_in_viewer_shell(
                        forward_carrier,
                        credential.clone(),
                        &same_number_spec(*only_port),
                        server_label,
                    )?;
                    wait_for_viewer_forwards_end(
                        CommandEndWatch::start()?,
                        forward_carrier,
                        server_label,
                    )
                }
                several_ports => Err(forward_refusal_error(format!(
                    "pane {pane_id} listens on {}. `koshi forward open <port>` forwards one",
                    several_ports
                        .iter()
                        .map(|port| port.to_string())
                        .collect::<Vec<String>>()
                        .join(", ")
                ))),
            }
        }
    }
}

/// The TCP ports the processes under `pane_id` listen on, on the saved server
/// `server_reference` names. The server finds the session that holds the pane,
/// in the one request this sends; `session_reference` names that session.
fn list_pane_ports_in_viewer_shell(
    server_reference: &str,
    pane_id: PaneId,
    session_reference: Option<&SessionReference>,
) -> Result<Vec<u16>, CliError> {
    let list_ports_request = RemoteRequest::ListPaneListeningPorts {
        session_reference: session_reference.cloned(),
        pane_id,
    };
    match remote_client::submit_remote_request(server_reference, list_ports_request)? {
        RemoteRequestAnswer::PaneListeningPorts { ports } => Ok(ports),
        unexpected_answer => Err(remote_client::build_unexpected_request_answer_error(
            &unexpected_answer,
        )),
    }
}
