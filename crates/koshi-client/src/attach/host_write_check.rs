//! The check of the bytes a session asks this terminal to write verbatim
//! (`SessionEvent::HostWrite`). A session relays a program's desktop
//! notification, and the withdrawal of one, in exactly these shapes:
//!
//! - `ESC ] 9 ; <body> ESC \`, where the body names no ConEmu subcommand
//!   ([`names_conemu_osc9_subcommand`])
//! - `ESC ] 777 ; notify ; <title> ; <body> ESC \`
//! - `ESC ] 99 ; i=<id> ; <title> ESC \`, `ESC ] 99 ; i=<id>:p=body ; <body> ESC \`,
//!   or the title sequence with `:d=0` after the id, then the body sequence
//! - `ESC ] 99 ; i=<id>:p=close ; ESC \` for a withdrawal
//!
//! `<id>` holds only ASCII letters, digits and `-`. A title and a body hold
//! no character that [`is_refused_character`] names. Any other bytes are no
//! relayed notification.
//!
//! Example: `ESC ] 52 ; c ; aGk= ESC \`, which sets the clipboard, is none of
//! these shapes.

use koshi_core::text::is_refused_character;
use koshi_terminal::state::names_conemu_osc9_subcommand;

#[cfg(test)]
mod tests;

/// What the bytes of one host write are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HostWriteKind {
    /// A program's desktop notification.
    Notification,
    /// The withdrawal of an `OSC 99` notification.
    Withdrawal,
}

/// The kind of `host_write_bytes`, as the module's list of shapes states, or
/// `None` for bytes of no such shape.
pub(super) fn find_host_write_kind(host_write_bytes: &[u8]) -> Option<HostWriteKind> {
    let host_write_text = std::str::from_utf8(host_write_bytes).ok()?;
    let osc_payloads = split_osc_payloads(host_write_text)?;
    match osc_payloads.as_slice() {
        [osc_payload] => find_single_payload_kind(osc_payload),
        [title_payload, body_payload] => {
            let (title_id, title_text) = split_osc99_payload(title_payload, ":d=0")?;
            let (body_id, body_text) = split_osc99_payload(body_payload, ":p=body")?;
            let is_pair =
                title_id == body_id && is_visible_text(title_text) && is_visible_text(body_text);
            is_pair.then_some(HostWriteKind::Notification)
        }
        _ => None,
    }
}

/// The kind of one `OSC` payload that stands alone, or `None`.
fn find_single_payload_kind(osc_payload: &str) -> Option<HostWriteKind> {
    if let Some(body_text) = osc_payload.strip_prefix("9;") {
        let is_notification =
            is_visible_text(body_text) && !names_conemu_osc9_subcommand(body_text.as_bytes());
        return is_notification.then_some(HostWriteKind::Notification);
    }
    if let Some(notify_text) = osc_payload.strip_prefix("777;notify;") {
        let (title_text, body_text) = notify_text.split_once(';')?;
        let is_shown_text = is_visible_text(title_text) && is_visible_text(body_text);
        return is_shown_text.then_some(HostWriteKind::Notification);
    }
    if let Some((_, closed_text)) = split_osc99_payload(osc_payload, ":p=close") {
        return closed_text.is_empty().then_some(HostWriteKind::Withdrawal);
    }
    let (_, shown_text) = split_osc99_payload(osc_payload, ":p=body")
        .or_else(|| split_osc99_payload(osc_payload, ""))?;
    is_visible_text(shown_text).then_some(HostWriteKind::Notification)
}

/// The payloads of `host_write_text` when it is one or more whole `OSC`
/// sequences, each `ESC ]` and its payload and `ESC \`, with nothing between
/// them. `None` for any other text, and for a payload that holds `ESC`.
fn split_osc_payloads(host_write_text: &str) -> Option<Vec<&str>> {
    let mut osc_payloads = Vec::new();
    let mut rest_text = host_write_text;
    while !rest_text.is_empty() {
        let after_start = rest_text.strip_prefix("\u{1b}]")?;
        let (osc_payload, after_end) = after_start.split_once("\u{1b}\\")?;
        if osc_payload.contains('\u{1b}') {
            return None;
        }
        osc_payloads.push(osc_payload);
        rest_text = after_end;
    }
    Some(osc_payloads)
}

/// The id and the text of the `OSC 99` payload `99;i=<id><id_suffix>;<text>`,
/// or `None` for any other payload. The id holds only ASCII letters, digits
/// and `-`, at least one.
///
/// Example: `99;i=koshi-1:p=body;done` with the suffix `:p=body` gives
/// `koshi-1` and `done`.
fn split_osc99_payload<'payload>(
    osc_payload: &'payload str,
    id_suffix: &str,
) -> Option<(&'payload str, &'payload str)> {
    let metadata_and_text = osc_payload.strip_prefix("99;i=")?;
    let (metadata_text, shown_text) = metadata_and_text.split_once(';')?;
    let relay_id = metadata_text.strip_suffix(id_suffix)?;
    let is_relay_id = !relay_id.is_empty()
        && relay_id
            .bytes()
            .all(|id_byte| id_byte.is_ascii_alphanumeric() || id_byte == b'-');
    is_relay_id.then_some((relay_id, shown_text))
}

/// Whether `shown_text` holds no character that [`is_refused_character`]
/// names.
fn is_visible_text(shown_text: &str) -> bool {
    !shown_text.chars().any(is_refused_character)
}
