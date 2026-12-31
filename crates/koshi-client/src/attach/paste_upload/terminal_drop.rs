//! The kitty drag-and-drop protocol (`OSC 72`) on the viewer side. The
//! viewer accepts drags of `text/uri-list` and `text/plain`, asks for the data
//! of a drop, and hands it on:
//!
//! - a `text/uri-list` whose every URI is a `file://` URL of this machine
//!   starts a flow over the files ([`PasteSource::TerminalDrop`]), and the drop
//!   ends when the flow ends;
//! - every other drop goes up as a paste of its text, and the drop ends at
//!   once. A URL is never fetched.
//!
//! Example: a drop of `/home/user/shot.png` reads
//! `ESC ] 72 ; t=M:x=3:y=4 ; text/uri-list text/plain ESC \`. The viewer asks
//! `ESC ] 72 ; t=r:x=1 ESC \`, reads `file:///home/user/shot.png`, uploads
//! the file and pastes its new path, then ends the drop with
//! `ESC ] 72 ; t=r:o=1 ESC \`.

use std::num::NonZeroU32;
use std::time::SystemTime;

use base64::engine::general_purpose::STANDARD_NO_PAD;
use base64::Engine;
use koshi_core::notification::NotificationSeverity;
use koshi_core::text::sanitize_reported_text;
use koshi_input::host::DragAndDropMessage;
use koshi_renderer::snapshot::MouseFrame;

use super::{PasteSource, PasteUpload};
use crate::attach::{HeldInput, Uplink};
use koshi_ipc::transfer::OsFamily;

use crate::paste_classifier::{find_pasted_paths, format_quoted_path, PastedPath, WordQuoting};
use crate::Client;

#[cfg(test)]
mod tests;

/// The MIME types the viewer takes from a drop, the one it prefers first.
pub(super) const ACCEPTED_DROP_MIME_TYPES: [&str; 2] = ["text/uri-list", "text/plain"];

/// The most base64 bytes the viewer reads from one drop: 1 MiB of data.
const MAX_DROP_BASE64_BYTE_COUNT: usize = 1_398_104;

/// Where the drop that the outer terminal reports stands.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) enum TerminalDropStep {
    /// No drop data is being read.
    #[default]
    Idle,
    /// The viewer asked for the data of a drop.
    Reading {
        /// The 1-based index, in the drop's MIME list, of the type asked for.
        mime_index: usize,
        /// Whether the type asked for is `text/uri-list`.
        is_uri_list: bool,
        /// The base64 bytes of the data read so far.
        drop_base64_bytes: Vec<u8>,
        /// The move count of the frame on the screen when the drop was read.
        painted_input_pane_moved_by_others_count: u64,
    },
}

/// What the viewer did with a drop, as the `o` key that ends it reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DropOperation {
    /// The viewer used the data: `o=1`.
    Copied,
    /// The viewer used no data: `o=0`.
    Cancelled,
}

/// The bytes of one drag-and-drop message to the outer terminal:
/// `ESC ] 72 ; <metadata_text> ESC \`, with `; <payload_text>` before the
/// `ESC \` when `payload_text` is not empty. Example: `t=r:x=1` and `` give
/// `ESC ] 72 ; t=r:x=1 ESC \`.
pub(super) fn format_drag_and_drop_message(metadata_text: &str, payload_text: &str) -> Vec<u8> {
    let mut message_bytes = format!("\x1b]72;{metadata_text}").into_bytes();
    if !payload_text.is_empty() {
        message_bytes.push(b';');
        message_bytes.extend_from_slice(payload_text.as_bytes());
    }
    message_bytes.extend_from_slice(b"\x1b\\");
    message_bytes
}

impl PasteUpload {
    /// Take the bytes queued for the outer terminal since the last call, oldest
    /// first. The attachment writes them to its terminal.
    pub(in crate::attach) fn take_host_reply_bytes(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.host_reply_bytes)
    }

    /// End the drop `paste_source` came from, reporting `drop_operation`:
    /// `t=r:o=1` or `t=r:o=0`. Queues nothing for any other source.
    pub(super) fn finish_terminal_drop(
        &mut self,
        paste_source: &PasteSource,
        drop_operation: DropOperation,
    ) {
        if matches!(paste_source, PasteSource::TerminalDrop { .. }) {
            self.queue_drop_end(drop_operation);
        }
    }

    /// End the drop the outer terminal reports with `t=r:o=0`, and stop
    /// reading its data.
    pub(in crate::attach) fn refuse_terminal_drop(&mut self) {
        self.terminal_drop_step = TerminalDropStep::Idle;
        self.queue_drop_end(DropOperation::Cancelled);
    }

    /// Queue the message that ends a drop with `drop_operation`.
    fn queue_drop_end(&mut self, drop_operation: DropOperation) {
        let metadata_text = match drop_operation {
            DropOperation::Copied => "t=r:o=1",
            DropOperation::Cancelled => "t=r:o=0",
        };
        self.host_reply_bytes
            .extend(format_drag_and_drop_message(metadata_text, ""));
    }
}

impl Uplink {
    /// Answer `drag_and_drop_message` from the outer terminal, read against the
    /// frame whose move count is `painted_input_pane_moved_by_others_count`:
    ///
    /// - `t=m` with a MIME list answers `t=m:o=1` with the offered types of
    ///   [`ACCEPTED_DROP_MIME_TYPES`], or `t=m:o=0` when none is offered. A
    ///   `t=m` with no MIME list, such as a move after the first or a drag that left,
    ///   needs no answer.
    /// - `t=M` asks for the data of the preferred type (`t=r:x=<index>`), or
    ///   ends the drop with `t=r:o=0` when the drop offers none.
    /// - `t=r` for the type asked for adds its base64 payload. The chunk
    ///   without `m=1` ends the data, which [`apply_dropped_data`] hands on.
    ///   Data past [`MAX_DROP_BASE64_BYTE_COUNT`] ends the drop with `t=r:o=0`
    ///   and a `Warning`.
    /// - `t=R` for the type asked for posts the `Warning` `Your terminal could
    ///   not hand over the drop: <error>`.
    ///
    /// Every other message, and a `t=r` or `t=R` for another request, changes
    /// nothing. `mouse_frame` names the session the card names.
    pub(in crate::attach) fn handle_terminal_drop_message(
        &mut self,
        client: &mut Client,
        drag_and_drop_message: DragAndDropMessage,
        painted_input_pane_moved_by_others_count: u64,
        mouse_frame: Option<&MouseFrame>,
    ) {
        match drag_and_drop_message.message_type {
            b'm' => {
                let offered_mime_list = String::from_utf8_lossy(&drag_and_drop_message.payload);
                if offered_mime_list.is_empty() {
                    return;
                }
                let accepted_mime_types: Vec<&str> = ACCEPTED_DROP_MIME_TYPES
                    .into_iter()
                    .filter(|accepted_mime_type| {
                        offered_mime_list.split(' ').any(|offered_mime_type| {
                            is_mime_type_of(offered_mime_type, accepted_mime_type)
                        })
                    })
                    .collect();
                let reply_bytes = if accepted_mime_types.is_empty() {
                    format_drag_and_drop_message("t=m:o=0", "")
                } else {
                    format_drag_and_drop_message("t=m:o=1", &accepted_mime_types.join(" "))
                };
                self.paste_upload.host_reply_bytes.extend(reply_bytes);
            }
            b'M' => {
                let offered_mime_list = String::from_utf8_lossy(&drag_and_drop_message.payload);
                let offered_mime_types: Vec<&str> = offered_mime_list.split(' ').collect();
                let chosen_mime_type =
                    ACCEPTED_DROP_MIME_TYPES
                        .into_iter()
                        .find_map(|accepted_mime_type| {
                            offered_mime_types
                                .iter()
                                .position(|offered_mime_type| {
                                    is_mime_type_of(offered_mime_type, accepted_mime_type)
                                })
                                .map(|offered_index| (offered_index, accepted_mime_type))
                        });
                let Some((offered_index, accepted_mime_type)) = chosen_mime_type else {
                    self.paste_upload.terminal_drop_step = TerminalDropStep::Idle;
                    self.paste_upload.queue_drop_end(DropOperation::Cancelled);
                    return;
                };
                let mime_index = offered_index + 1;
                self.paste_upload.terminal_drop_step = TerminalDropStep::Reading {
                    mime_index,
                    is_uri_list: accepted_mime_type == ACCEPTED_DROP_MIME_TYPES[0],
                    drop_base64_bytes: Vec::new(),
                    painted_input_pane_moved_by_others_count,
                };
                self.paste_upload
                    .host_reply_bytes
                    .extend(format_drag_and_drop_message(
                        &format!("t=r:x={mime_index}"),
                        "",
                    ));
            }
            b'r' => self.add_dropped_chunk(client, &drag_and_drop_message, mouse_frame),
            b'R' => {
                if !self.is_reading_drop_request(&drag_and_drop_message) {
                    return;
                }
                self.paste_upload.terminal_drop_step = TerminalDropStep::Idle;
                client.post_core_notification(
                    NotificationSeverity::Warning,
                    &format!(
                        "Your terminal could not hand over the drop: {}.",
                        sanitize_reported_text(&String::from_utf8_lossy(
                            &drag_and_drop_message.payload
                        ))
                    ),
                    NonZeroU32::MIN,
                    SystemTime::now(),
                );
            }
            _ => {}
        }
    }

    /// Whether `drag_and_drop_message` answers the request the viewer reads:
    /// its `x` is the index asked for, and it names no `y` or `Y`.
    fn is_reading_drop_request(&self, drag_and_drop_message: &DragAndDropMessage) -> bool {
        let TerminalDropStep::Reading { mime_index, .. } = &self.paste_upload.terminal_drop_step
        else {
            return false;
        };
        drag_and_drop_message
            .find_metadata_value(b'x')
            .and_then(|request_index| usize::try_from(request_index).ok())
            == Some(*mime_index)
            && drag_and_drop_message.find_metadata_value(b'y').is_none()
            && drag_and_drop_message.find_metadata_value(b'Y').is_none()
    }

    /// Add the base64 payload of the `t=r` chunk `drag_and_drop_message` to
    /// the drop being read, and hand the data on after the chunk without `m=1`.
    fn add_dropped_chunk(
        &mut self,
        client: &mut Client,
        drag_and_drop_message: &DragAndDropMessage,
        mouse_frame: Option<&MouseFrame>,
    ) {
        if !self.is_reading_drop_request(drag_and_drop_message) {
            return;
        }
        let TerminalDropStep::Reading {
            drop_base64_bytes, ..
        } = &mut self.paste_upload.terminal_drop_step
        else {
            return;
        };
        drop_base64_bytes.extend_from_slice(&drag_and_drop_message.payload);
        if drop_base64_bytes.len() > MAX_DROP_BASE64_BYTE_COUNT {
            self.paste_upload.terminal_drop_step = TerminalDropStep::Idle;
            self.paste_upload.queue_drop_end(DropOperation::Cancelled);
            client.post_core_notification(
                NotificationSeverity::Warning,
                "Nothing was pasted. The drop holds more than 1 MiB of names or text. Drop fewer files.",
                NonZeroU32::MIN,
                SystemTime::now(),
            );
            return;
        }
        if drag_and_drop_message.find_metadata_value(b'm') == Some(1) {
            return;
        }
        let TerminalDropStep::Reading {
            is_uri_list,
            drop_base64_bytes,
            painted_input_pane_moved_by_others_count,
            ..
        } = std::mem::take(&mut self.paste_upload.terminal_drop_step)
        else {
            return;
        };
        let unpadded_base64_bytes = drop_base64_bytes
            .strip_suffix(b"==")
            .or_else(|| drop_base64_bytes.strip_suffix(b"="))
            .unwrap_or(&drop_base64_bytes);
        let Ok(drop_bytes) = STANDARD_NO_PAD.decode(unpadded_base64_bytes) else {
            self.paste_upload.queue_drop_end(DropOperation::Cancelled);
            client.post_core_notification(
                NotificationSeverity::Warning,
                "Nothing was pasted. Your terminal handed over a drop that is not base64. Paste the path instead.",
                NonZeroU32::MIN,
                SystemTime::now(),
            );
            return;
        };
        self.apply_dropped_data(
            client,
            is_uri_list,
            &String::from_utf8_lossy(&drop_bytes),
            painted_input_pane_moved_by_others_count,
            mouse_frame,
        );
    }

    /// Hand on `drop_text`, the data of a drop:
    ///
    /// 1. A `text/uri-list` whose every URI is a `file://` URL of this machine,
    ///    with an upload destination, becomes one paste of the quoted paths
    ///    (`/home/user/My\ Docs /home/user/a.png`). With no flow, it starts a
    ///    flow over them that ends the drop when it ends. While a flow holds
    ///    input, the paste is held, and the drop ends at once with `o=1`.
    /// 2. Every other drop goes up as a paste of its text, the URIs of a
    ///    `text/uri-list` joined by spaces, held while a flow holds input, and
    ///    the drop ends at once with `o=1`.
    fn apply_dropped_data(
        &mut self,
        client: &mut Client,
        is_uri_list: bool,
        drop_text: &str,
        painted_input_pane_moved_by_others_count: u64,
        mouse_frame: Option<&MouseFrame>,
    ) {
        let pasted_text = if is_uri_list {
            drop_text
                .lines()
                .map(str::trim)
                .filter(|uri_line| !uri_line.is_empty() && !uri_line.starts_with('#'))
                .collect::<Vec<&str>>()
                .join(" ")
        } else {
            drop_text.to_string()
        };
        let dropped_file_paste = if is_uri_list && self.paste_upload.upload_destination.is_some() {
            format_dropped_file_paste(&pasted_text)
        } else {
            None
        };
        let Some((pasted_text, pasted_paths)) = dropped_file_paste else {
            self.paste_upload.queue_drop_end(DropOperation::Copied);
            self.send_dropped_text(
                client,
                pasted_text,
                painted_input_pane_moved_by_others_count,
            );
            return;
        };
        if self.paste_upload.is_holding_input() || !self.is_linked {
            self.paste_upload.queue_drop_end(DropOperation::Copied);
            self.send_held_input(
                client,
                HeldInput::Paste {
                    pasted_text,
                    painted_input_pane_moved_by_others_count,
                },
            );
            return;
        }
        self.begin_upload_flow(
            client,
            PasteSource::TerminalDrop {
                pasted_text,
                pasted_paths,
                painted_input_pane_moved_by_others_count,
            },
            mouse_frame,
        );
    }

    /// Send `pasted_text` as a paste, held while a flow holds input and while no
    /// link stands.
    fn send_dropped_text(
        &mut self,
        client: &mut Client,
        pasted_text: String,
        painted_input_pane_moved_by_others_count: u64,
    ) {
        if self.paste_upload.is_holding_input() || !self.is_linked {
            self.send_held_input(
                client,
                HeldInput::Paste {
                    pasted_text,
                    painted_input_pane_moved_by_others_count,
                },
            );
            return;
        }
        self.send_pane_paste(
            client,
            pasted_text,
            painted_input_pane_moved_by_others_count,
        );
    }
}

/// Whether `offered_mime_type` names `accepted_mime_type`, with or without
/// parameters: `text/plain;charset=utf-8` names `text/plain`.
fn is_mime_type_of(offered_mime_type: &str, accepted_mime_type: &str) -> bool {
    offered_mime_type
        .split(';')
        .next()
        .is_some_and(|offered_base_type| offered_base_type.trim() == accepted_mime_type)
}

/// The paste of the files `uri_text` names, the URIs of a `text/uri-list`
/// joined by spaces: each path quoted as a shell of this machine writes it,
/// joined by spaces, with its words. `None` when a URI is not a `file://` URL
/// of this machine, and when the paste breaks a limit of
/// [`find_pasted_paths`]. Example on Linux:
/// `file:///home/user/My%20Docs` gives `/home/user/My\ Docs`.
fn format_dropped_file_paste(uri_text: &str) -> Option<(String, Vec<PastedPath>)> {
    let own_os_family = OsFamily::get_own();
    let uri_paths = find_pasted_paths(uri_text, own_os_family)?;
    if uri_paths
        .iter()
        .any(|uri_path| uri_path.word_quoting != WordQuoting::FileUrl)
    {
        return None;
    }
    let pasted_text = uri_paths
        .iter()
        .map(|uri_path| {
            format_quoted_path(
                &uri_path.local_path.to_string_lossy(),
                WordQuoting::Bare,
                own_os_family,
            )
        })
        .collect::<Vec<String>>()
        .join(" ");
    let pasted_paths = find_pasted_paths(&pasted_text, own_os_family)?;
    Some((pasted_text, pasted_paths))
}
