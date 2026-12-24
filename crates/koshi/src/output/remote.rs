//! Renderers for the `remote` answers: the listing of every server this
//! machine has saved, the line naming a server that was saved or changed, the
//! line saying nothing was saved, the line naming the server a forget dropped,
//! and the line naming the server whose secret was replaced.
//!
//! A saved server's secret is not a field of the listing row, so no format
//! this module renders can print one.

use super::*;
use koshi_ipc::remote_servers::{SavedServer, ServerAddresses};
use koshi_ipc::tls::format_certificate_fingerprint;

/// Render a `remote list` answer.
#[must_use]
pub fn render_remote_list(saved_servers: &[SavedServer], output_format: OutputFormat) -> String {
    let remote_server_rows: Vec<RemoteServerRow> =
        saved_servers.iter().map(build_remote_server_row).collect();
    match output_format {
        OutputFormat::Json => render_json(&remote_server_rows),
        OutputFormat::Table => render_table(
            REMOTE_HEADERS,
            remote_server_rows
                .iter()
                .map(render_remote_server_row_cells)
                .collect(),
        ),
    }
}

/// Render a `remote forget` answer: the one line naming the server that is no
/// longer saved.
#[must_use]
pub fn render_remote_forget(server_addresses: &ServerAddresses) -> String {
    format!("forgot {server_addresses}.\n")
}

/// Render a `remote set-secret` answer: the one line naming the server whose
/// secret this machine now presents.
#[must_use]
pub fn render_remote_secret(server_addresses: &ServerAddresses) -> String {
    format!("the secret for {server_addresses} was replaced.\n")
}

/// Render a `remote new` answer: the one line naming the server this machine
/// now holds.
#[must_use]
pub fn render_remote_saved(saved_server: &SavedServer) -> String {
    render_settled_server_line("saved", saved_server)
}

/// Render a `remote edit` answer: the one line naming the server this machine
/// now holds.
#[must_use]
pub fn render_remote_updated(saved_server: &SavedServer) -> String {
    render_settled_server_line("updated", saved_server)
}

/// Render a `remote new` or `remote edit` answer the user chose not to save.
#[must_use]
pub fn render_remote_discarded() -> String {
    "nothing was saved.\n".to_string()
}

/// The one line a settled record renders to: `status_verb`, the name when the record
/// has one, and every address.
///
/// Example — a named record with two addresses renders
/// `saved work at 192.0.2.20:7654, laptop.local:7654.`
fn render_settled_server_line(status_verb: &str, saved_server: &SavedServer) -> String {
    let server_name_prefix = match &saved_server.server_name {
        Some(server_name) => format!("{server_name} at "),
        None => String::new(),
    };
    let server_addresses = &saved_server.server_addresses;
    format!("{status_verb} {server_name_prefix}{server_addresses}.\n")
}

/// One saved server as a listing reports it. The secret is not a field here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct RemoteServerRow {
    /// The name the user chose for this server, or `None` when they chose
    /// none.
    server_name: Option<String>,
    /// Where the server listens, each address as `host:port`.
    server_addresses: ServerAddresses,
    /// The sha256 of the certificate this server must present, as `sha256:`
    /// followed by 64 lowercase hex characters, or `None` when the record
    /// holds none.
    certificate_fingerprint: Option<String>,
    /// When a connection to this server last opened, as
    /// [`format_utc_timestamp`] writes it, or `None` when none has since it was
    /// saved.
    last_used_at: Option<String>,
}

/// Column headers for saved-server listings, matching
/// [`render_remote_server_row_cells`].
const REMOTE_HEADERS: &[&str] = &["name", "addresses", "fingerprint", "last_used"];

/// One [`SavedServer`] as a listing row, leaving its secret behind.
fn build_remote_server_row(saved_server: &SavedServer) -> RemoteServerRow {
    RemoteServerRow {
        server_name: saved_server.server_name.clone(),
        server_addresses: saved_server.server_addresses.clone(),
        certificate_fingerprint: saved_server
            .certificate_fingerprint
            .as_deref()
            .map(format_certificate_fingerprint),
        last_used_at: saved_server.last_used_at.map(format_utc_timestamp),
    }
}

/// One [`RemoteServerRow`] as table cells, in [`REMOTE_HEADERS`] order.
fn render_remote_server_row_cells(remote_server_row: &RemoteServerRow) -> Vec<String> {
    vec![
        format_optional_cell(remote_server_row.server_name.as_ref()),
        remote_server_row.server_addresses.to_string(),
        format_optional_cell(remote_server_row.certificate_fingerprint.as_ref()),
        format_optional_cell(remote_server_row.last_used_at.as_ref()),
    ]
}
