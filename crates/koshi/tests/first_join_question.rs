//! The question that the first join to a saved server asks, answered on a real
//! terminal.
//!
//! A router runs as its own process, serves remote clients on a loopback port,
//! and starts one session. A `koshi join --remote desk` client on a pseudo
//! terminal joins it. The test reads the client's own screen, answers the
//! question with a key, and reads the `koshi.kdl` that the client writes.

mod common;

use koshi_ipc::remote_tokens::TokenScope;

use common::saved_desk::{
    wait_for_screen, SavedDesk, CENTER_RIGHT_CORNER, CLEAR_ALL_LABEL, OPEN_CENTER_KEY,
};
use common::terminal_client::TerminalKoshiCommand;

/// The start of the question on the client's screen, as the first row of text
/// of its toast and its card shows it.
const QUESTION_START: &str = "Let desk act on";

/// The answers in the top border of the question's toast and card.
const QUESTION_ANSWERS: &str = " Allow Deny";

/// The start of the session's notice that this client joined, as the first row
/// of text of its card shows it.
const JOIN_NOTICE_START: &str = "viewer (";

/// Whether `screen_text` shows the question with its answers.
fn is_question_on_screen(screen_text: &str) -> bool {
    screen_text.contains(QUESTION_START) && screen_text.contains(QUESTION_ANSWERS)
}

/// Whether `screen_text` shows the open notification center with the session's
/// join notice and no question.
fn is_center_without_question(screen_text: &str) -> bool {
    screen_text.contains(CLEAR_ALL_LABEL)
        && screen_text.contains(JOIN_NOTICE_START)
        && !screen_text.contains(QUESTION_START)
}

/// Wait until `terminal_client` shows its session, open its notification
/// center, and wait until the center holds the session's join notice and no
/// question.
fn open_center_without_question(terminal_client: &mut TerminalKoshiCommand) {
    wait_for_screen(terminal_client, "showed the session", |screen_text| {
        screen_text.contains("[?]")
    });
    terminal_client.type_text(OPEN_CENTER_KEY);
    wait_for_screen(
        terminal_client,
        "showed the center with no question",
        is_center_without_question,
    );
}

/// Join `desk` for the first time, wait until the question shows, open the
/// notification center, and answer with `answer_key`. Check that `koshi.kdl`
/// gains `expected_block_text` and nothing else. Then join again, and check
/// that the center of that client holds no question.
fn answer_first_join(answer_key: &str, expected_block_text: &str) {
    let saved_desk = SavedDesk::start(|_| TokenScope::HostWide);
    let config_text_before = saved_desk.read_config_text();
    let mut first_client = saved_desk.join();
    wait_for_screen(&first_client, "showed the question", is_question_on_screen);
    assert_eq!(saved_desk.read_config_text(), config_text_before);

    first_client.type_text(OPEN_CENTER_KEY);
    wait_for_screen(
        &first_client,
        "showed the question in the center",
        |screen_text| {
            screen_text.contains(CENTER_RIGHT_CORNER) && is_question_on_screen(screen_text)
        },
    );
    first_client.type_text(answer_key);

    wait_for_screen(&first_client, "closed the center", |screen_text| {
        !screen_text.contains(CLEAR_ALL_LABEL) && !is_question_on_screen(screen_text)
    });
    saved_desk.assert_config_text_becomes(&format!("{config_text_before}{expected_block_text}"));
    drop(first_client);

    open_center_without_question(&mut saved_desk.join());
}

#[test]
fn y_at_the_first_join_allows_the_server_and_the_next_join_asks_nothing() {
    answer_first_join(
        "y",
        "\nremote-server \"desk\" {\n    allow-remote-actions #true\n    \
         auto-forward-ports #true\n}\n",
    );
}

#[test]
fn n_at_the_first_join_denies_the_server_and_the_next_join_asks_nothing() {
    answer_first_join(
        "n",
        "\nremote-server \"desk\" {\n    allow-remote-actions #false\n}\n",
    );
}

#[test]
fn a_first_join_with_a_secret_for_one_session_asks_nothing() {
    let saved_desk = SavedDesk::start(TokenScope::Session);
    let config_text_before = saved_desk.read_config_text();
    let mut session_client = saved_desk.join();

    open_center_without_question(&mut session_client);

    assert_eq!(saved_desk.read_config_text(), config_text_before);
}
