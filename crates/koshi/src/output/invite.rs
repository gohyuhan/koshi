//! Renderers for the `koshi invite` answers: the lines around a code, the lines of
//! an invite for a Tailscale device, and the line a cancel prints.

use koshi_core::text::{format_counted_noun, sanitize_reported_text};
use koshi_ipc::remote_invites::INVITE_LIFETIME_DURATION;
use koshi_ipc::router::{InvitedTailscaleDevice, DEFAULT_REMOTE_LISTEN_PORT};

use super::ConnectTarget;
use crate::cli::{format_duration_argument, Expiry};
use koshi_core::command_target::SessionReference;

/// The line above the code: what its holder can do on the machine named
/// `host_name`, or on `this machine` for `None`. An invite for the whole
/// machine, with no `session_reference`, adds `, also when no session runs
/// there`.
#[must_use]
pub fn render_invite_warning(
    host_name: Option<&str>,
    session_reference: Option<&SessionReference>,
) -> String {
    format!(
        "Anyone with this code can run anything you can on {}{}.\n",
        host_name.unwrap_or("this machine"),
        format_reach_note(session_reference)
    )
}

/// What an invite adds to its reach line: nothing for one session, and that the
/// holder can also start a session for the whole machine.
fn format_reach_note(session_reference: Option<&SessionReference>) -> &'static str {
    match session_reference {
        Some(_) => "",
        None => ", also when no session runs there",
    }
}

/// The lines below the code: what to do with it, how long it works, which
/// session it reaches when `session_reference` names one, and how long the
/// device keeps access.
///
/// Example: `None` and [`Expiry::After`] 24 hours render:
///
/// ```text
/// On the other machine, run `koshi join --invite` and paste this code.
/// It works once, for 10 minutes. Cancel it with `koshi invite --cancel`.
/// The device then keeps access for 1d, or until `koshi invite --revoke` stops it. `koshi invite --list` names it.
/// For a device of your own, add `--expires never`: its access then has no end.
/// ```
#[must_use]
pub fn render_invite_steps(
    session_reference: Option<&SessionReference>,
    grant_expiry: Expiry,
) -> String {
    format!(
        "On the other machine, run `koshi join --invite` and paste this code.\n\
         It works once, for {} minutes. Cancel it with `koshi invite --cancel`.\n{}",
        INVITE_LIFETIME_DURATION.as_secs() / 60,
        render_access_lines(session_reference, grant_expiry)
    )
}

/// The lines for an invite that `invited_device` collects through the port that
/// `connect_target` describes: who gets in, what to run on the device, which
/// session it reaches when `session_reference` names one, and how long the device
/// keeps access.
///
/// Example: the `laptop` of `bob@example.com`, port 7654 of `desk`, no session
/// and [`Expiry::After`] 24 hours render:
///
/// ```text
/// This invite is for laptop, a device of bob@example.com. It can run anything you can on desk, also when no session runs there.
/// On laptop, run `koshi join --remote desk` within 10 minutes. Cancel the invite with `koshi invite --cancel`.
/// The device then keeps access for 1d, or until `koshi invite --revoke` stops it. `koshi invite --list` names it.
/// For a device of your own, add `--expires never`: its access then has no end.
/// ```
#[must_use]
pub fn render_tailscale_invite(
    invited_device: &InvitedTailscaleDevice,
    connect_target: &ConnectTarget,
    session_reference: Option<&SessionReference>,
    grant_expiry: Expiry,
) -> String {
    let device_name = sanitize_reported_text(&invited_device.device_name);
    let owner_note = match &invited_device.owner_login_name {
        Some(owner_login_name) => {
            format!(", a device of {}", sanitize_reported_text(owner_login_name))
        }
        None => String::new(),
    };
    let machine_name = match &connect_target.host_name {
        Some(host_name) => sanitize_reported_text(host_name),
        None => "this machine".to_string(),
    };
    let server_name = sanitize_reported_text(&invited_device.server_name);
    let server_reference = match connect_target.remote_listen_address.port() {
        DEFAULT_REMOTE_LISTEN_PORT => server_name,
        port => format!("{server_name}:{port}"),
    };
    format!(
        "This invite is for {device_name}{owner_note}. It can run anything you can on \
         {machine_name}{}.\n\
         On {device_name}, run `koshi join --remote {server_reference}` within {} minutes. Cancel \
         the invite with `koshi invite --cancel`.\n{}",
        format_reach_note(session_reference),
        INVITE_LIFETIME_DURATION.as_secs() / 60,
        render_access_lines(session_reference, grant_expiry)
    )
}

/// The lines on the access that an invite gives: which session it reaches, when
/// `session_reference` names one, how long the device keeps it, and how to give
/// access with no end when it has one.
fn render_access_lines(
    session_reference: Option<&SessionReference>,
    grant_expiry: Expiry,
) -> String {
    let session_line = match session_reference {
        Some(session_reference) => format!(
            "It reaches session {} only.\n",
            sanitize_reported_text(&session_reference.to_string())
        ),
        None => String::new(),
    };
    let (access_end, no_end_line) = match grant_expiry {
        Expiry::After(expiration_duration) => (
            format!(
                "for {}, or until `koshi invite --revoke` stops it",
                format_duration_argument(expiration_duration)
            ),
            "For a device of your own, add `--expires never`: its access then has no end.\n",
        ),
        Expiry::Never => ("until `koshi invite --revoke` stops it".to_string(), ""),
    };
    format!(
        "{session_line}The device then keeps access {access_end}. `koshi invite --list` names \
         it.\n{no_end_line}"
    )
}

/// The line `koshi invite --cancel` prints: `2 invites were cancelled.`, or `no
/// invite was waiting.` for 0.
#[must_use]
pub fn render_cancelled_invites(cancelled_invite_count: usize) -> String {
    match cancelled_invite_count {
        0 => "no invite was waiting.\n".to_string(),
        1 => "1 invite was cancelled.\n".to_string(),
        _ => format!(
            "{} were cancelled.\n",
            format_counted_noun(cancelled_invite_count, "invite", "invites")
        ),
    }
}
