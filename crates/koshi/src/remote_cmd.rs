//! The `koshi remote` commands: change a saved server, list the servers this
//! machine has saved, and forget one. `koshi join --invite` saves a server.
//!
//! Every verb reads the saved-server store on this machine. The ones that
//! change it read it again under a lock, apply the change, and write it back
//! through koshi's atomic replace. A change another koshi makes meanwhile is
//! never written over. A listing never prints a secret.
//!
//! `edit` asks for the name and the addresses, and then dials the server once to
//! check that one of the addresses presents the saved certificate and admits the
//! saved secret. When none does, the user answers whether to save the change
//! anyway.
//!
//! An answer with the shape of a secret, 64 lowercase hex characters once its
//! surrounding whitespace is trimmed, is never printed back. Of the other
//! refused answers, only three are printed back: a name with the `host:port`
//! shape, a name or an address that another saved server already answers to,
//! and an address given twice. A `SERVER` argument with the shape of a secret
//! that matches no saved server, or more than one, is not printed back either.
//!
//! `forget` opens no connection. A server that is switched off is still
//! forgotten.

use std::time::SystemTime;

use koshi_core::notification::end_sentence;
use koshi_ipc::remote_servers::{
    AccessEnd, SavedServer, SavedServerLookup, ServerAddresses, ServerStore,
};

use crate::cli::RemoteCommand;
use crate::{output, prompt};
use koshi_link::error::CliError;
use koshi_link::remote_client::{
    self, build_ambiguous_saved_server_error, build_missing_fingerprint_error,
    build_saved_server_not_found_error, format_saved_server_label, is_server_address,
    load_saved_server_store, prompt_line, update_saved_server_store, validate_saved_server_name,
    DIAL_TIMEOUT_DURATION, REPLY_TIMEOUT_DURATION,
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
        /// When the server said the access ends.
        access_end: AccessEnd,
    },
    /// The check did not pass, and the user said to save what they typed.
    Kept,
    /// The check did not pass, and the user said not to save.
    Discarded,
}

/// Run one `remote` verb against the saved-server store and print the
/// rendered answer.
///
/// The store read here answers the listing and the questions `edit` asks.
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
    }
}

/// Change what one saved server holds: ask for the name and the addresses with
/// what it holds now offered, check them against that server, and write the
/// saved server back.
///
/// An empty answer keeps the value in brackets. The addresses typed replace
/// every address in brackets. The secret and the certificate fingerprint stay.
/// The saved server leaves `server_store` before the questions, so its own name
/// and addresses are free to keep. It goes back once every answer has settled,
/// and nothing is written before that.
///
/// A server whose join is pending is not checked, and the join stays pending. An
/// address that the answer leaves out is no address of its codes any more.
///
/// The saved server on disk must still hold the name, the addresses, the secret
/// and the fingerprint it held when the questions opened, or nothing is written.
/// The other values come from the saved server on disk. A check that passed
/// stamps the last-used time, the last reached address and the end of the access.
///
/// # Errors
/// [`CliError::InvalidArgs`] when `server_reference` names no saved server, when it
/// names more than one, when that server holds no certificate fingerprint, when
/// the terminal could not be read, when the input ended before an answer arrived,
/// when the saved server changed while the questions were open, and when the
/// saved server no longer fits the store's naming rules.
/// [`CliError::IpcUnavailable`] when the store could not be read or written.
fn edit_saved_server_from_prompts(
    server_store: &mut ServerStore,
    server_reference: &str,
) -> Result<(), CliError> {
    let saved_server = find_saved_server(server_store, server_reference)?.clone();
    let Some(certificate_fingerprint) = saved_server.certificate_fingerprint.as_deref() else {
        return Err(build_missing_fingerprint_error(&format_saved_server_label(
            &saved_server,
        )));
    };
    server_store.forget_saved_server(server_reference);

    println!("press Enter to keep the value in brackets. Ctrl-C stops without saving.");
    let server_name = prompt_until_valid_answer(
        "name",
        saved_server.server_name.as_deref().unwrap_or_default(),
        |entered_name| {
            if !entered_name.is_empty() {
                validate_server_name_available(server_store, entered_name)?;
            }
            Ok(entered_name.to_string())
        },
    )?;
    let server_addresses = prompt_until_valid_answer(
        ADDRESSES_PROMPT_LABEL,
        &saved_server.server_addresses.to_string(),
        |entered_addresses| parse_entered_addresses(server_store, entered_addresses, &saved_server),
    )?;

    let server_check_outcome = if saved_server.pending_join.is_some() {
        println!("that machine has not answered the join yet. The next connection finishes it.");
        ServerCheckOutcome::Kept
    } else {
        check_saved_server_connection(&saved_server, &server_addresses, certificate_fingerprint)?
    };
    if server_check_outcome == ServerCheckOutcome::Discarded {
        print!("{}", output::render_remote_discarded());
        return Ok(());
    }

    let updated_saved_server = update_saved_server_store(|server_store| {
        let mut updated_saved_server =
            find_unchanged_saved_server(server_store, server_reference, &saved_server)?;
        updated_saved_server.server_name = (!server_name.is_empty()).then_some(server_name);
        updated_saved_server.server_addresses = server_addresses;
        if let ServerCheckOutcome::Passed {
            reached_address,
            access_end,
        } = server_check_outcome
        {
            updated_saved_server.last_used_at = Some(SystemTime::now());
            updated_saved_server.last_reached_address = Some(reached_address);
            updated_saved_server.access_end = Some(access_end);
        }
        replace_saved_server(server_store, server_reference, &updated_saved_server)?;
        Ok(updated_saved_server)
    })?;
    print!("{}", output::render_remote_updated(&updated_saved_server));
    Ok(())
}

/// The saved server `server_reference` names in `server_store`, when it is still
/// the `saved_server_snapshot` the questions were answered against.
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
                "{server_reference} changed while the questions were open, so nothing was saved. Run `koshi remote edit {server_reference}` again"
            ),
        });
    }
    Ok(current_saved_server.clone())
}

/// Put `saved_server` in `server_store` in place of the saved server that
/// `replaced_server_reference` names.
///
/// The replaced saved server leaves before the checks, so `saved_server` may keep
/// its name and its addresses. An address that only the replaced saved server
/// holds leaves the pending invite codes of that machine too
/// ([`ServerStore::remove_replaced_invite_addresses`]). A refusal leaves
/// `server_store` as it was. The store is not written; the caller does that.
///
/// # Errors
/// [`CliError::InvalidArgs`] when `replaced_server_reference` names no saved
/// server or more than one, when another saved server answers to
/// `saved_server`'s name, and when [`validate_saved_server_address_is_available`]
/// refuses one of its addresses.
fn replace_saved_server(
    server_store: &mut ServerStore,
    replaced_server_reference: &str,
    saved_server: &SavedServer,
) -> Result<(), CliError> {
    let mut updated_server_store = server_store.clone();
    let replaced_server = find_saved_server(server_store, replaced_server_reference)?;
    updated_server_store.forget_saved_server(replaced_server_reference);
    if let Some(server_name) = saved_server.server_name.as_deref() {
        validate_server_name_available(&updated_server_store, server_name)?;
    }
    for server_address in saved_server.server_addresses.list_addresses() {
        validate_saved_server_address_is_available(
            &updated_server_store,
            server_address,
            saved_server,
        )?;
    }
    updated_server_store
        .save_server(saved_server.clone())
        .map_err(|taken| CliError::InvalidArgs {
            detail: taken.to_string(),
        })?;
    updated_server_store.remove_replaced_invite_addresses(replaced_server, saved_server);
    *server_store = updated_server_store;
    Ok(())
}

/// Ask for one value until `parse_entered_answer` accepts it, and return the
/// value it gives.
///
/// `previous_answer` is printed in brackets unless it is empty, and an empty
/// answer keeps it. Surrounding whitespace is trimmed. A `parse_entered_answer` failure prints its
/// reason and the question is asked again.
///
/// Example — `prompt_until_valid_answer("name", "work", …)` prints `name [work]: `,
/// and pressing Enter settles on what `parse_entered_answer` gives for `work`.
///
/// # Errors
/// [`CliError::InvalidArgs`] when the terminal could not be read, and when the
/// input ended before an answer arrived.
fn prompt_until_valid_answer<Answer>(
    prompt_label: &str,
    previous_answer: &str,
    parse_entered_answer: impl Fn(&str) -> Result<Answer, CliError>,
) -> Result<Answer, CliError> {
    let prompt_text = if previous_answer.is_empty() {
        format!("{prompt_label}: ")
    } else {
        format!("{prompt_label} [{previous_answer}]: ")
    };
    loop {
        let entered_line = prompt_line(&prompt_text)?;
        let entered_answer = entered_line.trim();
        let accepted_answer = if entered_answer.is_empty() {
            previous_answer
        } else {
            entered_answer
        };
        match parse_entered_answer(accepted_answer) {
            Ok(settled_answer) => return Ok(settled_answer),
            Err(parse_error) => eprintln!("{}", end_sentence(&format!("koshi: {parse_error}"))),
        }
    }
}

/// Dial `saved_server` at `server_addresses` once to check that one of them
/// presents the certificate `certificate_fingerprint` names and admits its
/// secret, and ask whether to save the change when none does. With more than one
/// address, a check that passes prints the address that answered.
///
/// The connection closes as soon as the server admits the secret. No session
/// is listed, and a server serving no session passes this check.
///
/// # Errors
/// [`CliError::InvalidArgs`] when the terminal could not be read, and when the
/// input ended before an answer arrived.
fn check_saved_server_connection(
    saved_server: &SavedServer,
    server_addresses: &ServerAddresses,
    certificate_fingerprint: &str,
) -> Result<ServerCheckOutcome, CliError> {
    println!("checking {server_addresses} …");
    match remote_client::connect_remote_server(
        server_addresses.list_addresses(),
        &saved_server.connection_token,
        &format_saved_server_label(saved_server),
        certificate_fingerprint,
        None,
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
            Ok(ServerCheckOutcome::Passed {
                reached_address,
                access_end: AccessEnd::from_access_term(remote_link.access_term, SystemTime::now()),
            })
        }
        Err(connection_error) => {
            eprintln!("koshi: {}", CliError::from(connection_error));
            let entered_answer = prompt_line("save the change anyway? [y/N]: ")?;
            if prompt::is_yes_answer(&entered_answer) {
                Ok(ServerCheckOutcome::Kept)
            } else {
                Ok(ServerCheckOutcome::Discarded)
            }
        }
    }
}

/// `Ok(())` when `server_name` is a word this store can give to a saved server.
///
/// # Errors
/// [`CliError::InvalidArgs`] when [`validate_saved_server_name`] refuses
/// `server_name`, and when another saved server already answers to it by its own
/// name or one of its addresses.
fn validate_server_name_available(
    server_store: &ServerStore,
    server_name: &str,
) -> Result<(), CliError> {
    validate_saved_server_name(server_name)?;
    match server_store.find_saved_server(server_name) {
        SavedServerLookup::NotSaved => Ok(()),
        SavedServerLookup::Saved(_) | SavedServerLookup::Ambiguous => Err(CliError::InvalidArgs {
            detail: format!(
                "{server_name} already answers for a saved server. Run `koshi remote list` and pick another name"
            ),
        }),
    }
}

/// The addresses `entered_addresses` names, separated by commas, when this store
/// can give every one of them to `edited_server`. Whitespace around an address is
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
    edited_server: &SavedServer,
) -> Result<ServerAddresses, CliError> {
    let mut server_addresses = Vec::new();
    for entered_address in entered_addresses.split(',') {
        let server_address = entered_address.trim();
        validate_saved_server_address_is_available(server_store, server_address, edited_server)?;
        server_addresses.push(server_address.to_string());
    }
    ServerAddresses::try_from(server_addresses).map_err(|addresses_error| CliError::InvalidArgs {
        detail: addresses_error.to_string(),
    })
}

/// `Ok(())` when `server_address` is an address `edited_server` can have beside the
/// saved servers in `server_store`, which does not hold `edited_server`.
///
/// Two machines on two networks can have the same address, so an address of a
/// saved server with another certificate fingerprint passes. Example — with
/// `home` at `192.0.2.20:7654`, `office`, another machine, can move there.
///
/// # Errors
/// [`CliError::InvalidArgs`] when `server_address` is not `host:port`, naming
/// the shape and not `server_address`. The same error when it is the name of a
/// saved server, and when a saved server with the fingerprint of
/// `edited_server`, or with none, holds it.
fn validate_saved_server_address_is_available(
    server_store: &ServerStore,
    server_address: &str,
    edited_server: &SavedServer,
) -> Result<(), CliError> {
    if !is_server_address(server_address) {
        return Err(CliError::InvalidArgs {
            detail: "an address is host:port, such as laptop.local:7654".to_string(),
        });
    }
    let is_address_taken = server_store.saved_servers.iter().any(|other_server| {
        other_server.server_name.as_deref() == Some(server_address)
            || (other_server.server_addresses.has_address(server_address)
                && !other_server.is_other_machine(edited_server))
    });
    if is_address_taken {
        return Err(CliError::InvalidArgs {
            detail: format!(
                "{server_address} already answers for a saved server. Run `koshi remote edit {server_address}` to change it"
            ),
        });
    }
    Ok(())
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
