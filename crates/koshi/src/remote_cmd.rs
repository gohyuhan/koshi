//! The `koshi remote` commands: save a server, change one, list the servers
//! this machine has saved, forget one, and replace the secret of one.
//!
//! Every verb reads the saved-server store on this machine. The ones that
//! change it read it again under a lock, apply the change, and write it back
//! through koshi's atomic replace. A change another koshi makes meanwhile is
//! never written over. A listing never prints a secret.
//!
//! `new` and `edit` ask four questions in turn — the name, the addresses, the
//! fingerprint of the server's certificate, and the secret — and then dial the
//! server once to check that one of the addresses presents that certificate and
//! admits the secret. A server that does not pass is named, and the user
//! answers whether to save what they typed anyway. Either way the saved server
//! holds the fingerprint the user typed.
//!
//! An answer with the shape of a secret, 64 lowercase hex characters once its
//! surrounding whitespace is trimmed, is never printed back. Of the other
//! refused answers, only three are printed back: a name with the `host:port`
//! shape, a name or an address that another saved server already answers to,
//! and an address given twice. The secret is read without being printed. A
//! fingerprint is typed and offered as `sha256:` followed by 64 lowercase hex
//! characters, and an answer with the shape of a secret is refused at the name
//! and the fingerprint questions. A `SERVER` argument of that shape that
//! matches no saved server, or more than one, is not printed back either.
//!
//! `forget` and `set-secret` open no connection. A server that is switched
//! off is still forgotten, and still takes a fresh secret.

use std::time::SystemTime;

use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_servers::{SavedServer, SavedServerLookup, ServerAddresses, ServerStore};
use koshi_ipc::tls::format_certificate_fingerprint;

use crate::cli::RemoteCommand;
use crate::{output, prompt};
use koshi_link::error::CliError;
use koshi_link::remote_client::{
    self, build_ambiguous_saved_server_error, build_saved_server_not_found_error,
    is_server_address, load_saved_server_store, parse_certificate_fingerprint, prompt_line,
    prompt_secret, update_saved_server_store, validate_saved_server_name, DIAL_TIMEOUT_DURATION,
    REPLY_TIMEOUT_DURATION,
};

#[cfg(test)]
mod tests;

/// The question that asks for the addresses of a server.
const ADDRESSES_PROMPT_LABEL: &str = "addresses, separated by commas";

/// What the check of one server settled on.
#[derive(Debug, PartialEq, Eq)]
enum ServerCheckOutcome {
    /// The server presented the expected certificate and admitted the
    /// secret.
    Passed {
        /// The address the connection opened on.
        reached_address: String,
    },
    /// The check did not pass, and the user said to save what they typed.
    Kept,
    /// The check did not pass, and the user said not to save.
    Discarded,
}

/// Run one `remote` verb against the saved-server store and print the
/// rendered answer.
///
/// The store read here answers the listing and the questions the wizards ask.
/// Every verb that changes the store reads it again through
/// [`koshi_link::remote_client::update_saved_server_store`], which holds it
/// against every other koshi from that read to the write.
///
/// A `SERVER` argument matching no saved server is [`CliError::InvalidArgs`]
/// naming the command that lists what is saved, and that refusal does not
/// repeat an argument with the shape of a secret.
pub fn run_remote_command(command: &RemoteCommand) -> Result<(), CliError> {
    let (_, mut server_store) = load_saved_server_store()?;
    match command {
        RemoteCommand::New => create_saved_server_from_prompts(&server_store),
        RemoteCommand::Edit { server_reference } => {
            edit_saved_server_from_prompts(&mut server_store, server_reference)
        }
        RemoteCommand::List { output_format } => {
            print!(
                "{}",
                output::render_remote_list(&server_store.saved_servers, *output_format)
            );
            Ok(())
        }
        RemoteCommand::Forget { server_reference } => {
            let forgotten_server = update_saved_server_store(|server_store| {
                find_saved_server(server_store, server_reference)?;
                server_store
                    .forget_saved_server(server_reference)
                    .ok_or_else(|| build_saved_server_not_found_error(server_reference))
            })?;
            print!(
                "{}",
                output::render_remote_forget(&forgotten_server.server_addresses)
            );
            Ok(())
        }
        RemoteCommand::SetSecret { server_reference } => {
            // Read first: the prompt names these addresses.
            let server_addresses =
                &find_saved_server(&server_store, server_reference)?.server_addresses;
            let connection_token =
                remote_client::resolve_server_connection_token(&server_addresses.to_string())?;
            update_saved_server_store(|server_store| {
                find_saved_server(server_store, server_reference)?;
                server_store.set_connection_token(server_reference, connection_token);
                Ok(())
            })?;
            print!("{}", output::render_remote_secret(server_addresses));
            Ok(())
        }
    }
}

/// Save one server the user describes: ask for the name, the addresses, the
/// fingerprint of its certificate and the secret, check them against that
/// server, and write the saved server.
///
/// Every answer is needed, and an empty one asks again. A fingerprint that
/// fails [`parse_certificate_fingerprint`] asks again. A saved server whose
/// check did not pass is saved with the fingerprint typed, once the user
/// answers to save it.
///
/// # Errors
/// [`CliError::InvalidArgs`] when the terminal could not be read, when the
/// input ended before an answer arrived, and when the saved server no longer fits
/// the store's naming rules. [`CliError::IpcUnavailable`] when the store could
/// not be read or written.
fn create_saved_server_from_prompts(server_store: &ServerStore) -> Result<(), CliError> {
    println!("every answer is needed. Ctrl-C stops without saving.");
    let server_name = prompt_until_valid_answer("name", None, |entered_name| {
        validate_server_name_available(server_store, entered_name)?;
        Ok(entered_name.to_string())
    })?;
    let server_addresses =
        prompt_until_valid_answer(ADDRESSES_PROMPT_LABEL, None, |entered_addresses| {
            parse_entered_addresses(server_store, entered_addresses)
        })?;
    let certificate_fingerprint =
        prompt_until_valid_answer("fingerprint", None, parse_certificate_fingerprint)?;
    let connection_token = ask_secret(None)?;

    let server_check_outcome = check_saved_server_connection(
        &server_addresses,
        &connection_token,
        &certificate_fingerprint,
        "save it anyway?",
    )?;
    if server_check_outcome == ServerCheckOutcome::Discarded {
        print!("{}", output::render_remote_discarded());
        return Ok(());
    }

    let current_time = SystemTime::now();
    let (last_used_at, last_reached_address) = match server_check_outcome {
        ServerCheckOutcome::Passed { reached_address } => {
            (Some(current_time), Some(reached_address))
        }
        ServerCheckOutcome::Kept | ServerCheckOutcome::Discarded => (None, None),
    };
    let saved_server = SavedServer {
        server_name: Some(server_name),
        server_addresses,
        last_used_at,
        last_reached_address,
        connection_token,
        certificate_fingerprint: Some(certificate_fingerprint),
        added_at: current_time,
    };
    update_saved_server_store(|server_store| save_saved_server(server_store, &saved_server, None))?;
    print!("{}", output::render_remote_saved(&saved_server));
    Ok(())
}

/// Change what one saved server holds: ask for the name, the addresses, the
/// fingerprint of its certificate and the secret with what it holds now
/// offered, check them against that server, and write the saved server back.
///
/// An empty answer keeps the value in brackets, and an empty secret keeps the
/// saved secret. The addresses typed replace every address in brackets. The
/// saved fingerprint is offered as `sha256:` followed by its hex. A saved
/// server holding no fingerprint offers none, and an empty answer to that
/// question asks again. The saved server leaves the store before the questions,
/// so its own name and addresses are free to keep. It goes back once every
/// answer has settled, and nothing is written before that.
///
/// The check requires the fingerprint the answers settled on, and the saved
/// server keeps that fingerprint whether the check passes or the user saves
/// the change anyway.
///
/// The saved server on disk must still hold the name, the addresses, the secret and
/// the fingerprint it held when the questions opened, or nothing is written.
/// The added time comes from the saved server on disk. So do the last-used time
/// and the last reached address when the check did not pass.
///
/// # Errors
/// [`CliError::InvalidArgs`] when `server_reference` names no saved server, when it
/// names more than one, when the terminal could not be read, when the input
/// ended before an answer arrived, when the saved server changed while the questions
/// were open, and when the saved server no longer fits the store's naming rules.
/// [`CliError::IpcUnavailable`] when the store could not be read or written.
fn edit_saved_server_from_prompts(
    server_store: &mut ServerStore,
    server_reference: &str,
) -> Result<(), CliError> {
    let saved_server = find_saved_server(server_store, server_reference)?.clone();
    server_store.forget_saved_server(server_reference);

    println!(
        "press Enter to keep the value in brackets. An empty secret keeps the saved one. \
         Ctrl-C stops without saving."
    );
    let server_name = prompt_until_valid_answer(
        "name",
        saved_server.server_name.as_deref(),
        |entered_name| {
            if !entered_name.is_empty() {
                validate_server_name_available(server_store, entered_name)?;
            }
            Ok(entered_name.to_string())
        },
    )?;
    let server_addresses = prompt_until_valid_answer(
        ADDRESSES_PROMPT_LABEL,
        Some(&saved_server.server_addresses.to_string()),
        |entered_addresses| parse_entered_addresses(server_store, entered_addresses),
    )?;
    let saved_certificate_fingerprint_text = saved_server
        .certificate_fingerprint
        .as_deref()
        .map(format_certificate_fingerprint);
    let certificate_fingerprint = prompt_until_valid_answer(
        "fingerprint",
        saved_certificate_fingerprint_text.as_deref(),
        parse_certificate_fingerprint,
    )?;
    let connection_token = ask_secret(Some(&saved_server.connection_token))?;

    let server_check_outcome = check_saved_server_connection(
        &server_addresses,
        &connection_token,
        &certificate_fingerprint,
        "save the change anyway?",
    )?;
    if server_check_outcome == ServerCheckOutcome::Discarded {
        print!("{}", output::render_remote_discarded());
        return Ok(());
    }

    let current_time = SystemTime::now();
    let updated_saved_server = update_saved_server_store(|server_store| {
        let disk_saved_server =
            find_unchanged_saved_server(server_store, server_reference, &saved_server)?;
        let (last_used_at, last_reached_address) = match server_check_outcome {
            ServerCheckOutcome::Passed { reached_address } => {
                (Some(current_time), Some(reached_address))
            }
            ServerCheckOutcome::Kept | ServerCheckOutcome::Discarded => (
                disk_saved_server.last_used_at,
                disk_saved_server.last_reached_address,
            ),
        };
        let updated_saved_server = SavedServer {
            server_name: (!server_name.is_empty()).then_some(server_name),
            server_addresses,
            last_reached_address,
            connection_token,
            certificate_fingerprint: Some(certificate_fingerprint),
            added_at: disk_saved_server.added_at,
            last_used_at,
        };
        save_saved_server(server_store, &updated_saved_server, Some(server_reference))?;
        Ok(updated_saved_server)
    })?;
    print!("{}", output::render_remote_updated(&updated_saved_server));
    Ok(())
}

/// The saved server `server_reference` names in `server_store`, when it is still the
/// `saved_server_snapshot` the
/// questions were answered against.
///
/// The name, the addresses, the secret and the fingerprint are compared. The
/// last-used time and the added time are not: a saved server another koshi only
/// dialled still passes.
///
/// # Errors
/// [`CliError::InvalidArgs`] when `server_reference` names no saved server, when it names more
/// than one, and when one of the four compared values changed.
fn find_unchanged_saved_server(
    server_store: &ServerStore,
    server_reference: &str,
    saved_server_snapshot: &SavedServer,
) -> Result<SavedServer, CliError> {
    let current_saved_server = find_saved_server(server_store, server_reference)?;
    if current_saved_server.server_name != saved_server_snapshot.server_name
        || current_saved_server.server_addresses != saved_server_snapshot.server_addresses
        || current_saved_server.connection_token != saved_server_snapshot.connection_token
        || current_saved_server.certificate_fingerprint
            != saved_server_snapshot.certificate_fingerprint
    {
        return Err(CliError::InvalidArgs {
            detail: format!(
                "{server_reference} changed while the questions were open, so nothing was \
                 saved; run `koshi remote edit {server_reference}` again"
            ),
        });
    }
    Ok(current_saved_server.clone())
}

/// Put `saved_server` in `server_store`, replacing the saved server named by
/// `replaced_server_reference`.
///
/// The replaced saved server leaves before the checks, so `saved_server` may keep its name
/// and its addresses. A refusal leaves `server_store` as it was. The store is not
/// written; the caller does that.
///
/// # Errors
/// [`CliError::InvalidArgs`] when `replaced_server_reference` names no saved
/// server or more than one, and when another saved server answers to
/// `saved_server`'s name or to one of its addresses.
fn save_saved_server(
    server_store: &mut ServerStore,
    saved_server: &SavedServer,
    replaced_server_reference: Option<&str>,
) -> Result<(), CliError> {
    let mut updated_server_store = server_store.clone();
    if let Some(replaced_server_reference) = replaced_server_reference {
        find_saved_server(&updated_server_store, replaced_server_reference)?;
        updated_server_store.forget_saved_server(replaced_server_reference);
    }
    if let Some(server_name) = saved_server.server_name.as_deref() {
        validate_server_name_available(&updated_server_store, server_name)?;
    }
    for server_address in saved_server.server_addresses.list_addresses() {
        validate_saved_server_address_is_available(&updated_server_store, server_address)?;
    }
    updated_server_store
        .save_server(saved_server.clone())
        .map_err(|taken| CliError::InvalidArgs {
            detail: taken.to_string(),
        })?;
    *server_store = updated_server_store;
    Ok(())
}

/// Ask for one value until `parse_entered_answer` accepts it, and return the
/// value it gives.
///
/// `previous_answer` is printed in brackets, and an empty answer keeps it.
/// With no `previous_answer` an empty answer uses the empty string, which
/// `parse_entered_answer` checks. Surrounding whitespace is trimmed. A
/// `parse_entered_answer` failure prints its reason and the question is asked
/// again.
///
/// Example — `prompt_until_valid_answer("name", Some("work"), …)` prints `name [work]: `, and
/// pressing Enter settles on what `parse_entered_answer` gives for `work`.
///
/// # Errors
/// [`CliError::InvalidArgs`] when the terminal could not be read, and when the
/// input ended before an answer arrived.
fn prompt_until_valid_answer<Answer>(
    prompt_label: &str,
    previous_answer: Option<&str>,
    parse_entered_answer: impl Fn(&str) -> Result<Answer, CliError>,
) -> Result<Answer, CliError> {
    let prompt_text = match previous_answer {
        Some(previous_answer) => format!("{prompt_label} [{previous_answer}]: "),
        None => format!("{prompt_label}: "),
    };
    loop {
        let entered_line = prompt_line(&prompt_text)?;
        let entered_answer = entered_line.trim();
        let accepted_answer = if entered_answer.is_empty() {
            previous_answer.unwrap_or_default()
        } else {
            entered_answer
        };
        match parse_entered_answer(accepted_answer) {
            Ok(settled_answer) => return Ok(settled_answer),
            Err(parse_error) => eprintln!("koshi: {parse_error}"),
        }
    }
}

/// Ask for the secret to present to the server, without printing what is
/// typed.
///
/// `previous_connection_token` is the saved secret an empty answer keeps. With no
/// `previous_connection_token` an
/// empty answer asks again.
///
/// # Errors
/// [`CliError::InvalidArgs`] when the terminal could not be read, and when the
/// input ended before an answer arrived.
fn ask_secret(
    previous_connection_token: Option<&ConnectionToken>,
) -> Result<ConnectionToken, CliError> {
    loop {
        let entered_secret = prompt_secret("secret: ")?;
        if !entered_secret.is_empty() {
            return Ok(ConnectionToken::from_secret(entered_secret));
        }
        match previous_connection_token {
            Some(saved_connection_token) => return Ok(saved_connection_token.clone()),
            None => eprintln!("koshi: a secret is needed; paste the one the grant handed out"),
        }
    }
}

/// Dial the server at `server_addresses` once to check that one of them
/// presents the certificate `expected_certificate_fingerprint` names and admits
/// `connection_token`, and ask `confirmation_prompt` when none does. With more
/// than one address, a check that passes prints the address that answered.
///
/// The connection closes as soon as the server admits the secret. No session
/// is listed, and a server serving no session passes this check.
///
/// # Errors
/// [`CliError::InvalidArgs`] when the terminal could not be read, and when the
/// input ended before an answer to `confirmation_prompt` arrived.
fn check_saved_server_connection(
    server_addresses: &ServerAddresses,
    connection_token: &ConnectionToken,
    expected_certificate_fingerprint: &str,
    confirmation_prompt: &str,
) -> Result<ServerCheckOutcome, CliError> {
    println!("checking {server_addresses} …");
    match remote_client::connect_remote_server(
        server_addresses.list_addresses(),
        connection_token,
        None,
        expected_certificate_fingerprint,
        DIAL_TIMEOUT_DURATION,
        Some(REPLY_TIMEOUT_DURATION),
        None,
        || {},
    ) {
        Ok(remote_link) => {
            let reached_address = remote_link.server_address;
            if server_addresses.list_addresses().len() > 1 {
                println!("{reached_address} answered.");
            }
            Ok(ServerCheckOutcome::Passed { reached_address })
        }
        Err(connection_error) => {
            eprintln!("koshi: {}", CliError::from(connection_error));
            if read_confirmation_answer(confirmation_prompt)? {
                Ok(ServerCheckOutcome::Kept)
            } else {
                Ok(ServerCheckOutcome::Discarded)
            }
        }
    }
}

/// Ask `confirmation_prompt` and answer it with [`prompt::is_yes_answer`].
///
/// # Errors
/// [`CliError::InvalidArgs`] when the terminal could not be read, and when the
/// input ended before an answer arrived.
fn read_confirmation_answer(confirmation_prompt: &str) -> Result<bool, CliError> {
    let entered_answer = prompt_line(&format!("{confirmation_prompt} [y/N]: "))?;
    Ok(prompt::is_yes_answer(&entered_answer))
}

/// `Ok(())` when `server_name` is a word this store can give to a saved server.
///
/// # Errors
/// [`CliError::InvalidArgs`] when `server_name` is empty, when it has the shape of an
/// address, and when another saved server already answers to it by its own name or
/// one of its addresses.
fn validate_server_name_available(
    server_store: &ServerStore,
    server_name: &str,
) -> Result<(), CliError> {
    if server_name.is_empty() {
        return Err(CliError::InvalidArgs {
            detail: "a name is needed, such as work".to_string(),
        });
    }
    validate_saved_server_name(server_name)?;
    validate_saved_server_reference_is_available(
        server_store,
        server_name,
        "run `koshi remote list` and pick another name",
    )
}

/// The addresses `entered_addresses` names, separated by commas, when this store
/// can give every one of them to a saved server. Whitespace around an address is
/// dropped.
///
/// Example — `192.0.2.20:7654, desk.local:7654` gives two addresses.
///
/// # Errors
/// [`CliError::InvalidArgs`] when
/// [`validate_saved_server_address_is_available`] refuses one, when one is
/// given twice, and when there are more than
/// [`MAX_SERVER_ADDRESS_COUNT`](koshi_ipc::remote_servers::MAX_SERVER_ADDRESS_COUNT).
fn parse_entered_addresses(
    server_store: &ServerStore,
    entered_addresses: &str,
) -> Result<ServerAddresses, CliError> {
    let mut server_addresses = Vec::new();
    for entered_address in entered_addresses.split(',') {
        let server_address = entered_address.trim();
        validate_saved_server_address_is_available(server_store, server_address)?;
        server_addresses.push(server_address.to_string());
    }
    ServerAddresses::try_from(server_addresses).map_err(|addresses_error| CliError::InvalidArgs {
        detail: addresses_error.to_string(),
    })
}

/// `Ok(())` when `server_address` is an address this store can give to a saved server.
///
/// # Errors
/// [`CliError::InvalidArgs`] when `server_address` is not `host:port`, naming
/// the shape and not `server_address`, and when another saved server already
/// answers to it by its own name or one of its addresses.
fn validate_saved_server_address_is_available(
    server_store: &ServerStore,
    server_address: &str,
) -> Result<(), CliError> {
    if !is_server_address(server_address) {
        return Err(CliError::InvalidArgs {
            detail: "an address is host:port, such as laptop.local:7654".to_string(),
        });
    }
    validate_saved_server_reference_is_available(
        server_store,
        server_address,
        &format!("run `koshi remote edit {server_address}` to change it"),
    )
}

/// `Ok(())` when no saved server in `server_store` answers to `server_reference`.
///
/// # Errors
/// [`CliError::InvalidArgs`] naming `server_reference` and ending in `remedy` when a
/// saved server answers to it by its own name or one of its addresses.
fn validate_saved_server_reference_is_available(
    server_store: &ServerStore,
    server_reference: &str,
    remedy: &str,
) -> Result<(), CliError> {
    match server_store.find_saved_server(server_reference) {
        SavedServerLookup::NotSaved => Ok(()),
        SavedServerLookup::Saved(_) | SavedServerLookup::Ambiguous => Err(CliError::InvalidArgs {
            detail: format!("{server_reference} already answers for a saved server; {remedy}"),
        }),
    }
}

/// The one saved server `server_reference` names.
///
/// # Errors
/// [`build_saved_server_not_found_error`] when nothing is saved under that
/// word, and [`build_ambiguous_saved_server_error`] when more than one saved
/// server answers to it.
fn find_saved_server<'a>(
    server_store: &'a ServerStore,
    server_reference: &str,
) -> Result<&'a SavedServer, CliError> {
    match server_store.find_saved_server(server_reference) {
        SavedServerLookup::Saved(saved_server) => Ok(saved_server),
        SavedServerLookup::NotSaved => Err(build_saved_server_not_found_error(server_reference)),
        SavedServerLookup::Ambiguous => Err(build_ambiguous_saved_server_error(server_reference)),
    }
}
