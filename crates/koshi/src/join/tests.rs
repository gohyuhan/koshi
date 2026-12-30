//! Tests for the words that `koshi join` and `koshi attach` take on the command
//! line.

use super::*;

/// A session id as every koshi prints it.
const SESSION_ID_TEXT: &str = "session-11111111-1111-4111-8111-111111111111";

#[test]
fn an_invite_code_and_every_word_beside_the_invite_flag_are_refused_and_not_repeated() {
    for (session_argument, should_use_invite) in [
        ("koshi-invite/1:AAAA", false),
        (" koshi-invite/2:AAAA", false),
        ("koshi-invite/1:AAAA", true),
        ("quiet-lake", true),
    ] {
        assert_eq!(
            refuse_code_on_command_line(session_argument, should_use_invite)
                .expect_err("the word is refused")
                .to_string(),
            "invalid arguments: a code is not given on the command line, where the other \
             accounts of this machine can read it; run `koshi join --invite` alone and paste \
             the code when it asks"
        );
    }
    for session_argument in ["quiet-lake", "", SESSION_ID_TEXT] {
        refuse_code_on_command_line(session_argument, false).expect("a session name is taken");
    }
}

#[test]
fn a_terminal_of_an_earlier_release_comes_back_and_every_other_attach_names_join() {
    let build_arguments = |arguments: &[&str]| -> Vec<String> {
        arguments
            .iter()
            .map(|argument| (*argument).to_string())
            .collect()
    };
    let owned_session_id_text = format!("1001/{SESSION_ID_TEXT}");
    for (arguments, server_reference, expected_session) in [
        (vec![SESSION_ID_TEXT], None, Some(SESSION_ID_TEXT)),
        (
            vec![owned_session_id_text.as_str()],
            None,
            Some(owned_session_id_text.as_str()),
        ),
        (vec![], Some("desk"), None),
        (vec![SESSION_ID_TEXT], Some("desk"), Some(SESSION_ID_TEXT)),
    ] {
        assert_eq!(
            parse_previous_attach_arguments(&build_arguments(&arguments), server_reference)
                .expect("koshi 0.7 runs or prints this command")
                .as_deref(),
            expected_session
        );
    }

    for (arguments, server_reference) in [
        (vec![], None),
        (vec!["quiet-lake"], None),
        (vec!["11111111-1111-4111-8111-111111111111"], None),
        (vec!["session-1"], None),
        (vec![SESSION_ID_TEXT, SESSION_ID_TEXT], None),
        (vec!["--save-as", "work"], Some("desk")),
        (vec!["quiet-lake"], Some("desk")),
        (vec![owned_session_id_text.as_str()], Some("desk")),
    ] {
        assert_eq!(
            parse_previous_attach_arguments(&build_arguments(&arguments), server_reference)
                .expect_err("the command has a new name")
                .to_string(),
            "invalid arguments: `koshi attach` is now `koshi join`; it takes the same session \
             and the same `--remote`"
        );
    }
}
