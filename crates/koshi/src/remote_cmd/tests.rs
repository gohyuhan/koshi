//! Tests for the `remote` verbs: how the subcommands parse, what each answer
//! renders to, that no rendering prints a secret, which names and addresses a
//! saved server may take, what the store a settled saved server goes into
//! holds, that a refused placement changes nothing, and which change another
//! koshi made while the questions were open refuses an edit.

use super::*;

use std::time::{Duration, SystemTime};

use clap::Parser;
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_servers::{SavedServer, ServerAddresses};

use crate::cli::{Cli, CliCommand, OutputFormat};

/// The parsed `remote` subcommand of `argument_values`.
fn parse_test_remote_command(argument_values: &[&str]) -> RemoteCommand {
    match Cli::try_parse_from(argument_values)
        .expect("argv must parse")
        .command
        .expect("argv must carry a subcommand")
    {
        CliCommand::Remote { command } => command,
        unexpected_command => {
            panic!("argv must parse as a remote verb, got {unexpected_command:?}")
        }
    }
}

/// The moment `elapsed_seconds` after the Unix epoch.
fn build_test_system_time_at_seconds(elapsed_seconds: u64) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(elapsed_seconds)
}

/// Two saved servers: one named and used, one unnamed and never used.
fn build_two_saved_server_records() -> Vec<SavedServer> {
    vec![
        SavedServer {
            server_name: Some("work".to_string()),
            server_addresses: ServerAddresses::from_single_address("laptop.local:7654".to_string()),
            last_reached_address: None,
            connection_token: ConnectionToken::from_secret("f00d"),
            certificate_fingerprint: Some("aa".repeat(32)),
            added_at: build_test_system_time_at_seconds(10),
            last_used_at: Some(build_test_system_time_at_seconds(20)),
        },
        SavedServer {
            server_name: None,
            server_addresses: ServerAddresses::from_single_address("192.0.2.4:7654".to_string()),
            last_reached_address: None,
            connection_token: ConnectionToken::from_secret("beef"),
            certificate_fingerprint: Some("bb".repeat(32)),
            added_at: build_test_system_time_at_seconds(30),
            last_used_at: None,
        },
    ]
}

#[test]
fn a_bare_listing_takes_the_table_format() {
    assert_eq!(
        parse_test_remote_command(&["koshi", "remote", "list"]),
        RemoteCommand::List {
            output_format: OutputFormat::Table
        }
    );
}

#[test]
fn a_listing_takes_the_json_format_flag() {
    assert_eq!(
        parse_test_remote_command(&["koshi", "remote", "list", "--format", "json"]),
        RemoteCommand::List {
            output_format: OutputFormat::Json
        }
    );
}

#[test]
fn a_forget_takes_the_server_it_drops() {
    assert_eq!(
        parse_test_remote_command(&["koshi", "remote", "forget", "work"]),
        RemoteCommand::Forget {
            server_reference: "work".to_string()
        }
    );
}

#[test]
fn a_set_secret_takes_the_server_whose_secret_is_replaced() {
    assert_eq!(
        parse_test_remote_command(&["koshi", "remote", "set-secret", "laptop.local:7654"]),
        RemoteCommand::SetSecret {
            server_reference: "laptop.local:7654".to_string()
        }
    );
}

#[test]
fn a_forget_with_no_server_is_a_usage_error() {
    let parse_error =
        Cli::try_parse_from(["koshi", "remote", "forget"]).expect_err("argv must not parse");
    assert_eq!(parse_error.exit_code(), 2);
}

#[test]
fn a_listing_renders_one_table_row_per_saved_server_with_an_absent_value_as_a_dash() {
    assert_eq!(
        output::render_remote_list(&build_two_saved_server_records(), OutputFormat::Table),
        format!(
            "name  addresses          fingerprint{}  last_used\n\
             work  laptop.local:7654  sha256:{}  1970-01-01T00:00:20Z\n\
             -     192.0.2.4:7654     sha256:{}  -\n",
            " ".repeat("sha256:".len() + 64 - "fingerprint".len()),
            "aa".repeat(32),
            "bb".repeat(32)
        )
    );
}

#[test]
fn a_listing_renders_every_saved_server_as_json_with_the_time_the_table_prints() {
    assert_eq!(
        output::render_remote_list(&build_two_saved_server_records(), OutputFormat::Json),
        format!(
            r#"[
  {{
    "server_name": "work",
    "server_addresses": [
      "laptop.local:7654"
    ],
    "certificate_fingerprint": "sha256:{}",
    "last_used_at": "1970-01-01T00:00:20Z"
  }},
  {{
    "server_name": null,
    "server_addresses": [
      "192.0.2.4:7654"
    ],
    "certificate_fingerprint": "sha256:{}",
    "last_used_at": null
  }}
]
"#,
            "aa".repeat(32),
            "bb".repeat(32)
        )
    );
}

#[test]
fn a_listing_renders_every_address_of_a_server_in_the_order_the_user_gave() {
    let mut saved_server = build_two_saved_server_records().remove(0);
    saved_server.server_addresses = build_two_server_addresses();
    saved_server.last_reached_address = Some("100.101.102.103:7654".to_string());

    assert_eq!(
        output::render_remote_list(std::slice::from_ref(&saved_server), OutputFormat::Table),
        format!(
            "name  addresses                                fingerprint{}  last_used\n\
             work  laptop.local:7654, 100.101.102.103:7654  sha256:{}  1970-01-01T00:00:20Z\n",
            " ".repeat("sha256:".len() + 64 - "fingerprint".len()),
            "aa".repeat(32),
        )
    );
    assert_eq!(
        output::render_remote_list(std::slice::from_ref(&saved_server), OutputFormat::Json),
        format!(
            r#"[
  {{
    "server_name": "work",
    "server_addresses": [
      "laptop.local:7654",
      "100.101.102.103:7654"
    ],
    "certificate_fingerprint": "sha256:{}",
    "last_used_at": "1970-01-01T00:00:20Z"
  }}
]
"#,
            "aa".repeat(32)
        )
    );
}

#[test]
fn a_listing_never_prints_a_saved_secret_in_either_format() {
    let saved_server_records = build_two_saved_server_records();
    let table_output = output::render_remote_list(&saved_server_records, OutputFormat::Table);
    let json_output = output::render_remote_list(&saved_server_records, OutputFormat::Json);

    assert!(
        !table_output.contains("f00d"),
        "table printed a secret: {table_output}"
    );
    assert!(
        !table_output.contains("beef"),
        "table printed a secret: {table_output}"
    );
    assert!(
        !json_output.contains("f00d"),
        "json printed a secret: {json_output}"
    );
    assert!(
        !json_output.contains("beef"),
        "json printed a secret: {json_output}"
    );
    assert!(
        !json_output.contains("secret"),
        "json carried a secret field: {json_output}"
    );
}

#[test]
fn an_empty_listing_is_the_header_row_alone_and_an_empty_json_array() {
    assert_eq!(
        output::render_remote_list(&[], OutputFormat::Table),
        "name  addresses  fingerprint  last_used\n"
    );
    assert_eq!(output::render_remote_list(&[], OutputFormat::Json), "[]\n");
}

/// The addresses `laptop.local:7654` and `100.101.102.103:7654`.
fn build_two_server_addresses() -> ServerAddresses {
    ServerAddresses::try_from(vec![
        "laptop.local:7654".to_string(),
        "100.101.102.103:7654".to_string(),
    ])
    .expect("two addresses")
}

#[test]
fn a_forget_names_the_address_it_dropped() {
    assert_eq!(
        output::render_remote_forget(&ServerAddresses::from_single_address(
            "laptop.local:7654".to_string()
        )),
        "forgot laptop.local:7654.\n"
    );
}

#[test]
fn a_replaced_secret_names_the_address_it_belongs_to() {
    assert_eq!(
        output::render_remote_secret(&ServerAddresses::from_single_address(
            "laptop.local:7654".to_string()
        )),
        "the secret for laptop.local:7654 was replaced.\n"
    );
}

/// A store holding `saved_server_records`, in the order given.
fn build_server_store(saved_server_records: Vec<SavedServer>) -> ServerStore {
    let mut server_store = ServerStore::new();
    server_store.saved_servers = saved_server_records;
    server_store
}

#[test]
fn a_saved_server_is_found_by_its_name_and_by_its_address() {
    let server_store = build_server_store(build_two_saved_server_records());

    assert_eq!(
        find_saved_server(&server_store, "work")
            .expect("the name is saved")
            .server_addresses
            .get_first_address(),
        "laptop.local:7654"
    );
    assert_eq!(
        find_saved_server(&server_store, "192.0.2.4:7654")
            .expect("the address is saved")
            .server_addresses
            .get_first_address(),
        "192.0.2.4:7654"
    );
}

#[test]
fn a_server_the_store_does_not_hold_is_refused_naming_the_listing_command() {
    let server_store = build_server_store(build_two_saved_server_records());

    assert_eq!(
        find_saved_server(&server_store, "desk")
            .expect_err("nothing is saved under desk")
            .to_string(),
        "invalid arguments: no saved server is named desk; run `koshi remote list`"
    );
}

#[test]
fn a_secret_the_store_does_not_hold_is_refused_without_repeating_it() {
    let server_store = build_server_store(build_two_saved_server_records());
    let secret_text = ConnectionToken::generate().expose_secret().to_string();

    for secret_shaped_reference in [secret_text.clone(), format!("{secret_text}\n")] {
        let refusal_text = find_saved_server(&server_store, &secret_shaped_reference)
            .expect_err("nothing is saved under a secret")
            .to_string();

        assert_eq!(
            refusal_text,
            "invalid arguments: no saved server is named by the 64 hex characters given, the \
             shape of a secret, and a secret is never given here; run `koshi remote list`"
        );
        assert!(!refusal_text.contains(&secret_text));
    }
}

/// One word answering for two records — one saved server's chosen name, another
/// saved server's address — is refused rather than resolved to either of them.
#[test]
fn a_word_naming_one_server_and_addressing_another_is_refused_as_ambiguous() {
    let server_store = build_server_store(vec![
        SavedServer {
            server_name: Some("desk:7654".to_string()),
            server_addresses: ServerAddresses::from_single_address("laptop.local:7654".to_string()),
            last_reached_address: None,
            connection_token: ConnectionToken::from_secret("f00d"),
            certificate_fingerprint: Some("aa".repeat(32)),
            added_at: build_test_system_time_at_seconds(10),
            last_used_at: None,
        },
        SavedServer {
            server_name: None,
            server_addresses: ServerAddresses::from_single_address("desk:7654".to_string()),
            last_reached_address: None,
            connection_token: ConnectionToken::from_secret("beef"),
            certificate_fingerprint: Some("bb".repeat(32)),
            added_at: build_test_system_time_at_seconds(20),
            last_used_at: None,
        },
    ]);

    assert_eq!(
        find_saved_server(&server_store, "desk:7654")
            .expect_err("two records answer to that word")
            .to_string(),
        "invalid arguments: desk:7654 is the name of one saved server and the address of \
         another; run `koshi remote list` and name the one you mean"
    );
}

#[test]
fn a_new_takes_no_argument_and_an_edit_takes_the_server_it_changes() {
    assert_eq!(
        parse_test_remote_command(&["koshi", "remote", "new"]),
        RemoteCommand::New
    );
    assert_eq!(
        parse_test_remote_command(&["koshi", "remote", "edit", "work"]),
        RemoteCommand::Edit {
            server_reference: "work".to_string()
        }
    );
}

#[test]
fn an_edit_with_no_server_is_a_usage_error() {
    let parse_error =
        Cli::try_parse_from(["koshi", "remote", "edit"]).expect_err("argv must not parse");
    assert_eq!(parse_error.exit_code(), 2);
}

#[test]
fn a_settled_record_renders_its_name_and_address() {
    let saved_server = build_two_saved_server_records().remove(0);
    assert_eq!(
        output::render_remote_saved(&saved_server),
        "saved work at laptop.local:7654.\n"
    );
    assert_eq!(
        output::render_remote_updated(&saved_server),
        "updated work at laptop.local:7654.\n"
    );
}

#[test]
fn a_record_with_no_name_renders_its_address_alone() {
    let saved_server = build_two_saved_server_records().remove(1);
    assert_eq!(
        output::render_remote_updated(&saved_server),
        "updated 192.0.2.4:7654.\n"
    );
}

#[test]
fn a_discarded_answer_says_nothing_was_saved() {
    assert_eq!(output::render_remote_discarded(), "nothing was saved.\n");
}

#[test]
fn neither_settled_line_prints_the_secret_it_carries() {
    for saved_server in build_two_saved_server_records() {
        let saved_output = output::render_remote_saved(&saved_server);
        let updated_output = output::render_remote_updated(&saved_server);
        assert!(
            !saved_output.contains("f00d") && !saved_output.contains("beef"),
            "{saved_output}"
        );
        assert!(
            !updated_output.contains("f00d") && !updated_output.contains("beef"),
            "{updated_output}"
        );
    }
}

#[test]
fn an_empty_name_is_refused_and_a_free_one_is_taken() {
    let server_store = build_server_store(build_two_saved_server_records());

    assert_eq!(
        validate_server_name_available(&server_store, "")
            .expect_err("an empty name is refused")
            .to_string(),
        "invalid arguments: a name is needed, such as work"
    );
    validate_server_name_available(&server_store, "desk").expect("no saved server answers to desk");
}

#[test]
fn a_name_with_the_shape_of_an_address_is_refused() {
    let server_store = build_server_store(build_two_saved_server_records());

    assert!(
        validate_server_name_available(&server_store, "desk.local:7654")
            .expect_err("a name must not be an address")
            .to_string()
            .contains("the shape of an address"),
        "the refusal names the shape"
    );
}

#[test]
fn a_name_with_the_shape_of_a_secret_is_refused_without_repeating_it() {
    let server_store = build_server_store(build_two_saved_server_records());
    let secret_text = ConnectionToken::generate().expose_secret().to_string();

    assert_eq!(
        validate_server_name_available(&server_store, &secret_text)
            .expect_err("a name must not have the shape of a secret")
            .to_string(),
        "invalid arguments: a saved name must not be 64 hex characters, the shape of a secret. \
         Pick a plain name."
    );
}

#[test]
fn a_name_another_record_answers_to_is_refused() {
    let server_store = build_server_store(build_two_saved_server_records());

    assert_eq!(
        validate_server_name_available(&server_store, "work")
            .expect_err("another saved server answers to it")
            .to_string(),
        "invalid arguments: work already answers for a saved server; \
         run `koshi remote list` and pick another name"
    );
}

/// A name is checked for the shape of an address before the store is asked,
/// so a name that is another saved server's address is refused for its shape.
#[test]
fn a_name_that_is_another_record_s_address_is_refused_for_its_shape() {
    let server_store = build_server_store(build_two_saved_server_records());

    assert!(
        validate_server_name_available(&server_store, "192.0.2.4:7654")
            .expect_err("that is another saved server's address")
            .to_string()
            .contains("the shape of an address"),
        "the refusal names the shape"
    );
}

#[test]
fn an_address_that_is_not_host_port_is_refused_naming_the_shape_and_not_the_answer() {
    let server_store = build_server_store(build_two_saved_server_records());
    let secret_text = ConnectionToken::generate().expose_secret().to_string();

    for invalid_address in [
        "",
        "laptop.local",
        "laptop.local:door",
        secret_text.as_str(),
    ] {
        assert_eq!(
            validate_saved_server_address_is_available(&server_store, invalid_address)
                .expect_err("that is not an address")
                .to_string(),
            "invalid arguments: an address is host:port, such as laptop.local:7654"
        );
    }
    validate_saved_server_address_is_available(&server_store, "desk.local:7654")
        .expect("no saved server answers to that address");
}

#[test]
fn an_address_another_record_answers_to_is_refused_naming_the_edit_command() {
    let server_store = build_server_store(build_two_saved_server_records());

    assert_eq!(
        validate_saved_server_address_is_available(&server_store, "192.0.2.4:7654")
            .expect_err("another saved server holds that address")
            .to_string(),
        "invalid arguments: 192.0.2.4:7654 already answers for a saved server; \
         run `koshi remote edit 192.0.2.4:7654` to change it"
    );
}

/// A saved server named `desk` at `desk.local:7654`, expecting the
/// certificate whose fingerprint is 64 `c` characters.
fn build_new_saved_server_record() -> SavedServer {
    SavedServer {
        server_name: Some("desk".to_string()),
        server_addresses: ServerAddresses::from_single_address("desk.local:7654".to_string()),
        last_reached_address: None,
        connection_token: ConnectionToken::from_secret("cafe"),
        certificate_fingerprint: Some("cc".repeat(32)),
        added_at: build_test_system_time_at_seconds(40),
        last_used_at: None,
    }
}

#[test]
fn a_new_record_joins_the_saved_servers_already_there() {
    let mut settled_server_store = build_server_store(build_two_saved_server_records());
    save_saved_server(
        &mut settled_server_store,
        &build_new_saved_server_record(),
        None,
    )
    .expect("its name and address are free");

    assert_eq!(
        settled_server_store
            .saved_servers
            .iter()
            .map(|saved_server| saved_server.server_addresses.get_first_address())
            .collect::<Vec<_>>(),
        vec!["laptop.local:7654", "192.0.2.4:7654", "desk.local:7654"]
    );
}

#[test]
fn a_replaced_record_leaves_the_store_and_the_new_one_takes_its_place() {
    let mut moved_saved_server = build_two_saved_server_records().remove(0);
    moved_saved_server.server_addresses =
        ServerAddresses::from_single_address("desk.local:7655".to_string());

    let mut settled_server_store = build_server_store(build_two_saved_server_records());
    save_saved_server(&mut settled_server_store, &moved_saved_server, Some("work"))
        .expect("the saved server moves");

    assert_eq!(
        settled_server_store
            .saved_servers
            .iter()
            .map(|saved_server| (
                saved_server.server_name.as_deref(),
                saved_server.server_addresses.get_first_address()
            ))
            .collect::<Vec<_>>(),
        vec![(None, "192.0.2.4:7654"), (Some("work"), "desk.local:7655")],
        "one saved server answers for work, at the address the edit typed"
    );
}

#[test]
fn a_record_that_keeps_its_own_name_and_address_is_placed_back() {
    let mut updated_saved_server = build_two_saved_server_records().remove(0);
    updated_saved_server.connection_token = ConnectionToken::from_secret("new secret");

    let mut settled_server_store = build_server_store(build_two_saved_server_records());
    save_saved_server(
        &mut settled_server_store,
        &updated_saved_server,
        Some("work"),
    )
    .expect("it may keep both");

    assert_eq!(settled_server_store.saved_servers.len(), 2);
    assert_eq!(
        settled_server_store
            .saved_servers
            .iter()
            .find(|saved_server| saved_server.server_name.as_deref() == Some("work"))
            .expect("work is still saved")
            .connection_token,
        ConnectionToken::from_secret("new secret")
    );
}

/// The saved server was forgotten while the questions were open. Placing it back
/// would return a secret the user dropped, so it is refused.
#[test]
fn a_record_that_is_no_longer_saved_is_refused_rather_than_put_back() {
    assert_eq!(
        save_saved_server(
            &mut ServerStore::new(),
            &build_new_saved_server_record(),
            Some("work")
        )
        .expect_err("nothing answers to work now")
        .to_string(),
        "invalid arguments: no saved server is named work; run `koshi remote list`"
    );
}

/// Another koshi saved a saved server under this name while the questions were
/// open. The name is taken now, so the placement is refused.
#[test]
fn a_name_another_record_took_meanwhile_is_refused_and_changes_nothing() {
    let mut taken_saved_server = build_new_saved_server_record();
    taken_saved_server.server_name = Some("work".to_string());
    let mut server_store = build_server_store(build_two_saved_server_records());

    assert_eq!(
        save_saved_server(&mut server_store, &taken_saved_server, None)
            .expect_err("work is taken")
            .to_string(),
        "invalid arguments: work already answers for a saved server; \
         run `koshi remote list` and pick another name"
    );
    assert_eq!(
        server_store.saved_servers,
        build_two_saved_server_records(),
        "the refusal wrote nothing"
    );
}

#[test]
fn an_address_another_record_took_meanwhile_is_refused_and_changes_nothing() {
    let mut taken_saved_server = build_new_saved_server_record();
    taken_saved_server.server_addresses =
        ServerAddresses::from_single_address("192.0.2.4:7654".to_string());
    let mut server_store = build_server_store(build_two_saved_server_records());

    assert_eq!(
        save_saved_server(&mut server_store, &taken_saved_server, None)
            .expect_err("that address is taken")
            .to_string(),
        "invalid arguments: 192.0.2.4:7654 already answers for a saved server; \
         run `koshi remote edit 192.0.2.4:7654` to change it"
    );
    assert_eq!(
        server_store.saved_servers,
        build_two_saved_server_records(),
        "the refusal wrote nothing"
    );
}

/// The replaced saved server leaves before the checks, so a refusal after that point
/// must put it back rather than leave the store missing it.
#[test]
fn a_replacement_refused_after_the_record_left_puts_every_saved_server_back() {
    let mut moved_saved_server = build_two_saved_server_records().remove(0);
    moved_saved_server.server_addresses =
        ServerAddresses::from_single_address("192.0.2.4:7654".to_string());
    let mut server_store = build_server_store(build_two_saved_server_records());

    assert_eq!(
        save_saved_server(&mut server_store, &moved_saved_server, Some("work"))
            .expect_err("the other saved server already answers to that address")
            .to_string(),
        "invalid arguments: 192.0.2.4:7654 already answers for a saved server; \
         run `koshi remote edit 192.0.2.4:7654` to change it"
    );
    assert_eq!(
        server_store.saved_servers,
        build_two_saved_server_records(),
        "work is still saved"
    );
}

#[test]
fn a_record_with_no_name_is_placed_without_a_name_check() {
    let mut nameless_saved_server = build_new_saved_server_record();
    nameless_saved_server.server_name = None;

    let mut settled_server_store = build_server_store(build_two_saved_server_records());
    save_saved_server(&mut settled_server_store, &nameless_saved_server, None)
        .expect("its address is free");

    assert_eq!(settled_server_store.saved_servers.len(), 3);
    assert_eq!(settled_server_store.saved_servers[2].server_name, None);
}

/// The saved server on disk still holds everything the questions were answered
/// against, so the edit goes on.
#[test]
fn a_record_no_other_koshi_touched_is_taken_as_it_stands() {
    let held_saved_server = build_two_saved_server_records().remove(0);

    let current_saved_server = find_unchanged_saved_server(
        &build_server_store(build_two_saved_server_records()),
        "work",
        &held_saved_server,
    )
    .expect("nothing about it changed");

    assert_eq!(current_saved_server, held_saved_server);
}

/// Another koshi dialled this server while the questions were open, so its
/// last-used time moved. That is not a change to what the questions asked
/// about, and the fresh time is the one the edit carries.
#[test]
fn a_last_used_time_another_koshi_stamped_is_carried_and_does_not_refuse() {
    let held_saved_server = build_two_saved_server_records().remove(0);
    let mut dialled_server_records = build_two_saved_server_records();
    dialled_server_records[0].last_used_at = Some(build_test_system_time_at_seconds(99));

    let current_saved_server = find_unchanged_saved_server(
        &build_server_store(dialled_server_records),
        "work",
        &held_saved_server,
    )
    .expect("only the last-used time moved");

    assert_eq!(
        current_saved_server.last_used_at,
        Some(build_test_system_time_at_seconds(99))
    );
}

/// Another koshi replaced this saved server while the questions were open, so its
/// added time moved. The edit carries the fresh one rather than putting the
/// old one back.
#[test]
fn an_added_time_another_koshi_wrote_is_carried_and_does_not_refuse() {
    let held_saved_server = build_two_saved_server_records().remove(0);
    let mut resaved_server_records = build_two_saved_server_records();
    resaved_server_records[0].added_at = build_test_system_time_at_seconds(77);

    let current_saved_server = find_unchanged_saved_server(
        &build_server_store(resaved_server_records),
        "work",
        &held_saved_server,
    )
    .expect("only the added time moved");

    assert_eq!(
        current_saved_server.added_at,
        build_test_system_time_at_seconds(77)
    );
}

/// Another koshi replaced the secret while the questions were open. Writing
/// the edit would put the old secret back, so it is refused.
#[test]
fn a_secret_another_koshi_replaced_meanwhile_refuses_the_edit() {
    let held_saved_server = build_two_saved_server_records().remove(0);
    let mut replaced_server_records = build_two_saved_server_records();
    replaced_server_records[0].connection_token = ConnectionToken::from_secret("newer");

    assert_eq!(
        find_unchanged_saved_server(
            &build_server_store(replaced_server_records),
            "work",
            &held_saved_server,
        )
        .expect_err("the secret is not the one that was asked about")
        .to_string(),
        "invalid arguments: work changed while the questions were open, so nothing \
         was saved; run `koshi remote edit work` again"
    );
}

/// Another koshi's `remote edit` wrote a fingerprint while the questions were
/// open: one where none was held, or another one where one was held.
#[test]
fn a_fingerprint_another_koshi_wrote_meanwhile_refuses_the_edit() {
    for held_certificate_fingerprint in [None, Some("cc".repeat(32))] {
        let mut held_saved_server = build_two_saved_server_records().remove(0);
        held_saved_server.certificate_fingerprint = held_certificate_fingerprint;

        assert_eq!(
            find_unchanged_saved_server(
                &build_server_store(build_two_saved_server_records()),
                "work",
                &held_saved_server
            )
            .expect_err("the fingerprint is not the one that was asked about")
            .to_string(),
            "invalid arguments: work changed while the questions were open, so nothing \
             was saved; run `koshi remote edit work` again"
        );
    }
}

#[test]
fn an_address_another_koshi_moved_meanwhile_refuses_the_edit() {
    let held_saved_server = build_two_saved_server_records().remove(0);
    let mut moved_server_records = build_two_saved_server_records();
    moved_server_records[0].server_addresses =
        ServerAddresses::from_single_address("laptop.local:7655".to_string());

    assert_eq!(
        find_unchanged_saved_server(
            &build_server_store(moved_server_records),
            "work",
            &held_saved_server,
        )
        .expect_err("it sits at another address now")
        .to_string(),
        "invalid arguments: work changed while the questions were open, so nothing \
         was saved; run `koshi remote edit work` again"
    );
}

#[test]
fn an_address_another_koshi_added_meanwhile_refuses_the_edit() {
    let held_saved_server = build_two_saved_server_records().remove(0);
    let mut extended_server_records = build_two_saved_server_records();
    extended_server_records[0].server_addresses = build_two_server_addresses();

    assert_eq!(
        find_unchanged_saved_server(
            &build_server_store(extended_server_records),
            "work",
            &held_saved_server,
        )
        .expect_err("it holds one more address now")
        .to_string(),
        "invalid arguments: work changed while the questions were open, so nothing \
         was saved; run `koshi remote edit work` again"
    );
}

#[test]
fn a_replacement_whose_second_address_is_taken_is_refused_and_changes_nothing() {
    let mut moved_saved_server = build_two_saved_server_records().remove(0);
    moved_saved_server.server_addresses = ServerAddresses::try_from(vec![
        "laptop.local:7654".to_string(),
        "192.0.2.4:7654".to_string(),
    ])
    .expect("two addresses");
    let mut server_store = build_server_store(build_two_saved_server_records());

    assert_eq!(
        save_saved_server(&mut server_store, &moved_saved_server, Some("work"))
            .expect_err("the other saved server already answers to the second address")
            .to_string(),
        "invalid arguments: 192.0.2.4:7654 already answers for a saved server; \
         run `koshi remote edit 192.0.2.4:7654` to change it"
    );
    assert_eq!(
        server_store.saved_servers,
        build_two_saved_server_records(),
        "work is still saved"
    );
}

#[test]
fn a_record_another_koshi_forgot_meanwhile_refuses_the_edit() {
    let held_saved_server = build_two_saved_server_records().remove(0);

    assert_eq!(
        find_unchanged_saved_server(&ServerStore::new(), "work", &held_saved_server)
            .expect_err("nothing answers to work now")
            .to_string(),
        "invalid arguments: no saved server is named work; run `koshi remote list`"
    );
}

/// Another koshi renamed this saved server while the questions were open. Writing
/// the edit would put the old name back, so it is refused.
#[test]
fn a_name_another_koshi_changed_meanwhile_refuses_the_edit() {
    let held_saved_server = build_two_saved_server_records().remove(0);
    let mut renamed_server_records = build_two_saved_server_records();
    renamed_server_records[0].server_name = Some("desk".to_string());

    assert_eq!(
        find_unchanged_saved_server(
            &build_server_store(renamed_server_records),
            "laptop.local:7654",
            &held_saved_server,
        )
        .expect_err("it answers to another name now")
        .to_string(),
        "invalid arguments: laptop.local:7654 changed while the questions were open, \
         so nothing was saved; run `koshi remote edit laptop.local:7654` again"
    );
}

/// Another koshi saved a saved server whose address is this saved server's name while the
/// questions were open, so the selector answers for two saved servers now.
#[test]
fn a_selector_that_answers_for_two_saved_servers_meanwhile_refuses_the_edit() {
    let held_saved_server = build_two_saved_server_records().remove(0);
    let mut ambiguous_server_records = build_two_saved_server_records();
    ambiguous_server_records[1].server_addresses =
        ServerAddresses::from_single_address("work".to_string());

    assert_eq!(
        find_unchanged_saved_server(
            &build_server_store(ambiguous_server_records),
            "work",
            &held_saved_server,
        )
        .expect_err("work answers for two records")
        .to_string(),
        "invalid arguments: work is the name of one saved server and the address of \
         another; run `koshi remote list` and name the one you mean"
    );
}
