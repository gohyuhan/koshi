//! Renderers for the `koshi invite` answers: the lines around a code, the lines of
//! an invite for a Tailscale device, the line a cancel prints, and the QR code of
//! `koshi invite --qr`, as text and as a picture.

use koshi_core::geometry::Size;
use koshi_core::text::{format_counted_noun, sanitize_reported_text};
use koshi_ipc::remote_invites::INVITE_LIFETIME_DURATION;
use koshi_ipc::router::{InvitedTailscaleDevice, DEFAULT_REMOTE_LISTEN_PORT};
use qrcodegen::{QrCode, QrCodeEcc};

use super::ConnectTarget;
use crate::cli::{format_duration_argument, Expiry};
use koshi_core::command_target::SessionReference;

mod qr_picture;

pub use qr_picture::render_invite_qr_picture;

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

/// The empty modules on each side of a QR code.
const QR_QUIET_ZONE_MODULE_COUNT: i32 = 4;

/// Starts each line of a QR code: black (256-color index `16`) on white
/// (index `231`).
const QR_LINE_COLORS: &str = "\x1b[38;5;16;48;5;231m";

/// What standard error shows a drawing on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorScreen {
    /// Standard error is a file or a pipe.
    NotATerminal,
    /// A terminal that gives no size, or that takes no color sequences.
    Undrawable,
    /// A terminal with this many columns and rows.
    Sized(Size),
}

/// What `koshi invite --qr` writes to standard error for `invite_code_text`: the
/// QR code, or one line that says why none is drawn.
///
/// The QR code holds `invite_code_text` as it is, at error correction level L or
/// higher in the smallest version that holds it. Each line of the drawing is
/// black on white by 256-color index, holds two rows of modules as half blocks,
/// and ends with the colors reset. A quiet zone of 4 modules surrounds the code.
/// A code of 41 modules draws as 49 columns by 25 rows.
///
/// The drawing is whole or not there: `error_screen` needs the columns of the
/// drawing, and one row more than the drawing for the cursor below it.
///
/// # Panics
/// When `invite_code_text` is longer than a QR code holds, 2953 bytes.
#[must_use]
pub fn render_invite_qr_code(invite_code_text: &str, error_screen: ErrorScreen) -> String {
    let screen_size = match error_screen {
        ErrorScreen::NotATerminal => {
            return "no QR code: standard error is not a terminal.\n".to_string()
        }
        ErrorScreen::Undrawable => {
            return "no QR code: koshi cannot draw one on this terminal.\n".to_string()
        }
        ErrorScreen::Sized(screen_size) => screen_size,
    };
    // A code that `koshi invite` makes is 1129 bytes at most.
    let qr_code = QrCode::encode_text(invite_code_text, QrCodeEcc::Low)
        .expect("an invite code fits in a QR code");
    let first_module = -QR_QUIET_ZONE_MODULE_COUNT;
    let end_module = qr_code.size() + QR_QUIET_ZONE_MODULE_COUNT;
    // A QR code has 177 modules a side at most.
    let needed_size = Size {
        column_count: (end_module - first_module) as u16,
        row_count: ((end_module - first_module + 1) / 2 + 1) as u16,
    };
    if screen_size.column_count < needed_size.column_count
        || screen_size.row_count < needed_size.row_count
    {
        return format!(
            "no QR code: it needs a terminal of {}x{}, and this one is {}x{}. The code above \
             still works.\n",
            needed_size.column_count,
            needed_size.row_count,
            screen_size.column_count,
            screen_size.row_count
        );
    }
    let mut drawing = String::new();
    for top_module_row in (first_module..end_module).step_by(2) {
        drawing.push_str(QR_LINE_COLORS);
        for module_column in first_module..end_module {
            // `get_module` gives `false`, a light module, outside the code.
            let is_top_dark = qr_code.get_module(module_column, top_module_row);
            let is_bottom_dark = qr_code.get_module(module_column, top_module_row + 1);
            drawing.push(match (is_top_dark, is_bottom_dark) {
                (false, false) => ' ',
                (true, false) => '\u{2580}',
                (false, true) => '\u{2584}',
                (true, true) => '\u{2588}',
            });
        }
        drawing.push_str("\x1b[0m\n");
    }
    drawing
}
