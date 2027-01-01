//! The `koshi invite` command: print one code that lets one device in, cancel
//! the codes that no device has used, list the grants this machine has made, and
//! stop the grants of one name.
//!
//! A run outside every pane is never refused, the revoke that cuts a live
//! connection included. A run in a pane is refused while any client is attached
//! to that pane's session from another machine.
//!
//! A run that prints a code first opens the port that other machines connect to,
//! after one question when `koshi.kdl` names no address. It then asks the router for
//! an invite and puts its one-time secret, the certificate fingerprint of the open
//! port and the addresses of this machine in the code ([`InviteCode`](koshi_ipc::invite_code::InviteCode)). When the port
//! does not open, or no address reaches this machine from another one, no invite
//! is made.
//!
//! The code goes to standard output, and every other line to standard error:
//! `koshi invite | pbcopy` copies the code alone. `koshi invite --qr` also draws
//! the code as a QR code on standard error: a picture with the koshi logo on a
//! terminal that shows pictures, and text on every other terminal.
//!
//! `koshi invite --tailscale` makes an invite for one Tailscale device and prints
//! no code: the device collects the invite over the network. The router finds the
//! device before the port opens, and the port must be open on a Tailscale address
//! of this machine.

use std::io::{self, IsTerminal, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use koshi_core::geometry::Size;
use koshi_core::text::{format_counted_noun, is_shareable_host_name, sanitize_reported_text};
use koshi_ipc::invite_addresses::{list_invite_addresses, ListedInviteAddresses};
use koshi_ipc::invite_code::InviteCode;
use koshi_ipc::remote_invites::clean_device_name;
use koshi_ipc::remote_tokens::TokenScope;
use koshi_ipc::router::{InvitedTailscaleDevice, RouterRequestKind, RouterResult};
use koshi_link::error::CliError;
use koshi_link::in_session::InSessionContext;
use koshi_link::{ipc_client, router_client};

use crate::cli::{Expiry, OutputFormat};
use crate::output::{self, ConnectTarget, ErrorScreen, RemoteReady};
use crate::{prompt, remote_access};
use koshi_core::command_target::SessionReference;

#[cfg(test)]
pub(crate) mod tests;

/// An invite that waits, ready to print.
#[derive(Debug, PartialEq, Eq)]
struct PreparedInvite {
    /// The text of the code.
    invite_code_text: String,
    /// The host name in the code, or `None` when it holds none.
    host_name: Option<String>,
}

/// Make one invite and print its code.
///
/// `invited_identity` names the grant the invite turns into; `None` takes the
/// name of the device. `session_reference` narrows the grant to one session.
/// `grant_expiry` counts from the use of the invite. `should_draw_qr` also draws
/// the code as a QR code on standard error, below every other line
/// ([`output::render_invite_qr_code`]). `in_session_context` is the
/// pane this koshi runs in, or `None` outside every pane. `config_directory` holds
/// the `koshi.kdl` this koshi reads, or `None` when there is none.
///
/// # Errors
/// [`CliError::CommandRejected`] in a pane that someone on another machine sees,
/// and [`CliError::SessionNotFound`] for a session that is not running.
/// [`CliError::Runtime`] when the port stays closed, when no other
/// machine can reach it, when the router refuses the invite, and when the code
/// cannot be printed.
pub fn run_create_invite(
    invited_identity: Option<&str>,
    session_reference: Option<&SessionReference>,
    grant_expiry: Expiry,
    should_draw_qr: bool,
    in_session_context: Option<&InSessionContext>,
    config_directory: Option<&Path>,
) -> Result<(), CliError> {
    let runtime_directory = ipc_client::resolve_runtime_directory()?;
    remote_access::refuse_in_watched_pane(in_session_context, &runtime_directory, "koshi invite")?;
    let token_scope = remote_access::resolve_token_scope(&runtime_directory, session_reference)?
        .unwrap_or(TokenScope::HostWide);
    let remote_ready = remote_access::open_remote_access(&runtime_directory, config_directory)?;
    let prepared_invite = prepare_invite(
        invited_identity,
        token_scope,
        grant_expiry,
        remote_ready,
        |port_notes| eprint!("{port_notes}"),
        |router_request_kind| {
            router_client::submit_router_request(&runtime_directory, router_request_kind)
        },
    )?;
    eprint!(
        "{}",
        output::render_invite_warning(prepared_invite.host_name.as_deref(), session_reference)
    );
    let mut code_writer = io::stdout();
    writeln!(code_writer, "{}", prepared_invite.invite_code_text)
        .and_then(|()| code_writer.flush())
        .map_err(|write_error| CliError::Runtime {
            detail: format!(
                "the code could not be printed: {write_error}. Run `koshi invite --cancel` to end it"
            ),
        })?;
    eprint!(
        "{}",
        output::render_invite_steps(session_reference, grant_expiry)
    );
    if should_draw_qr {
        print_qr_code(&prepared_invite.invite_code_text);
    }
    Ok(())
}

/// Draw the QR code of `invite_code_text` on standard error: the picture of
/// [`draw_qr_picture`], or else what [`output::render_invite_qr_code`] gives for
/// the terminal that standard error writes to.
#[cfg(unix)]
fn print_qr_code(invite_code_text: &str) {
    let error_screen = if !io::stderr().is_terminal() {
        ErrorScreen::NotATerminal
    } else {
        match rustix::termios::tcgetwinsize(io::stderr()) {
            Ok(window_size) if window_size.ws_col > 0 && window_size.ws_row > 0 => {
                ErrorScreen::Sized(Size {
                    column_count: window_size.ws_col,
                    row_count: window_size.ws_row,
                })
            }
            _ => ErrorScreen::Undrawable,
        }
    };
    if let ErrorScreen::Sized(screen_size) = error_screen {
        if draw_qr_picture(invite_code_text, screen_size) {
            return;
        }
    }
    eprint!(
        "{}",
        output::render_invite_qr_code(invite_code_text, error_screen)
    );
}

/// Draw the QR code of `invite_code_text` as a picture on standard error, when
/// the terminal shows pictures ([`koshi_client::probe_terminal_pictures`]) and
/// the picture of [`output::render_invite_qr_picture`] fits `screen_size` with
/// one row left for the cursor. Returns whether the picture went out. A failed
/// write is not reported: standard error is where it would go.
fn draw_qr_picture(invite_code_text: &str, screen_size: Size) -> bool {
    let Some(terminal_pictures) = koshi_client::probe_terminal_pictures() else {
        return false;
    };
    let (maximum_pixel_width, maximum_pixel_height) = terminal_pictures
        .compute_maximum_picture_size(
            screen_size.column_count,
            screen_size.row_count.saturating_sub(1),
        );
    let Some(picture) = output::render_invite_qr_picture(
        invite_code_text,
        maximum_pixel_width,
        maximum_pixel_height,
        terminal_pictures.get_cell_size(),
    ) else {
        return false;
    };
    let Ok(picture_bytes) = terminal_pictures.encode_picture(picture) else {
        return false;
    };
    let mut error_writer = io::stderr();
    let _ = error_writer
        .write_all(&picture_bytes)
        .and_then(|()| error_writer.flush());
    true
}

/// Draw the QR code of `invite_code_text` on standard error: the picture of
/// [`draw_qr_picture`], or else what [`output::render_invite_qr_code`] gives for
/// the console that standard error writes to. The console reads color and
/// picture sequences while the drawing is written, and gets its mode back
/// after it. A console that gives no size or takes no color sequences
/// is [`ErrorScreen::Undrawable`].
#[cfg(windows)]
fn print_qr_code(invite_code_text: &str) {
    use windows_sys::Win32::System::Console::{
        GetConsoleMode, GetConsoleScreenBufferInfo, GetStdHandle, SetConsoleMode,
        CONSOLE_SCREEN_BUFFER_INFO, ENABLE_PROCESSED_OUTPUT, ENABLE_VIRTUAL_TERMINAL_PROCESSING,
        STD_ERROR_HANDLE,
    };

    // SAFETY: `GetStdHandle` reads no memory of this process.
    let error_handle = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
    let mut console_mode = 0;
    // SAFETY: `console_mode` is a writable `u32`. A handle that is no console
    // fails the call.
    let has_console_mode = unsafe { GetConsoleMode(error_handle, &mut console_mode) } != 0;
    let is_color_console = has_console_mode
        // SAFETY: the call reads no memory of this process.
        && unsafe {
            SetConsoleMode(
                error_handle,
                console_mode | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING,
            )
        } != 0;
    let mut screen_buffer_info = CONSOLE_SCREEN_BUFFER_INFO::default();
    // SAFETY: `screen_buffer_info` is a writable `CONSOLE_SCREEN_BUFFER_INFO`.
    let has_window =
        unsafe { GetConsoleScreenBufferInfo(error_handle, &mut screen_buffer_info) } != 0;
    let window = screen_buffer_info.srWindow;
    let error_screen = if !io::stderr().is_terminal() {
        ErrorScreen::NotATerminal
    } else if is_color_console && has_window {
        ErrorScreen::Sized(Size {
            column_count: u16::try_from(i32::from(window.Right) - i32::from(window.Left) + 1)
                .unwrap_or(0),
            row_count: u16::try_from(i32::from(window.Bottom) - i32::from(window.Top) + 1)
                .unwrap_or(0),
        })
    } else {
        ErrorScreen::Undrawable
    };
    let is_picture_drawn = match error_screen {
        ErrorScreen::Sized(screen_size) => draw_qr_picture(invite_code_text, screen_size),
        ErrorScreen::NotATerminal | ErrorScreen::Undrawable => false,
    };
    if !is_picture_drawn {
        eprint!(
            "{}",
            output::render_invite_qr_code(invite_code_text, error_screen)
        );
    }
    if is_color_console {
        // SAFETY: the call reads no memory of this process. A console that
        // refuses its own earlier mode keeps reading color sequences.
        unsafe { SetConsoleMode(error_handle, console_mode) };
    }
}

/// Make one invite for the Tailscale device `device_word` names, and print what to
/// run on that device. No code is made.
///
/// `device_word` is a machine name, a whole DNS name or a Tailscale address.
/// `invited_identity` names the grant the invite turns into; `None` takes the
/// name of the device. The other parameters are as in [`run_create_invite`].
///
/// # Errors
/// As [`run_create_invite`], and [`CliError::Runtime`] when the router finds no
/// device that may be used, before the port opens, and when the port is not open
/// on a Tailscale address of this machine.
pub fn run_create_tailscale_invite(
    device_word: &str,
    invited_identity: Option<&str>,
    session_reference: Option<&SessionReference>,
    grant_expiry: Expiry,
    in_session_context: Option<&InSessionContext>,
    config_directory: Option<&Path>,
) -> Result<(), CliError> {
    let runtime_directory = ipc_client::resolve_runtime_directory()?;
    remote_access::refuse_in_watched_pane(in_session_context, &runtime_directory, "koshi invite")?;
    let token_scope = remote_access::resolve_token_scope(&runtime_directory, session_reference)?
        .unwrap_or(TokenScope::HostWide);
    let invited_device = match router_client::submit_router_request(
        &runtime_directory,
        RouterRequestKind::FindTailscaleDevice {
            device_word: device_word.to_string(),
        },
    )? {
        RouterResult::TailscaleDeviceFound(invited_device) => invited_device,
        unexpected_router_result => {
            return Err(remote_access::build_router_refusal(
                &unexpected_router_result,
            ))
        }
    };
    let remote_ready = remote_access::open_remote_access(&runtime_directory, config_directory)?;
    let connect_target = prepare_tailscale_invite(
        invited_identity,
        token_scope,
        grant_expiry,
        &invited_device,
        remote_ready,
        |port_notes| eprint!("{port_notes}"),
        |router_request_kind| {
            router_client::submit_router_request(&runtime_directory, router_request_kind)
        },
    )?;
    print!(
        "{}",
        output::render_tailscale_invite(
            &invited_device,
            &connect_target,
            session_reference,
            grant_expiry
        )
    );
    Ok(())
}

/// Cancel every invite that no device has used, and print how many there were.
///
/// # Errors
/// [`CliError::CommandRejected`] in a pane that someone on another machine sees,
/// and [`CliError::Runtime`] with the router's refusal.
pub fn run_cancel_invites(in_session_context: Option<&InSessionContext>) -> Result<(), CliError> {
    let runtime_directory = ipc_client::resolve_runtime_directory()?;
    remote_access::refuse_in_watched_pane(in_session_context, &runtime_directory, "koshi invite")?;
    match router_client::submit_router_request(
        &runtime_directory,
        RouterRequestKind::CancelInvites,
    )? {
        RouterResult::InvitesCancelled {
            cancelled_invite_count,
        } => {
            print!(
                "{}",
                output::render_cancelled_invites(cancelled_invite_count)
            );
            Ok(())
        }
        unexpected_router_result => Err(remote_access::build_router_refusal(
            &unexpected_router_result,
        )),
    }
}

/// Print every grant this machine has made, or, with `session_reference`, the
/// ones that reach that session, a host-wide grant included.
///
/// # Errors
/// [`CliError::CommandRejected`] in a pane that someone on another machine sees,
/// [`CliError::SessionNotFound`] for a session that is not running, and
/// [`CliError::Runtime`] with the router's refusal.
pub fn run_list_grants(
    session_reference: Option<&SessionReference>,
    output_format: OutputFormat,
    in_session_context: Option<&InSessionContext>,
) -> Result<(), CliError> {
    let runtime_directory = ipc_client::resolve_runtime_directory()?;
    remote_access::refuse_in_watched_pane(in_session_context, &runtime_directory, "koshi invite")?;
    let token_scope = remote_access::resolve_token_scope(&runtime_directory, session_reference)?;
    match router_client::submit_router_request(
        &runtime_directory,
        RouterRequestKind::ListTokens { scope: token_scope },
    )? {
        RouterResult::Tokens(token_entries) => {
            print!(
                "{}",
                output::render_grant_list(&token_entries, output_format)
            );
            Ok(())
        }
        unexpected_router_result => Err(remote_access::build_router_refusal(
            &unexpected_router_result,
        )),
    }
}

/// Stop the grants of `revoked_identity`, or, with `session_reference`, the one
/// on that session, and print what stopped.
///
/// A name that also holds a host-wide grant, with `session_reference` given, is
/// asked about first: a yes stops both grants, and a no stops neither.
///
/// # Errors
/// [`CliError::CommandRejected`] in a pane that someone on another machine sees,
/// [`CliError::SessionNotFound`] for a session that is not running, and
/// [`CliError::Runtime`] with the router's refusal.
pub fn run_revoke_grants(
    revoked_identity: &str,
    session_reference: Option<&SessionReference>,
    in_session_context: Option<&InSessionContext>,
) -> Result<(), CliError> {
    let runtime_directory = ipc_client::resolve_runtime_directory()?;
    remote_access::refuse_in_watched_pane(in_session_context, &runtime_directory, "koshi invite")?;
    let token_scope = remote_access::resolve_token_scope(&runtime_directory, session_reference)?;
    remote_access::revoke_grants(
        revoked_identity,
        token_scope.as_ref(),
        prompt::read_yes_answer,
        |router_request_kind| {
            router_client::submit_router_request(&runtime_directory, router_request_kind)
        },
    )
}

/// Ask the router for an invite and build its code, for the port that
/// `remote_ready` describes. A port that stayed open on another address than
/// `koshi.kdl` names is used, and a note says so.
///
/// `report_port_notes` gets what the person has to know about the open port and
/// the addresses, in whole lines. The notes about the port arrive also when no
/// code can be made. `request_router` carries one control-plane request to the
/// router and hands back its answer. It is not called when no code can be made.
///
/// # Errors
/// As [`run_create_invite`] states.
fn prepare_invite(
    invited_identity: Option<&str>,
    token_scope: TokenScope,
    grant_expiry: Expiry,
    remote_ready: RemoteReady,
    mut report_port_notes: impl FnMut(&str),
    request_router: impl FnOnce(RouterRequestKind) -> Result<RouterResult, CliError>,
) -> Result<PreparedInvite, CliError> {
    let connect_target = resolve_connect_target(remote_ready, &mut report_port_notes)?;
    let host_name = connect_target
        .host_name
        .clone()
        .filter(|host_name| is_shareable_host_name(host_name));
    let ListedInviteAddresses {
        invite_addresses,
        left_out_address_count,
    } = list_invite_addresses(
        connect_target.remote_listen_address,
        connect_target
            .host_addresses
            .iter()
            .map(|host_address| host_address.ip_address),
        host_name.as_deref(),
    )
    .map_err(|address_error| CliError::Runtime {
        detail: address_error.to_string(),
    })?;
    if left_out_address_count > 0 {
        report_port_notes(&format!(
            "the code has no room for {} of this machine. If the other machine cannot connect, set \
             remote-listen in koshi.kdl to the address it can reach, then run `koshi invite` \
             again.\n",
            format_counted_noun(
                left_out_address_count,
                "network address",
                "network addresses"
            )
        ));
    }

    let router_request_kind = RouterRequestKind::CreateInvite {
        invited_identity: invited_identity.map(str::to_string),
        scope: token_scope,
        expires_in: get_grant_lifetime_duration(grant_expiry),
        tailscale_node_id: None,
    };
    let invite_secret = match request_router(router_request_kind)? {
        RouterResult::InviteCreated { invite_secret } => invite_secret,
        unexpected_router_result => {
            return Err(remote_access::build_router_refusal(
                &unexpected_router_result,
            ))
        }
    };
    let invite_code_text = InviteCode {
        certificate_fingerprint: connect_target.certificate_fingerprint,
        invite_secret,
        port: connect_target.remote_listen_address.port(),
        host_name: host_name.clone(),
        invite_addresses,
    }
    .format_invite_code()
    .map_err(|invite_code_error| CliError::Runtime {
        detail: invite_code_error.to_string(),
    })?;
    Ok(PreparedInvite {
        invite_code_text,
        host_name,
    })
}

/// Ask the router for an invite for `invited_device`, for the port that
/// `remote_ready` describes, and give that port. The parameters are as in
/// [`prepare_invite`].
///
/// Without `invited_identity`, the grant takes the name of the device, as
/// [`clean_device_name`] gives it.
///
/// # Errors
/// As [`run_create_tailscale_invite`] states.
fn prepare_tailscale_invite(
    invited_identity: Option<&str>,
    token_scope: TokenScope,
    grant_expiry: Expiry,
    invited_device: &InvitedTailscaleDevice,
    remote_ready: RemoteReady,
    mut report_port_notes: impl FnMut(&str),
    request_router: impl FnOnce(RouterRequestKind) -> Result<RouterResult, CliError>,
) -> Result<ConnectTarget, CliError> {
    let connect_target = resolve_connect_target(remote_ready, &mut report_port_notes)?;
    refuse_port_outside_tailscale(connect_target.remote_listen_address, invited_device)?;
    let router_request_kind = RouterRequestKind::CreateInvite {
        invited_identity: Some(invited_identity.map_or_else(
            || clean_device_name(&invited_device.device_name),
            str::to_string,
        )),
        scope: token_scope,
        expires_in: get_grant_lifetime_duration(grant_expiry),
        tailscale_node_id: Some(invited_device.tailscale_node_id.clone()),
    };
    match request_router(router_request_kind)? {
        // The device gets a new secret when it collects the invite.
        RouterResult::InviteCreated { .. } => Ok(connect_target),
        unexpected_router_result => Err(remote_access::build_router_refusal(
            &unexpected_router_result,
        )),
    }
}

/// Refuse a port that `invited_device` cannot reach through Tailscale: it is open
/// neither on a Tailscale address of this machine, nor on every address of a
/// family in which this machine has a Tailscale address.
///
/// # Errors
/// [`CliError::Runtime`] naming the `remote-listen` values that work.
fn refuse_port_outside_tailscale(
    remote_listen_address: SocketAddr,
    invited_device: &InvitedTailscaleDevice,
) -> Result<(), CliError> {
    let listen_ip_address = remote_listen_address.ip().to_canonical();
    let is_open_on_tailscale =
        invited_device
            .server_ip_addresses
            .iter()
            .any(|tailscale_ip_address| {
                *tailscale_ip_address == listen_ip_address
                    || (listen_ip_address.is_unspecified()
                        && tailscale_ip_address.is_ipv4() == listen_ip_address.is_ipv4())
            });
    if is_open_on_tailscale {
        return Ok(());
    }
    let port = remote_listen_address.port();
    let named_addresses: String = invited_device
        .server_ip_addresses
        .iter()
        .map(|tailscale_ip_address| format!("{} or ", SocketAddr::new(*tailscale_ip_address, port)))
        .collect();
    Err(CliError::Runtime {
        detail: format!(
            "the router listens on {remote_listen_address}, which is not a Tailscale address of \
             this machine. Set remote-listen in koshi.kdl to {named_addresses}0.0.0.0:{port}, then \
             run this command again"
        ),
    })
}

/// How long a grant with `grant_expiry` works, or `None` when it never ends.
fn get_grant_lifetime_duration(grant_expiry: Expiry) -> Option<Duration> {
    match grant_expiry {
        Expiry::After(expiration_duration) => Some(expiration_duration),
        Expiry::Never => None,
    }
}

/// The open port that `remote_ready` describes, one that stayed open on another
/// address than `koshi.kdl` names included. `report_port_notes` gets what the
/// person has to know about it, in whole lines.
///
/// # Errors
/// [`CliError::Runtime`] when no port is open.
fn resolve_connect_target(
    remote_ready: RemoteReady,
    report_port_notes: &mut impl FnMut(&str),
) -> Result<ConnectTarget, CliError> {
    match remote_ready {
        RemoteReady::On {
            connect_target,
            remote_listen_notes,
        } => {
            report_port_notes(&output::render_remote_listen_notes(
                &remote_listen_notes,
                connect_target.remote_listen_address,
            ));
            Ok(connect_target)
        }
        RemoteReady::Blocked {
            open_refusal,
            connect_target: Some(connect_target),
            ..
        } => {
            report_port_notes(&format!(
                "the port did not move: {}. It is still open on {}.\n",
                sanitize_reported_text(&open_refusal),
                connect_target.remote_listen_address
            ));
            Ok(connect_target)
        }
        RemoteReady::Blocked {
            is_remote_access_enabled,
            open_refusal,
            connect_target: None,
        } => Err(build_closed_port_error(&output::render_port_refusal(
            is_remote_access_enabled,
            &open_refusal,
        ))),
        RemoteReady::NoTerminal {
            router_config_file_path,
        } => Err(build_closed_port_error(
            &output::render_missing_listen_address(router_config_file_path.as_deref()),
        )),
        RemoteReady::Off => Err(build_closed_port_error(
            "the port stays closed. Run `koshi invite` to open it.",
        )),
    }
}

/// The failure of an invite whose port is not open. `closed_port_reason` says
/// why in whole sentences.
fn build_closed_port_error(closed_port_reason: &str) -> CliError {
    CliError::Runtime {
        detail: format!("{closed_port_reason} No invite was made."),
    }
}
