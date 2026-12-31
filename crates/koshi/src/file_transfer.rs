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
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use koshi_client::attach::{RedialSchedule, MAX_UNATTENDED_REDIAL_WAIT_DURATION};
use koshi_config::layer::PartialKoshiConfig;
use koshi_core::byte_count::format_byte_count;
use koshi_core::command::CliExitCode;
use koshi_core::ids::ClientId;
use koshi_core::notification::end_sentence;
use koshi_ipc::router::SessionSelector;
use koshi_ipc::transfer::{
    DownloadOfferUpdate, DownloadRefusal, TransferFailure, TransferId, TransferStop, UploadRefusal,
};
use koshi_ipc::transport::{FrameReader, FrameWriter, WorkProgress};
use koshi_link::config::resolve_client_config;
use koshi_link::download_offer_client::{open_download_offer, DownloadOfferAnswer};
use koshi_link::download_receiver::{
    receive_requested_download, DownloadReceiveError, DownloadReceiving,
};
use koshi_link::error::CliError;
use koshi_link::in_session::InSessionContext;
use koshi_link::ipc_client;
use koshi_link::progress_line::{ProgressLine, ERASE_LINE_BYTES};
use koshi_link::remote_client::{self, DialError, REPLY_TIMEOUT_DURATION};
use koshi_link::upload_sender::{send_upload, UploadSendError};
use koshi_paths::name_lock::NameLockFile;
use koshi_runtime::attempt_progress::AttemptProgress;
use koshi_runtime::transfer_inventory::build_transfer_inventory;
use koshi_runtime::transfer_sender::TransferSendError;

#[cfg(test)]
mod tests;

/// The least time between two progress lines on standard error: 250 ms.
const PROGRESS_LINE_INTERVAL_DURATION: Duration = Duration::from_millis(250);

/// The file in this user's koshi state folder whose bytes stand for the names
/// that running `koshi download --remote` commands save.
const DOWNLOAD_NAME_LOCK_FILE_NAME: &str = "download-names.lock";

/// How long after its connection ended a transfer dials again: 120 seconds.
const REDIAL_WINDOW_DURATION: Duration = Duration::from_secs(120);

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
/// (`alice (laptop) denied report.pdf`), a failure, and a terminal that
/// left. What [`open_download_offer`] gives.
pub fn run_pane_download(
    in_session_context: Option<&InSessionContext>,
    local_paths: &[String],
    receiving_client_id: Option<ClientId>,
) -> Result<(), CliError> {
    let Some(in_session_context) = in_session_context else {
        return Err(CliError::InvalidArgs {
            detail: "koshi download runs in a koshi pane. To download from a server, add `--remote <server>`"
                .to_string(),
        });
    };
    let source_paths = resolve_source_paths(local_paths)?;
    let download_subject = format_transfer_subject(&list_path_names(&source_paths));
    let runtime_directory = ipc_client::resolve_runtime_directory()?;
    let download_id = generate_transfer_id()?;
    let mut progress_line = TransferProgressLine::for_standard_error();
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
                        resolve_path_name(source_path)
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
                    progress_line.restart_rate();
                }
                DownloadOfferUpdate::ReceiverAway => {
                    progress_line.clear();
                    eprintln!(
                        "{receiving_client_label} disconnected. koshi waits for it to join again."
                    );
                }
                DownloadOfferUpdate::ReceiverReturned {
                    receiving_client_label: returned_client_label,
                } => {
                    progress_line.clear();
                    receiving_client_label = returned_client_label;
                    progress_label = format!("{download_subject} → {receiving_client_label}");
                    eprintln!("{receiving_client_label} joined again.");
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
                            "saved as {saved_name} in the download folder of {receiving_client_label}."
                        );
                    }
                    return Ok(());
                }
                DownloadOfferUpdate::Declined => {
                    progress_line.clear();
                    return Err(CliError::Runtime {
                        detail: format!("{receiving_client_label} denied {download_subject}"),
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

/// Open `download-names.lock` in this user's koshi state folder, creating
/// the folder when it is missing ([`NameLockFile`]).
///
/// # Errors
/// [`CliError::Runtime`] when this machine reports no home folder, or the
/// folder or the file cannot be made or opened.
fn open_download_name_lock_file() -> Result<NameLockFile, CliError> {
    let Some(state_directory) = koshi_paths::resolve_state_directory() else {
        return Err(CliError::Runtime {
            detail: "this machine reports no home directory, so koshi has no state folder for the lock of its downloads".to_string(),
        });
    };
    let build_lock_error = |lock_error: std::io::Error| CliError::Runtime {
        detail: format!(
            "the download lock file in {} cannot be opened: {lock_error}",
            state_directory.display()
        ),
    };
    std::fs::create_dir_all(&state_directory).map_err(build_lock_error)?;
    NameLockFile::open(&state_directory.join(DOWNLOAD_NAME_LOCK_FILE_NAME))
        .map_err(build_lock_error)
}

/// Copy `remote_paths`, files and folders of the server `server_reference`
/// names, into `destination_directory`, else `download-folder` of
/// `app_config_layer`, else the download folder of the OS. A relative path
/// starts at the home folder of the account that runs the server's sessions.
///
/// Each attempt dials the server, lists the sessions its token reaches, and
/// opens a transfer connection to the first one.
/// The files arrive in `.<name>.koshi-partial` beside their destination
/// ([`receive_requested_download`]). The run holds a lock for each
/// top-level name it saves, in `download-names.lock` in this user's koshi
/// state folder. A connection that ends starts the next attempt after a
/// pause, as `config-docs/cli.md` states: 1 second, then 2, 4, 8 and 8 for
/// each attempt after it that moves no byte, inside 120 seconds. That attempt
/// resumes from the held bytes. Each saved path prints on standard
/// output.
///
/// # Errors
/// [`CliError::InvalidArgs`] when no download folder is known.
/// [`CliError::Runtime`] for a lock file that cannot be opened, a token that
/// reaches one session
/// (`this token reaches one session; koshi download --remote needs a token
/// for the whole machine`), a server that runs no session the token
/// reaches, a refusal, and a failure. A refused dial, a first dial that cannot
/// reach the server, and an attempt that still fails when its next pause
/// would end 120 seconds or more after the drop end the run with their
/// error.
pub fn run_remote_download(
    server_reference: &str,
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
    let name_lock_file = open_download_name_lock_file()?;
    let mut download_receiving = DownloadReceiving::for_requested_download(
        download_directory,
        should_replace,
        name_lock_file,
    );
    let mut progress_line = TransferProgressLine::for_standard_error();
    let mut transfer_redial: Option<TransferRedial> = None;
    loop {
        let (mut frame_reader, frame_writer) =
            match open_remote_attempt(server_reference, "download", link_timeout, None) {
                Ok(transfer_halves) => transfer_halves,
                Err(dial_error) => {
                    wait_after_dial_failure(&mut transfer_redial, "download", dial_error)?;
                    continue;
                }
            };
        let mut attempt_progress = AttemptProgress::default();
        progress_line.restart_rate();
        let receive_result = receive_requested_download(
            &mut frame_reader,
            frame_writer,
            download_id,
            remote_paths,
            &mut download_receiving,
            Some(client_config.remote_link_timeout_ms),
            |held_byte_count| {
                attempt_progress.record_held_byte_count(held_byte_count);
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
            Err(link_ended @ DownloadReceiveError::LinkEnded) => {
                wait_for_redial(
                    &mut transfer_redial,
                    attempt_progress.has_moved_bytes(),
                    "download",
                    CliError::Runtime {
                        detail: link_ended.to_string(),
                    },
                )?;
            }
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
///
/// The paths are walked once ([`build_transfer_inventory`]). Each attempt
/// opens a transfer connection as [`run_remote_download`] does and sends the
/// bytes the server does not hold ([`send_upload`]). A connection that ends
/// starts the next attempt after the pauses [`run_remote_download`] names. The final path of
/// each top-level entry on the server prints on standard output.
///
/// # Errors
/// [`CliError::InvalidArgs`] for a path that cannot be walked.
/// [`CliError::Runtime`] for a token that reaches one session, a server
/// that runs no session the token reaches, a refusal, and a failure. A
/// refused dial, a first dial that cannot reach the server, and an attempt
/// that still fails when its next pause would end 120 seconds or more after
/// the drop end the run with their error.
///
/// A Ctrl+C from the start of the first dial on stops the running attempt,
/// prints `koshi: stopped uploading <name> after <sent> of <total>; run it
/// again to start over` with the bytes the server holds, and ends the process
/// with exit code `130` (`watch_for_upload_interrupt`). The next run sends
/// every byte again.
pub fn run_remote_upload(
    server_reference: &str,
    local_paths: &[PathBuf],
    app_config_layer: Option<&PartialKoshiConfig>,
) -> Result<(), CliError> {
    let client_config = resolve_client_config(app_config_layer.cloned());
    let link_timeout = Duration::from_millis(u64::from(client_config.remote_link_timeout_ms));
    let transfer_stop = Arc::new(TransferStop::default());
    let upload_inventory = build_transfer_inventory(
        local_paths,
        transfer_stop.get_stop_flag(),
        &WorkProgress::default(),
    )
    .map_err(|inventory_error| CliError::InvalidArgs {
        detail: inventory_error.to_string(),
    })?;
    let upload_subject = format_transfer_subject(
        &local_paths
            .iter()
            .map(|local_path| resolve_path_name(&local_path.to_string_lossy()))
            .collect::<Vec<String>>(),
    );
    let upload_id = generate_transfer_id()?;
    let held_byte_count = Arc::new(AtomicU64::new(0));
    watch_for_upload_interrupt(UploadInterrupt {
        upload_subject: upload_subject.clone(),
        total_byte_count: upload_inventory.get_total_byte_count(),
        held_byte_count: Arc::clone(&held_byte_count),
        transfer_stop: Arc::clone(&transfer_stop),
    })
    .map_err(|watch_error| CliError::Runtime {
        detail: format!("could not watch for Ctrl+C: {watch_error}"),
    })?;
    let mut progress_line = TransferProgressLine::for_standard_error();
    let mut transfer_redial: Option<TransferRedial> = None;
    loop {
        let (mut frame_reader, frame_writer) = match open_remote_attempt(
            server_reference,
            "upload",
            link_timeout,
            Some(&transfer_stop),
        ) {
            Ok(transfer_halves) => transfer_halves,
            Err(dial_error) => {
                transfer_stop.clear_attempt_connection();
                wait_after_dial_failure(&mut transfer_redial, "upload", dial_error)?;
                continue;
            }
        };
        let mut attempt_progress = AttemptProgress::default();
        progress_line.restart_rate();
        let send_result = send_upload(
            &mut frame_reader,
            frame_writer,
            upload_id,
            &upload_inventory,
            Some(client_config.remote_link_timeout_ms),
            &transfer_stop,
            |reported_held_byte_count| {
                attempt_progress.record_held_byte_count(reported_held_byte_count);
                held_byte_count.store(reported_held_byte_count, Ordering::SeqCst);
                progress_line.update_progress(
                    &upload_subject,
                    reported_held_byte_count,
                    upload_inventory.get_total_byte_count(),
                );
            },
        );
        transfer_stop.clear_attempt_connection();
        progress_line.clear();
        match send_result {
            Ok(remote_paths) => {
                for remote_path in remote_paths {
                    println!("{remote_path}");
                }
                return Ok(());
            }
            Err(link_ended @ UploadSendError::Sending(TransferSendError::LinkEnded { .. })) => {
                wait_for_redial(
                    &mut transfer_redial,
                    attempt_progress.has_moved_bytes(),
                    "upload",
                    CliError::Runtime {
                        detail: link_ended.to_string(),
                    },
                )?;
            }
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
/// `verb_name` is `download` or `upload`. `transfer_stop`, when given, keeps
/// a handle on the connection's socket
/// ([`TransferStop::register_attempt_socket`]).
///
/// # Errors
/// [`DialError::Refused`] carrying what [`remote_client::resolve_server`]
/// gives. What [`remote_client::build_no_session_error`] gives for a server that
/// lists no session, as [`DialError::Unreachable`] when a session gave no
/// answer, and as [`DialError::Refused`] otherwise. What [`remote_client::connect_saved_server`],
/// [`remote_client::list_remote_sessions`] and
/// [`remote_client::open_remote_transfer`] give.
fn open_remote_attempt(
    server_reference: &str,
    verb_name: &str,
    link_timeout: Duration,
    transfer_stop: Option<&TransferStop>,
) -> Result<(FrameReader, FrameWriter), DialError> {
    let resolved_server =
        remote_client::resolve_server(server_reference).map_err(DialError::Refused)?;
    let (mut remote_link, saved_server_record) = remote_client::connect_saved_server(
        &resolved_server,
        Some(REPLY_TIMEOUT_DURATION),
        transfer_stop,
        None,
    )?;
    let server_label = remote_client::format_saved_server_label(&saved_server_record);
    let remote_session_listing = remote_client::list_remote_sessions(&mut remote_link)?;
    let Some(first_session_row) = remote_session_listing.session_rows.first() else {
        let no_session_error =
            remote_client::build_no_session_error(&server_label, None, &remote_session_listing);
        return Err(if remote_session_listing.unanswered_session_count > 0 {
            DialError::Unreachable(no_session_error)
        } else {
            DialError::Refused(no_session_error)
        });
    };
    remote_client::open_remote_transfer(
        remote_link,
        &server_label,
        &SessionSelector::SessionId(first_session_row.session_id),
        link_timeout,
        |live_transfer_connection_count| {
            eprintln!(
                "koshi {verb_name}: {live_transfer_connection_count} transfers of this token run. koshi waits for one to end."
            );
        },
    )
}

/// The dials of a `koshi upload --remote` or `koshi download --remote` run
/// after its connection ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TransferRedial {
    /// When the connection ended. [`REDIAL_WINDOW_DURATION`] counts from here.
    started_at: Instant,
    /// When the next dial goes out.
    redial_schedule: RedialSchedule,
}

impl TransferRedial {
    /// The dials of a run whose connection ended at `ended_at`: the first one 1
    /// second later, and pauses of at most 8 seconds.
    fn from_connection_end_at(ended_at: Instant) -> Self {
        TransferRedial {
            started_at: ended_at,
            redial_schedule: RedialSchedule::from_link_drop_at(ended_at)
                .with_maximum_retry_wait(MAX_UNATTENDED_REDIAL_WAIT_DURATION),
        }
    }
}

/// Wait for the next dial of a `koshi <verb_name> --remote` run whose dial
/// failed with `dial_error`, as [`wait_for_redial`] says for an attempt that
/// moved no bytes.
///
/// # Errors
/// At once, the error [`DialError::Refused`] carries, and the error
/// [`DialError::Unreachable`] carries while `transfer_redial` is `None`:
/// no transfer connection of the run has ended yet. What [`wait_for_redial`]
/// gives.
fn wait_after_dial_failure(
    transfer_redial: &mut Option<TransferRedial>,
    verb_name: &str,
    dial_error: DialError,
) -> Result<(), CliError> {
    match dial_error {
        DialError::Refused(dial_refusal) => Err(dial_refusal),
        DialError::Unreachable(dial_failure) if transfer_redial.is_none() => Err(dial_failure),
        DialError::Unreachable(dial_failure) | DialError::Restarting(dial_failure) => {
            wait_for_redial(transfer_redial, false, verb_name, dial_failure)
        }
    }
}

/// Schedule the next dial of a `koshi <verb_name> --remote` run whose
/// attempt ended with `attempt_error`, then wait until that dial is due.
///
/// While `transfer_redial` is `None`, and after an attempt that moved bytes
/// (`has_moved_bytes`), a new [`TransferRedial`] starts at the end: its dial is
/// due 1 second later. Every other end widens the pause of `transfer_redial`
/// ([`RedialSchedule::schedule_next_dial`]): 2 seconds, 4, 8, then 8, inside
/// 120 seconds of its start. Standard error gets `koshi download: the
/// connection to the session ended. koshi dials again.`.
///
/// # Errors
/// `attempt_error`, with no wait, when the widened pause would end 120
/// seconds or more after the start of `transfer_redial`.
fn wait_for_redial(
    transfer_redial: &mut Option<TransferRedial>,
    has_moved_bytes: bool,
    verb_name: &str,
    attempt_error: CliError,
) -> Result<(), CliError> {
    let ended_at = Instant::now();
    let mut next_transfer_redial = match *transfer_redial {
        Some(mut current_transfer_redial) if !has_moved_bytes => {
            let redial_schedule = &mut current_transfer_redial.redial_schedule;
            redial_schedule.schedule_next_dial(ended_at);
            let redial_window_end = current_transfer_redial.started_at + REDIAL_WINDOW_DURATION;
            if redial_schedule
                .get_next_dial_at()
                .is_some_and(|next_dial_at| next_dial_at >= redial_window_end)
            {
                return Err(attempt_error);
            }
            current_transfer_redial
        }
        _ => TransferRedial::from_connection_end_at(ended_at),
    };
    eprintln!(
        "koshi {verb_name}: {} koshi dials again.",
        end_sentence(&attempt_error.to_string())
    );
    next_transfer_redial.redial_schedule.wait_for_next_dial();
    *transfer_redial = Some(next_transfer_redial);
    Ok(())
}

/// The refusal a token that reaches one session gets from `koshi <verb_name>
/// --remote`.
fn build_one_session_token_refusal(verb_name: &str) -> CliError {
    CliError::Runtime {
        detail: format!(
            "this token reaches one session. `koshi {verb_name} --remote` needs a token for the whole machine"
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
    paths.iter().map(|path| resolve_path_name(path)).collect()
}

/// The last component of `path`, or `path` itself when it has none:
/// `/home/user/report.pdf` gives `report.pdf`, and `/` gives `/`.
fn resolve_path_name(path: &str) -> String {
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

/// What a Ctrl+C during `koshi upload --remote` reports.
struct UploadInterrupt {
    /// The upload's name, such as `shot.png` or `shot.png and 2 more`.
    upload_subject: String,
    /// The bytes of every file the upload sends.
    total_byte_count: u64,
    /// The bytes the server holds, as the last progress report gave them.
    held_byte_count: Arc<AtomicU64>,
    /// The stop of the running attempt.
    transfer_stop: Arc<TransferStop>,
}

impl UploadInterrupt {
    /// Lock standard error, stop the running attempt
    /// ([`TransferStop::stop`]), erase the progress line, print `koshi:
    /// stopped uploading <name> after <sent> of <total>; run it again to start
    /// over` on standard error, and end the process with exit code `130`
    /// ([`CliExitCode::Interrupted`]). The lock on standard error is held
    /// through the exit: a write to standard error from another thread waits
    /// until the process ends.
    fn end_process(&self) -> ! {
        let mut standard_error = std::io::stderr().lock();
        self.transfer_stop.stop();
        let interrupt_error = CliError::Interrupted {
            detail: format_upload_stop_text(
                &self.upload_subject,
                self.held_byte_count.load(Ordering::SeqCst),
                self.total_byte_count,
            ),
        };
        if standard_error.is_terminal() {
            let _ = standard_error.write_all(ERASE_LINE_BYTES);
        }
        let _ = writeln!(
            standard_error,
            "koshi: {}",
            end_sentence(&interrupt_error.to_string())
        );
        std::process::exit(CliExitCode::from(&interrupt_error).get_exit_code());
    }
}

/// The sentence a Ctrl+C during `koshi upload --remote` prints:
/// `shot.png`, 1000000 and 2100000 give `stopped uploading shot.png after
/// 1.0 MB of 2.1 MB; run it again to start over`.
fn format_upload_stop_text(
    upload_subject: &str,
    held_byte_count: u64,
    total_byte_count: u64,
) -> String {
    format!(
        "stopped uploading {upload_subject} after {} of {}. Run it again to start over",
        format_byte_count(held_byte_count),
        format_byte_count(total_byte_count)
    )
}

/// End the process through [`UploadInterrupt::end_process`] on the first
/// Ctrl+C from here on: `SIGINT` on Linux and macOS, read on a thread of its
/// own.
///
/// # Errors
/// The error of the `SIGINT` registration.
#[cfg(unix)]
fn watch_for_upload_interrupt(upload_interrupt: UploadInterrupt) -> std::io::Result<()> {
    let mut interrupt_signals = signal_hook::iterator::Signals::new([signal_hook::consts::SIGINT])?;
    std::thread::Builder::new()
        .name("koshi-upload-interrupt".to_string())
        .spawn(move || {
            if interrupt_signals.forever().next().is_some() {
                upload_interrupt.end_process();
            }
        })?;
    Ok(())
}

/// The upload a Ctrl+C ends, read by [`handle_console_control_event`].
#[cfg(windows)]
static WATCHED_UPLOAD_INTERRUPT: std::sync::OnceLock<UploadInterrupt> = std::sync::OnceLock::new();

/// End the process through [`UploadInterrupt::end_process`] on the first
/// Ctrl+C or Ctrl+Break from here on, through a console control handler on
/// Windows.
///
/// # Errors
/// The error of `SetConsoleCtrlHandler`, and an error when a handler was
/// already set in this process.
#[cfg(windows)]
fn watch_for_upload_interrupt(upload_interrupt: UploadInterrupt) -> std::io::Result<()> {
    if WATCHED_UPLOAD_INTERRUPT.set(upload_interrupt).is_err() {
        return Err(std::io::Error::other(
            "an upload already watches for Ctrl+C",
        ));
    }
    // SAFETY: `handle_console_control_event` has the signature
    // `SetConsoleCtrlHandler` calls, and stays loaded for the whole process.
    let is_added = unsafe {
        windows_sys::Win32::System::Console::SetConsoleCtrlHandler(
            Some(handle_console_control_event),
            1,
        )
    };
    if is_added == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Answer a console control event on the thread Windows starts for it: a
/// Ctrl+C or a Ctrl+Break ends the process through
/// [`UploadInterrupt::end_process`]. Every other event returns `0`, and the
/// next handler takes it.
#[cfg(windows)]
unsafe extern "system" fn handle_console_control_event(control_event: u32) -> i32 {
    use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT};

    if control_event != CTRL_C_EVENT && control_event != CTRL_BREAK_EVENT {
        return 0;
    }
    match WATCHED_UPLOAD_INTERRUPT.get() {
        Some(upload_interrupt) => upload_interrupt.end_process(),
        None => 0,
    }
}

/// The transfer progress on a [`ProgressLine`] of standard error: the bytes
/// held, the total, and the rate.
struct TransferProgressLine {
    /// The line the progress shows on.
    progress_line: ProgressLine,
    /// When the rate count started, and the bytes held then.
    rate_start: Option<(Instant, u64)>,
    /// When the last progress line was written.
    last_written_at: Option<Instant>,
}

impl TransferProgressLine {
    /// The transfer progress on this process's standard error.
    fn for_standard_error() -> Self {
        TransferProgressLine {
            progress_line: ProgressLine::from_stderr(),
            rate_start: None,
            last_written_at: None,
        }
    }

    /// Erase the progress, then write `line_text` and a line end.
    fn write_line(&mut self, line_text: &str) {
        self.progress_line.write_line(line_text);
    }

    /// Count the rate from the next progress line on, with the bytes held
    /// that the next progress line names.
    fn restart_rate(&mut self) {
        self.rate_start = None;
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
        self.progress_line.show_text(&format_progress_text(
            progress_label,
            held_byte_count,
            total_byte_count,
            bytes_per_second,
        ));
        self.last_written_at = Some(current_time);
    }

    /// Erase the progress that shows.
    fn clear(&mut self) {
        self.progress_line.clear();
    }
}
