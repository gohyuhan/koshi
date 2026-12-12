//! The `koshi forward` commands. In a pane, the attached terminal that
//! last typed in the pane carries each forward and the command returns
//! at once. In a shell, this process carries the forwards, prints each
//! started line, and runs until Ctrl+C, dialling again after a dropped
//! link. `list` and
//! `close` ask the router: from a pane over the local control plane,
//! from a shell over a short forward connection under the saved
//! server's grant secret.

use std::sync::Arc;

use koshi_core::forward::{
    ForwardConnectEnd, ForwardDirection, ForwardListenEnd, ForwardRecordRow, ForwardRecordState,
};
use koshi_core::ids::{OwnedSessionId, PaneId};
use koshi_ipc::protocol::{format_no_such_pane_message, IpcRequestKind, IpcResult};
use koshi_ipc::remote_wire::ForwardCredential;
use koshi_ipc::router::{RouterRequestKind, RouterResult};
use koshi_ipc::wire::WireName;
use koshi_link::error::CliError;
use koshi_link::forward_client::carrier::{AttachedForwardCarrier, CarrierForwardError};
use koshi_link::forward_client::listener::StartForwardError;
use koshi_link::forward_client::{format_forward_register_refusal, RegisteredForward};
use koshi_link::in_session::InSessionContext;
use koshi_link::ipc_client;
use koshi_link::remote_client::{self, ServerReference};
use koshi_link::router_client::submit_router_request;

use crate::cli::{parse_pane_id, ForwardCommand, SessionReference};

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

/// The port a loopback URL names: its explicit port, else 80 for
/// `http` and 443 for `https`. `None` when the scheme is not http or
/// https, the port is `0`, or the host is not `localhost`, `127.0.0.1`
/// or `[::1]`: the hosts the default forward listener binds.
///
/// Example — `http://127.0.0.1:8080/callback` gives `8080`, and
/// `http://127.5.0.9:8080/` gives `None`.
#[must_use]
pub fn find_loopback_url_port(url_text: &str) -> Option<u16> {
    let (scheme_text, authority_and_rest) = url_text.split_once("://")?;
    let default_port = match scheme_text.to_ascii_lowercase().as_str() {
        "http" => 80,
        "https" => 443,
        _ => return None,
    };
    let authority_end = authority_and_rest
        .find(['/', '?', '#'])
        .unwrap_or(authority_and_rest.len());
    let authority = &authority_and_rest[..authority_end];
    let host_and_port = authority.rsplit('@').next()?;
    let (host_text, explicit_port) = if let Some(bracketed) = host_and_port.strip_prefix('[') {
        let (inside_brackets, after_brackets) = bracketed.split_once(']')?;
        if !after_brackets.is_empty() && !after_brackets.starts_with(':') {
            return None;
        }
        let port = if after_brackets.len() > 1 {
            after_brackets[1..].parse::<u16>().ok()?
        } else {
            default_port
        };
        (inside_brackets.to_string(), port)
    } else if let Some((host_text, port_text)) = host_and_port.rsplit_once(':') {
        (host_text.to_string(), port_text.parse::<u16>().ok()?)
    } else {
        (host_and_port.to_string(), default_port)
    };
    let is_default_listener_host = host_text.eq_ignore_ascii_case("localhost")
        || host_text
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip_address| {
                ip_address == std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)
                    || ip_address == std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST)
            });
    if is_default_listener_host && explicit_port != 0 {
        Some(explicit_port)
    } else {
        None
    }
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
                    "koshi forward open {target_text} needs a loopback URL \
                     (localhost, 127.0.0.1 or [::1])"
                ),
            }),
        };
    }
    match target_text.parse::<u16>() {
        Ok(0) => Err(CliError::InvalidArgs {
            detail: "koshi forward open needs a port from 1 to 65535, a loopback URL, or a pane id"
                .to_string(),
        }),
        Ok(port) => Ok(OpenTarget::Port(port)),
        Err(_) => Err(CliError::InvalidArgs {
            detail: "koshi forward open needs a port from 1 to 65535, a loopback URL, or a pane id"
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
            detail: "koshi forward takes -L/-R specs or a verb (list, close, open), not both"
                .to_string(),
        });
    }
    if command.is_none() && local_specs.is_empty() && remote_specs.is_empty() {
        return Err(CliError::InvalidArgs {
            detail: "koshi forward needs -L/-R specs, or a list, close or open verb".to_string(),
        });
    }
    if let Some(ForwardCommand::Close {
        should_close_all,
        forward_id,
    }) = command
    {
        if *should_close_all && forward_id.is_some() {
            return Err(CliError::InvalidArgs {
                detail: "koshi forward close takes a forward id or --all, not both".to_string(),
            });
        }
        if !*should_close_all && forward_id.is_none() {
            return Err(CliError::InvalidArgs {
                detail: "koshi forward close needs a forward id or --all".to_string(),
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
                detail: "koshi forward needs --remote <server> outside a pane".to_string(),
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
                    print_closed_forward_ids(&closed_forward_ids);
                    Ok(())
                }
                RouterResult::Error(refusal) => Err(forward_refusal_error(refusal.message)),
                unexpected_result => Err(unexpected_router_result(unexpected_result)),
            }
        }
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
        println!("no forwards");
        return;
    }
    for forward_row in forward_rows {
        println!("{}", format_forward_row(forward_row, server_label));
    }
}

/// Print one line per closed forward.
fn print_closed_forward_ids(closed_forward_ids: &[u64]) {
    if closed_forward_ids.is_empty() {
        println!("no forwards closed");
        return;
    }
    for closed_forward_id in closed_forward_ids {
        println!("closed forward {closed_forward_id}");
    }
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
                    "pane {pane_id} listens on {}; koshi forward open <port> forwards one",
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

/// The saved server `server_reference_text` names, for a viewer-shell
/// forward.
///
/// # Errors
/// [`CliError::InvalidArgs`] when the server is not saved or holds no
/// certificate fingerprint.
fn resolve_saved_server_for_forward(
    server_reference_text: &str,
) -> Result<koshi_ipc::remote_servers::SavedServer, CliError> {
    match remote_client::resolve_server(server_reference_text, None)? {
        ServerReference::Saved(saved_server) => {
            if saved_server.certificate_fingerprint.is_none() {
                return Err(CliError::InvalidArgs {
                    detail: format!(
                        "{} holds no certificate fingerprint, so it is not dialled; \
                         run `koshi remote edit {}` and give it one",
                        koshi_link::remote_client::format_saved_server_label(&saved_server),
                        server_reference_text
                    ),
                });
            }
            Ok(saved_server)
        }
        ServerReference::New { .. } => Err(CliError::InvalidArgs {
            detail: format!(
                "koshi forward needs the grant secret of a saved server; save \
                 {server_reference_text} with koshi remote new first"
            ),
        }),
    }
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
    let certificate_fingerprint = saved_server
        .certificate_fingerprint
        .clone()
        .expect("checked by resolve_saved_server_for_forward");
    let port_lock_directory =
        koshi_link::forward_client::port_lock::resolve_forward_port_lock_directory().ok_or_else(
            || CliError::InvalidArgs {
                detail: "this machine has no state folder for forward port locks".to_string(),
            },
        )?;
    let mut forward_carrier = AttachedForwardCarrier::new(
        saved_server.server_address.clone(),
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
            if let Some(close_forward_id) = close_forward_id {
                if closed_forward_ids.is_empty() {
                    return Err(forward_refusal_error(format!(
                        "no forward with id {close_forward_id}"
                    )));
                }
            }
            print_closed_forward_ids(&closed_forward_ids);
            Ok(())
        }
        Some(ForwardCommand::Open { target }) => run_viewer_forward_open(
            &mut forward_carrier,
            grant_credential,
            &saved_server,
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
            for forward_spec in &specs {
                start_forward_in_viewer_shell(
                    &mut forward_carrier,
                    grant_credential.clone(),
                    forward_spec,
                    &server_label,
                )?;
            }
            run_viewer_carry_loop()
        }
    }
}

/// The CLI error for one carrier failure.
fn carrier_forward_cli_error(carrier_error: CarrierForwardError, server_label: &str) -> CliError {
    match carrier_error {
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
                server_label,
            ))
        }
        other_carrier_error => carrier_forward_cli_error(other_carrier_error, server_label),
    }
}

/// The viewer door of `koshi forward open`.
fn run_viewer_forward_open(
    forward_carrier: &mut AttachedForwardCarrier,
    credential: ForwardCredential,
    saved_server: &koshi_ipc::remote_servers::SavedServer,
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
            run_viewer_carry_loop()
        }
        OpenTarget::Pane(pane_id) => {
            let ports = list_pane_ports_in_viewer_shell(
                saved_server,
                pane_id,
                server_label,
                session_reference,
            )?;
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
                    run_viewer_carry_loop()
                }
                several_ports => Err(forward_refusal_error(format!(
                    "pane {pane_id} listens on {}; koshi forward open <port> forwards one",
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

/// Ask the sessions of `saved_server` which ports `pane_id` listens
/// on: one census connection lists them, then each candidate session
/// is asked, and every session that holds the pane is collected. Zero
/// matches and several matches both refuse; one match gives its ports.
fn list_pane_ports_in_viewer_shell(
    saved_server: &koshi_ipc::remote_servers::SavedServer,
    pane_id: PaneId,
    server_label: &str,
    session_reference: Option<&SessionReference>,
) -> Result<Vec<u16>, CliError> {
    let server_reference = ServerReference::Saved(saved_server.clone());
    let (mut remote_link, _saved_server) = remote_client::connect_saved_server(
        &server_reference,
        None,
        Some(remote_client::REPLY_TIMEOUT_DURATION),
        None,
        None,
    )?;
    let session_rows = remote_client::list_remote_sessions(&mut remote_link)?;
    drop(remote_link);
    let candidate_rows: Vec<koshi_ipc::remote_wire::RemoteSessionRow> = match session_reference {
        None => session_rows,
        Some(
            SessionReference::SessionId(named_session_id)
            | SessionReference::OwnedSessionId(OwnedSessionId {
                session_id: named_session_id,
                ..
            }),
        ) => session_rows
            .into_iter()
            .filter(|session_row| session_row.session_id == *named_session_id)
            .collect(),
        Some(SessionReference::SessionName(session_name)) => session_rows
            .into_iter()
            .filter(|session_row| session_row.session_name == *session_name)
            .collect(),
    };
    if candidate_rows.is_empty() {
        if let Some(session_reference) = session_reference {
            return Err(forward_refusal_error(format!(
                "no session {session_reference} on {server_label}"
            )));
        }
        return Err(forward_refusal_error(format!(
            "no session on {server_label} holds pane {pane_id}"
        )));
    }
    let mut matching_sessions: Vec<(koshi_core::ids::SessionId, Vec<u16>)> = Vec::new();
    for session_row in &candidate_rows {
        let answer_result = remote_client::submit_remote_forward_request(
            saved_server,
            session_row.session_id,
            IpcRequestKind::ListPaneListeningPorts { pane_id },
        )?;
        match answer_result {
            IpcResult::PaneListeningPorts { ports } => {
                matching_sessions.push((session_row.session_id, ports));
            }
            IpcResult::ForwardRefused { message }
                if message == format_no_such_pane_message(pane_id) =>
            {
                continue;
            }
            IpcResult::ForwardRefused { message } => {
                return Err(forward_refusal_error(message));
            }
            unexpected_result => {
                return Err(CliError::IpcUnavailable {
                    detail: format!(
                        "the session answered a pane port list with {}",
                        unexpected_result.get_wire_name()
                    ),
                });
            }
        }
    }
    match matching_sessions.as_slice() {
        [] => Err(forward_refusal_error(format!(
            "no session on {server_label} holds pane {pane_id}"
        ))),
        [(_, ports)] => Ok(ports.clone()),
        several_matches => Err(forward_refusal_error(format!(
            "pane {pane_id} is in several sessions on {server_label}: {};              name one with --session <session id>",
            several_matches
                .iter()
                .map(|(session_id, _)| session_id.to_string())
                .collect::<Vec<String>>()
                .join(", ")
        ))),
    }
}

/// Run in this shell until Ctrl+C: wait for the link to drop, dial
/// again on the same credential, and re-register what the router
/// forgot. Ctrl+C drops the carrier, whose goodbye ends its records.
fn run_viewer_carry_loop() -> Result<(), CliError> {
    let sigint_wait = Arc::new(SigintWait::new());
    watch_for_sigint(&sigint_wait)?;
    sigint_wait.wait();
    Ok(())
}

/// The Ctrl+C flag and the condition that wakes its waiter. The flag
/// lives under the wait's own mutex, so a signal that lands between
/// the check and the wait cannot be lost: the signal side takes the
/// same mutex, sets the flag, and signals.
struct SigintWait {
    /// Whether Ctrl+C arrived.
    is_received: std::sync::Mutex<bool>,
    /// Signalled when the flag rises.
    changed: std::sync::Condvar,
}

impl SigintWait {
    fn new() -> SigintWait {
        SigintWait {
            is_received: std::sync::Mutex::new(false),
            changed: std::sync::Condvar::new(),
        }
    }

    /// Record Ctrl+C and wake the waiter.
    fn signal(&self) {
        let mut is_received = self
            .is_received
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        *is_received = true;
        drop(is_received);
        self.changed.notify_all();
    }

    /// Block until Ctrl+C is recorded.
    fn wait(&self) {
        let mut is_received = self
            .is_received
            .lock()
            .unwrap_or_else(|poison_error| poison_error.into_inner());
        while !*is_received {
            is_received = self
                .changed
                .wait(is_received)
                .unwrap_or_else(|poison_error| poison_error.into_inner());
        }
    }
}

/// Watch for Ctrl+C on Unix: a signal thread records it on
/// `sigint_wait`. The thread this watch runs on never locks: the
/// recording happens on the watcher thread, which signals the wait.
///
/// # Errors
/// [`CliError::IpcUnavailable`] when the watch cannot be installed.
#[cfg(unix)]
fn watch_for_sigint(sigint_wait: &Arc<SigintWait>) -> Result<(), CliError> {
    let mut sigint_signals = signal_hook::iterator::Signals::new([signal_hook::consts::SIGINT])
        .map_err(|signal_error| CliError::IpcUnavailable {
            detail: format!("could not watch for Ctrl+C: {signal_error}"),
        })?;
    let sigint_wait_for_thread = Arc::clone(sigint_wait);
    std::thread::Builder::new()
        .name("koshi-forward-sigint".to_string())
        .spawn(move || {
            if sigint_signals.forever().next().is_some() {
                sigint_wait_for_thread.signal();
            }
        })
        .map_err(|spawn_error| CliError::IpcUnavailable {
            detail: format!("could not watch for Ctrl+C: {spawn_error}"),
        })?;
    Ok(())
}

/// The Ctrl+C wait the Windows console handler records on.
#[cfg(windows)]
static WATCHED_SIGINT_WAIT: std::sync::OnceLock<Arc<SigintWait>> = std::sync::OnceLock::new();

/// Record Ctrl+C on the watched wait. The console system runs this
/// handler on a thread of its own, so it may lock and signal.
///
/// # Errors
/// [`CliError::IpcUnavailable`] when the watch cannot be installed.
#[cfg(windows)]
fn watch_for_sigint(sigint_wait: &Arc<SigintWait>) -> Result<(), CliError> {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    if WATCHED_SIGINT_WAIT.set(Arc::clone(sigint_wait)).is_err() {
        return Err(CliError::IpcUnavailable {
            detail: "a Ctrl+C watch is already installed".to_string(),
        });
    }
    // SAFETY: `handle_sigint_control_event` has the signature
    // `SetConsoleCtrlHandler` calls, and stays loaded for the whole process.
    let is_added = unsafe { SetConsoleCtrlHandler(Some(handle_sigint_control_event), 1) };
    if is_added == 0 {
        return Err(CliError::IpcUnavailable {
            detail: format!(
                "could not watch for Ctrl+C: {}",
                std::io::Error::last_os_error()
            ),
        });
    }
    Ok(())
}

/// Record a Ctrl+C or Ctrl+Break on the watched wait, on the console
/// system's own thread.
#[cfg(windows)]
unsafe extern "system" fn handle_sigint_control_event(control_event: u32) -> i32 {
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT};
    if control_event != CTRL_C_EVENT && control_event != CTRL_BREAK_EVENT {
        return 0;
    }
    match WATCHED_SIGINT_WAIT.get() {
        Some(sigint_wait) => {
            sigint_wait.signal();
            1
        }
        None => 0,
    }
}
