//! The end of the access to a saved server, as a terminal that joined it shows
//! it.
//!
//! A router runs as its own process, serves remote clients on a loopback port,
//! and starts one session. A `koshi join --remote desk` client on a pseudo
//! terminal joins it. The test reads the client's own screen and what
//! `koshi remote list` prints.

mod common;

use std::time::{Duration, SystemTime};

use koshi_core::utc_time::format_utc_timestamp;
use koshi_ipc::remote_tokens::TokenScope;

use common::run_koshi_under_home;
use common::saved_desk::{wait_for_screen, SavedDesk};

/// How long the access of the first test works. Its card is due 1.5 seconds
/// before the end.
const GRANT_LIFETIME_DURATION: Duration = Duration::from_secs(15);

/// What `koshi remote list` says about the end of the access to `desk`.
fn read_listed_access_end(saved_desk: &SavedDesk) -> serde_json::Value {
    let listing_run = run_koshi_under_home(
        saved_desk.home_directory.path(),
        &["remote", "list", "--format", "json"],
    );
    let listed_servers: serde_json::Value =
        serde_json::from_str(&listing_run.standard_output).expect("the listing is JSON");
    listed_servers[0]["access_ends_at"].clone()
}

#[test]
fn a_terminal_warns_before_its_access_ends_and_works_on_after_the_end() {
    let grant_started_after = SystemTime::now();
    let saved_desk =
        SavedDesk::start_with_access_for(TokenScope::Session, Some(GRANT_LIFETIME_DURATION));
    let grant_made_before = SystemTime::now();

    let mut terminal_client = saved_desk.join();
    wait_for_screen(&terminal_client, "named the server first", |screen_text| {
        screen_text.starts_with(" desk / ")
    });
    let listed_access_end = read_listed_access_end(&saved_desk);
    wait_for_screen(&terminal_client, "showed the warning", |screen_text| {
        screen_text.contains("access to desk ends")
    });
    while SystemTime::now() < grant_made_before + GRANT_LIFETIME_DURATION {
        std::thread::sleep(common::POLL_INTERVAL_DURATION);
    }
    terminal_client.type_text("echo still-here\r");

    // The line that was typed, and the output of the shell.
    wait_for_screen(
        &terminal_client,
        "ran a command after the end of the access",
        |screen_text| screen_text.matches("still-here").count() >= 2,
    );
    let listed_access_end = listed_access_end.as_str().expect("the access has an end");
    let earliest_end = grant_started_after + GRANT_LIFETIME_DURATION - Duration::from_secs(1);
    let latest_end = grant_made_before + GRANT_LIFETIME_DURATION;
    assert!(
        (format_utc_timestamp(earliest_end).as_str()..=format_utc_timestamp(latest_end).as_str())
            .contains(&listed_access_end),
        "the access was listed to end at {listed_access_end}"
    );
}

#[test]
fn access_with_no_end_is_listed_as_never() {
    let saved_desk = SavedDesk::start(TokenScope::Session);
    assert_eq!(read_listed_access_end(&saved_desk), serde_json::Value::Null);

    let terminal_client = saved_desk.join();
    wait_for_screen(&terminal_client, "named the server first", |screen_text| {
        screen_text.starts_with(" desk / ")
    });

    assert_eq!(read_listed_access_end(&saved_desk), "never");
}
