//! Renderers for the `remote` answers: the listing of every server this
//! machine has saved, the line naming a server that was changed, the line saying
//! nothing was saved, and the line naming the server a forget dropped.
//!
//! A saved server's secret is not a field of the listing row, so no format
//! this module renders can print one.

use super::*;
use koshi_ipc::remote_servers::{AccessEnd, SavedServer, ServerAddresses};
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

/// Render a `remote edit` answer: the name when the record has one, and every
/// address.
///
/// Example — a named record with two addresses renders
/// `updated work at 192.0.2.20:7654, laptop.local:7654.`
#[must_use]
pub fn render_remote_updated(saved_server: &SavedServer) -> String {
    let server_name_prefix = match &saved_server.server_name {
        Some(server_name) => format!("{server_name} at "),
        None => String::new(),
    };
    format!(
        "updated {server_name_prefix}{}.\n",
        saved_server.server_addresses
    )
}

/// Render a `remote edit` answer the user chose not to save.
#[must_use]
pub fn render_remote_discarded() -> String {
    "nothing was saved.\n".to_string()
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
    /// When the access to this server ends, as the server said on the last
    /// connection: a time as [`format_utc_timestamp`] writes it, `never` for
    /// access with no end, or `None` when the server has not said it.
    access_ends_at: Option<String>,
    /// Whether the server has not answered `koshi join --invite` yet.
    is_join_pending: bool,
}

/// Column headers for saved-server listings, matching
/// [`render_remote_server_row_cells`].
const REMOTE_HEADERS: &[&str] = &[
    "name",
    "addresses",
    "fingerprint",
    "last_used",
    "access_ends",
];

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
        access_ends_at: saved_server.access_end.map(|access_end| match access_end {
            AccessEnd::Never => "never".to_string(),
            AccessEnd::At(access_ends_at) => format_utc_timestamp(access_ends_at),
        }),
        is_join_pending: saved_server.pending_join.is_some(),
    }
}

/// One [`RemoteServerRow`] as table cells, in [`REMOTE_HEADERS`] order. The
/// `last_used` cell of a server whose join is pending reads `join not finished`.
fn render_remote_server_row_cells(remote_server_row: &RemoteServerRow) -> Vec<String> {
    vec![
        format_optional_cell(remote_server_row.server_name.as_ref()),
        remote_server_row.server_addresses.to_string(),
        format_optional_cell(remote_server_row.certificate_fingerprint.as_ref()),
        if remote_server_row.is_join_pending {
            "join not finished".to_string()
        } else {
            format_optional_cell(remote_server_row.last_used_at.as_ref())
        },
        format_optional_cell(remote_server_row.access_ends_at.as_ref()),
    ]
}
