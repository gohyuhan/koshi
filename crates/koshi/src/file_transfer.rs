//! The file transfer verbs.
//!
//! - `koshi download <path>...` in a pane offers the files and folders to
//!   one terminal attached to the pane's session, which saves them to its
//!   download folder ([`run_pane_download`](crate::file_transfer::run_pane_download)).
//! - `koshi download --remote <server> <remote path>...` copies files and
//!   folders of the server to this machine
//!   ([`run_remote_download`](crate::file_transfer::run_remote_download)).
//! - `koshi upload --remote <server> <local path>...` copies files and
//!   folders of this machine to the uploads folder of the server
//!   ([`run_remote_upload`](crate::file_transfer::run_remote_upload)).
//!
//! Standard output gets one line per saved or uploaded entry. Progress goes
//! to standard error only when it is a terminal:
//! `report.pdf → alice (laptop): 45% · 2.1 MB/s`.

use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use koshi_config::layer::PartialKoshiConfig;
use koshi_core::byte_count::format_byte_count;
use koshi_core::ids::ClientId;
use koshi_ipc::router::SessionSelector;
use koshi_ipc::transfer::{
    DownloadOfferUpdate, DownloadRefusal, TransferFailure, TransferId, UploadRefusal,
};
use koshi_ipc::transport::{FrameReader, FrameWriter};
use koshi_link::config::resolve_client_config;
use koshi_link::download_offer_client::{open_download_offer, DownloadOfferAnswer};
use koshi_link::download_receiver::{
    receive_requested_download, DownloadReceiveError, DownloadReceiving,
};
use koshi_link::error::CliError;
use koshi_link::in_session::InSessionContext;
use koshi_link::ipc_client;
use koshi_link::remote_client::{self, REPLY_TIMEOUT_DURATION};
use koshi_link::upload_sender::{send_upload, UploadSendError};
use koshi_runtime::transfer_inventory::build_transfer_inventory;
use koshi_runtime::transfer_sender::TransferSendError;

#[cfg(test)]
mod tests;

/// The least time between two progress lines on standard error: 250 ms.
const PROGRESS_LINE_INTERVAL_DURATION: Duration = Duration::from_millis(250);

/// Offer `local_paths`, files and folders of this machine, to one terminal
/// attached to the session of the pane `in_session_context` names: the
/// terminal `receiving_client_id` names, else the terminal the session picks.
///
/// 1. Each path is made absolute and must be a file or a folder.
/// 2. The offer goes to the session ([`open_download_offer`]). With standard
///    error a terminal, `waiting for alice (laptop) to accept report.pdf`
///    goes there, then one progress line per update.
/// 3. `Saved` prints `saved as report.pdf in the download folder of alice
///    (laptop)` per entry on standard output.
/// 4. `ReceiverAway` prints `alice (laptop) disconnected; waiting for it to
///    join again`, and `ReceiverReturned` prints `alice (laptop) joined
///    again`, on standard error whether or not it is a terminal.
/// 5. A connection that ends offers again under the same id, which binds to
///    the offer a session restart kept.
///
/// A terminal of the account that runs the session gets no copy: each path
/// prints `report.pdf is already on this machine: /home/user/report.pdf`.
///
/// # Errors
/// [`CliError::InvalidArgs`] outside a pane and for a path that is no file
/// or folder, or not UTF-8. [`CliError::Runtime`] for a refusal, a decline
/// (`alice (laptop) declined report.pdf`), a failure, and a terminal that
/// left. What [`open_download_offer`] gives.
pub fn run_pane_download(
    in_session_context: Option<&InSessionContext>,
    local_paths: &[String],
    receiving_client_id: Option<ClientId>,
) -> Result<(), CliError> {
    let Some(in_session_context) = in_session_context else {
        return Err(CliError::InvalidArgs {
            detail: "koshi download runs in a koshi pane; to download from a server, add \
                     --remote <server>"
                .to_string(),
        });
    };
    let source_paths = resolve_source_paths(local_paths)?;
    let download_subject = format_transfer_subject(&list_path_names(&source_paths));
    let runtime_directory = ipc_client::resolve_runtime_directory()?;
    let download_id = generate_transfer_id()?;
    let mut progress_line = ProgressLine::for_standard_error();
    let mut has_shown_waiting_line = false;
    loop {
        let offer_answer = open_download_offer(
            &runtime_directory,
            in_session_context,
            download_id,
            &source_paths,
            receiving_client_id,
        )?;
        let (mut offer_connection, receiving_client_label, total_byte_count) = match offer_answer {
            DownloadOfferAnswer::Offered {
                offer_connection,
                receiving_client_label,
                total_byte_count,
            } => (offer_connection, receiving_client_label, total_byte_count),
            DownloadOfferAnswer::AlreadyHere => {
                for source_path in &source_paths {
                    println!(
                        "{} is already on this machine: {source_path}",
                        find_path_name(source_path)
                    );
                }
                return Ok(());
            }
            DownloadOfferAnswer::Refused { download_refusal } => {
                return Err(CliError::Runtime {
                    detail: download_refusal.to_string(),
                });
            }
        };
        if !has_shown_waiting_line {
            progress_line.write_line(&format!(
                "waiting for {receiving_client_label} to accept {download_subject}"
            ));
            has_shown_waiting_line = true;
        }
        let mut receiving_client_label = receiving_client_label;
        let mut progress_label = format!("{download_subject} → {receiving_client_label}");
        let mut has_accepted = false;
        while let Ok(offer_update) = offer_connection.read_offer_update() {
            match offer_update {
                DownloadOfferUpdate::Accepted => {
                    has_accepted = true;
                    progress_line.start_rate(0);
                }
                DownloadOfferUpdate::ReceiverAway => {
                    progress_line.clear();
                    eprintln!(
                        "{receiving_client_label} disconnected; waiting for it to join again"
                    );
                }
                DownloadOfferUpdate::ReceiverReturned {
                    receiving_client_label: returned_client_label,
                } => {
                    progress_line.clear();
                    receiving_client_label = returned_client_label;
                    progress_label = format!("{download_subject} → {receiving_client_label}");
                    eprintln!("{receiving_client_label} joined again");
                    if !has_accepted {
                        progress_line.write_line(&format!(
                            "waiting for {receiving_client_label} to accept {download_subject}"
                        ));
                    }
                }
                DownloadOfferUpdate::Progress { held_byte_count } => {
                    progress_line.update_progress(
                        &progress_label,
                        held_byte_count,
                        total_byte_count,
                    );
                }
                DownloadOfferUpdate::Saved { saved_names } => {
                    progress_line.clear();
                    for saved_name in saved_names {
                        println!(
                            "saved as {saved_name} in the download folder of {receiving_client_label}"
                        );
                    }
                    return Ok(());
                }
                DownloadOfferUpdate::Declined => {
                    progress_line.clear();
                    return Err(CliError::Runtime {
                        detail: format!("{receiving_client_label} declined {download_subject}"),
                    });
                }
                DownloadOfferUpdate::Failed { transfer_failure } => {
                    progress_line.clear();
                    return Err(CliError::Runtime {
                        detail: format!("{download_subject} was not saved: {transfer_failure}"),
                    });
                }
                DownloadOfferUpdate::ReceiverLeft => {
                    progress_line.clear();
                    return Err(CliError::Runtime {
                        detail: format!(
                            "{receiving_client_label} left the session before {download_subject} \
                             was saved"
                        ),
                    });
                }
            }
        }
    }
}

/// Copy `remote_paths`, files and folders of the server `server_reference`
/// names, into `destination_directory`, else `download-folder` of
/// `app_config_layer`, else the download folder of the OS. A relative path
/// starts at the home folder of the account that runs the server's sessions.
/// `certificate_fingerprint_text` is the `--certificate-fingerprint` value.
///
/// Each attempt dials the server, lists the sessions its token reaches, and
/// opens a transfer connection to the first one.
/// The files arrive in `.<name>.koshi-partial` beside their destination
/// ([`receive_requested_download`]). A connection that ends after the
/// attempt received bytes starts the next attempt at once, which resumes
/// from the held bytes. Each saved path prints on standard output.
///
/// # Errors
/// [`CliError::InvalidArgs`] when no download folder is known.
/// [`CliError::Runtime`] for a token that reaches one session
/// (`this token reaches one session; koshi download --remote needs a token
/// for the whole machine`), a server that runs no session the token
/// reaches, a refusal, and a failure. What the dial gives.
pub fn run_remote_download(
    server_reference: &str,
    certificate_fingerprint_text: Option<&str>,
    remote_paths: &[String],
    destination_directory: Option<&Path>,
    should_replace: bool,
    app_config_layer: Option<&PartialKoshiConfig>,
) -> Result<(), CliError> {
    let client_config = resolve_client_config(app_config_layer.cloned());
    let Some(download_directory) = destination_directory
        .map(Path::to_path_buf)
        .or_else(|| client_config.file_transfer.download_directory.clone())
        .or_else(koshi_paths::resolve_download_directory)
    else {
        return Err(CliError::InvalidArgs {
            detail: TransferFailure::NoDownloadFolder.to_string(),
        });
    };
    let link_timeout = Duration::from_millis(u64::from(client_config.remote_link_timeout_ms));
    let download_subject = format_transfer_subject(&list_path_names(remote_paths));
    let download_id = generate_transfer_id()?;
    let mut download_receiving =
        DownloadReceiving::for_requested_download(download_directory, should_replace);
    let mut progress_line = ProgressLine::for_standard_error();
    loop {
        let (mut frame_reader, mut frame_writer) = open_remote_attempt(
            server_reference,
            certificate_fingerprint_text,
            "download",
            link_timeout,
        )?;
        let mut has_moved_bytes = false;
        progress_line.start_rate(0);
        let receive_result = receive_requested_download(
            &mut frame_reader,
            &mut frame_writer,
            download_id,
            remote_paths,
            &mut download_receiving,
            |held_byte_count| {
                has_moved_bytes = true;
                progress_line.update_progress(&download_subject, held_byte_count, 0);
            },
        );
        progress_line.clear();
        match receive_result {
            Ok(_) => {
                for saved_path in download_receiving.list_saved_paths() {
                    println!("{}", saved_path.display());
                }
                return Ok(());
            }
            Err(DownloadReceiveError::LinkEnded) if has_moved_bytes => {}
            Err(DownloadReceiveError::Refused {
                download_refusal: DownloadRefusal::NotAllowed,
            }) => return Err(build_one_session_token_refusal("download")),
            Err(receive_error) => {
                return Err(CliError::Runtime {
                    detail: receive_error.to_string(),
                });
            }
        }
    }
}

/// Copy `local_paths`, files and folders of this machine, to the uploads
/// folder of the server `server_reference` names.
/// `certificate_fingerprint_text` is the `--certificate-fingerprint` value.
///
/// The paths are walked once ([`build_transfer_inventory`]). Each attempt
/// opens a transfer connection as [`run_remote_download`] does and sends the
/// bytes the server does not hold ([`send_upload`]). A connection that ends
/// after the attempt moved bytes starts the next attempt at once. The final
/// path of each top-level entry on the server prints on standard output.
///
/// # Errors
/// [`CliError::InvalidArgs`] for a path that cannot be walked.
/// [`CliError::Runtime`] for a token that reaches one session, a server
/// that runs no session the token reaches, a refusal, and a failure. What
/// the dial gives.
pub fn run_remote_upload(
    server_reference: &str,
    certificate_fingerprint_text: Option<&str>,
    local_paths: &[PathBuf],
    app_config_layer: Option<&PartialKoshiConfig>,
) -> Result<(), CliError> {
    let client_config = resolve_client_config(app_config_layer.cloned());
    let link_timeout = Duration::from_millis(u64::from(client_config.remote_link_timeout_ms));
    let upload_inventory =
        build_transfer_inventory(local_paths).map_err(|inventory_error| CliError::InvalidArgs {
            detail: inventory_error.to_string(),
        })?;
    let upload_subject = format_transfer_subject(
        &local_paths
            .iter()
            .map(|local_path| find_path_name(&local_path.to_string_lossy()))
            .collect::<Vec<String>>(),
    );
    let upload_id = generate_transfer_id()?;
    let should_stop = AtomicBool::new(false);
    let mut progress_line = ProgressLine::for_standard_error();
    loop {
        let (mut frame_reader, mut frame_writer) = open_remote_attempt(
            server_reference,
            certificate_fingerprint_text,
            "upload",
            link_timeout,
        )?;
        let mut has_moved_bytes = false;
        progress_line.start_rate(0);
        let send_result = send_upload(
            &mut frame_reader,
            &mut frame_writer,
            upload_id,
            &upload_inventory,
            &should_stop,
            |held_byte_count| {
                has_moved_bytes = true;
                progress_line.update_progress(
                    &upload_subject,
                    held_byte_count,
                    upload_inventory.get_total_byte_count(),
                );
            },
        );
        progress_line.clear();
        match send_result {
            Ok(remote_paths) => {
                for remote_path in remote_paths {
                    println!("{remote_path}");
                }
                return Ok(());
            }
            Err(UploadSendError::Sending(TransferSendError::LinkEnded { .. }))
                if has_moved_bytes => {}
            Err(UploadSendError::Refused {
                upload_refusal: UploadRefusal::NotAllowed,
            }) => return Err(build_one_session_token_refusal("upload")),
            Err(send_error) => {
                return Err(CliError::Runtime {
                    detail: send_error.to_string(),
                });
            }
        }
    }
}

/// Dial the server `server_reference` names, list the sessions its token
/// reaches, and open a transfer connection to the first one
/// ([`remote_client::open_remote_transfer`]). Each wait for a free place
/// among the token's transfer connections says so on standard error.
/// `verb_name` is `download` or `upload`.
///
/// # Errors
/// [`CliError::Runtime`] reading `desk runs no session that this token
/// reaches; start one there` for a server that lists no session. What the
/// dial gives.
fn open_remote_attempt(
    server_reference: &str,
    certificate_fingerprint_text: Option<&str>,
    verb_name: &str,
    link_timeout: Duration,
) -> Result<(FrameReader, FrameWriter), CliError> {
    let resolved_server =
        remote_client::resolve_server(server_reference, certificate_fingerprint_text)?;
    let (mut remote_link, saved_server_record) =
        remote_client::connect_saved_server(&resolved_server, None, Some(REPLY_TIMEOUT_DURATION))?;
    let remote_session_rows = remote_client::list_remote_sessions(&mut remote_link)?;
    let Some(first_session_row) = remote_session_rows.first() else {
        return Err(CliError::Runtime {
            detail: format!(
                "{} runs no session that this token reaches; start one there",
                remote_client::format_saved_server_label(&saved_server_record)
            ),
        });
    };
    let transfer_halves = remote_client::open_remote_transfer(
        remote_link,
        &saved_server_record.server_address,
        &SessionSelector::SessionId(first_session_row.session_id),
        link_timeout,
        |live_transfer_connection_count| {
            eprintln!(
                "koshi {verb_name}: {live_transfer_connection_count} transfers of this token \
                 run; waiting for one to end"
            );
        },
    )?;
    Ok(transfer_halves)
}

/// The refusal a token that reaches one session gets from `koshi <verb_name>
/// --remote`.
fn build_one_session_token_refusal(verb_name: &str) -> CliError {
    CliError::Runtime {
        detail: format!(
            "this token reaches one session; koshi {verb_name} --remote needs a token for the \
             whole machine"
        ),
    }
}

/// A new transfer id.
///
/// # Errors
/// [`CliError::Runtime`] when the OS gives no random bytes.
fn generate_transfer_id() -> Result<TransferId, CliError> {
    TransferId::generate().map_err(|random_error| CliError::Runtime {
        detail: format!("no transfer id could be made: {random_error}"),
    })
}

/// The absolute form of each of `local_paths`, as text.
///
/// # Errors
/// [`CliError::InvalidArgs`] for a path that is no file or folder, and for
/// one that is not UTF-8.
fn resolve_source_paths(local_paths: &[String]) -> Result<Vec<String>, CliError> {
    local_paths
        .iter()
        .map(|local_path| {
            let absolute_path =
                std::path::absolute(local_path).map_err(|io_error| CliError::InvalidArgs {
                    detail: format!("{local_path} cannot be resolved: {io_error}"),
                })?;
            let is_file_or_folder = std::fs::metadata(&absolute_path)
                .is_ok_and(|metadata| metadata.is_file() || metadata.is_dir());
            if !is_file_or_folder {
                return Err(CliError::InvalidArgs {
                    detail: format!("{local_path} is no file or folder"),
                });
            }
            absolute_path
                .into_os_string()
                .into_string()
                .map_err(|_| CliError::InvalidArgs {
                    detail: format!("{local_path} is not UTF-8"),
                })
        })
        .collect()
}

/// The last component of each of `paths`.
fn list_path_names(paths: &[String]) -> Vec<String> {
    paths.iter().map(|path| find_path_name(path)).collect()
}

/// The last component of `path`, or `path` itself when it has none:
/// `/home/user/report.pdf` gives `report.pdf`, and `/` gives `/`.
fn find_path_name(path: &str) -> String {
    Path::new(path).file_name().map_or_else(
        || path.to_string(),
        |path_name| path_name.to_string_lossy().into_owned(),
    )
}

/// What the lines call a transfer of `path_names`: `report.pdf`, or
/// `report.pdf and 2 more` for three names.
fn format_transfer_subject(path_names: &[String]) -> String {
    match path_names {
        [] => String::new(),
        [only_name] => only_name.clone(),
        [first_name, other_names @ ..] => format!("{first_name} and {} more", other_names.len()),
    }
}

/// The progress text of `progress_label` holding `held_byte_count` bytes of
/// `total_byte_count` at `bytes_per_second`:
/// `report.pdf → alice (laptop): 45% · 2.1 MB/s`. A `total_byte_count` of
/// `0` names the held bytes in place of a percentage: `db.dump: 2.1 MB ·
/// 2.1 MB/s`.
fn format_progress_text(
    progress_label: &str,
    held_byte_count: u64,
    total_byte_count: u64,
    bytes_per_second: u64,
) -> String {
    let held_text = if total_byte_count == 0 {
        format_byte_count(held_byte_count)
    } else {
        let held_percent =
            u128::from(held_byte_count.min(total_byte_count)) * 100 / u128::from(total_byte_count);
        format!("{held_percent}%")
    };
    format!(
        "{progress_label}: {held_text} · {}/s",
        format_byte_count(bytes_per_second)
    )
}

/// The progress line on standard error, written only when standard error is
/// a terminal.
struct ProgressLine {
    /// Whether standard error is a terminal.
    is_terminal: bool,
    /// When the rate count started, and the bytes held then.
    rate_start: Option<(Instant, u64)>,
    /// When the last progress line was written.
    last_written_at: Option<Instant>,
    /// Whether a progress line shows, with no line end after it.
    is_line_open: bool,
}

impl ProgressLine {
    /// The progress line of this process's standard error.
    fn for_standard_error() -> Self {
        ProgressLine {
            is_terminal: std::io::stderr().is_terminal(),
            rate_start: None,
            last_written_at: None,
            is_line_open: false,
        }
    }

    /// Write `line_text` and a line end.
    fn write_line(&mut self, line_text: &str) {
        if !self.is_terminal {
            return;
        }
        self.clear();
        eprintln!("{line_text}");
    }

    /// Count the rate from now, with `held_byte_count` bytes held.
    fn start_rate(&mut self, held_byte_count: u64) {
        self.rate_start = Some((Instant::now(), held_byte_count));
    }

    /// Write the progress of `progress_label` in place of the last one
    /// ([`format_progress_text`]), at most once per
    /// [`PROGRESS_LINE_INTERVAL_DURATION`].
    fn update_progress(
        &mut self,
        progress_label: &str,
        held_byte_count: u64,
        total_byte_count: u64,
    ) {
        if !self.is_terminal {
            return;
        }
        let current_time = Instant::now();
        if self.last_written_at.is_some_and(|last_written_at| {
            current_time.duration_since(last_written_at) < PROGRESS_LINE_INTERVAL_DURATION
        }) {
            return;
        }
        let (rate_started_at, rate_start_held_byte_count) = *self
            .rate_start
            .get_or_insert((current_time, held_byte_count));
        let elapsed_millis = current_time.duration_since(rate_started_at).as_millis();
        let moved_byte_count =
            u128::from(held_byte_count.saturating_sub(rate_start_held_byte_count));
        let bytes_per_second = (moved_byte_count * 1000)
            .checked_div(elapsed_millis)
            .map_or(0, |bytes_per_second| {
                u64::try_from(bytes_per_second).unwrap_or(u64::MAX)
            });
        let progress_text = format_progress_text(
            progress_label,
            held_byte_count,
            total_byte_count,
            bytes_per_second,
        );
        let mut standard_error = std::io::stderr().lock();
        let _ = write!(standard_error, "\r\x1b[2K{progress_text}");
        let _ = standard_error.flush();
        self.last_written_at = Some(current_time);
        self.is_line_open = true;
    }

    /// Erase the progress line that shows.
    fn clear(&mut self) {
        if !self.is_line_open {
            return;
        }
        let mut standard_error = std::io::stderr().lock();
        let _ = write!(standard_error, "\r\x1b[2K");
        let _ = standard_error.flush();
        self.is_line_open = false;
    }
}
