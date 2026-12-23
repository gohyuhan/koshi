//! Tests for the JSON form of a local path: what a path writes, and that each
//! path reads back as it was.

use super::*;

/// A message with a path and a path that can be missing.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct PathMessage {
    #[serde(with = "crate::local_path")]
    folder_path: PathBuf,
    #[serde(default, with = "crate::local_path::optional")]
    file_path: Option<PathBuf>,
}

/// A path that is not valid Unicode, and its JSON form.
fn build_path_outside_unicode() -> (PathBuf, &'static str) {
    #[cfg(unix)]
    return (
        PathBuf::from(OsString::from_vec(b"/tmp/\xff".to_vec())),
        "[47,116,109,112,47,255]",
    );
    #[cfg(windows)]
    return (
        PathBuf::from(OsString::from_wide(&[0x43, 0x3A, 0x5C, 0xD800])),
        "[67,58,92,55296]",
    );
}

#[test]
fn a_path_reads_back_as_it_was_from_a_string_or_from_its_units() {
    let (path_outside_unicode, units_text) = build_path_outside_unicode();
    for (path_message, expected_text) in [
        (
            PathMessage {
                folder_path: PathBuf::from("/home/user"),
                file_path: Some(PathBuf::from("/home/user/koshi.kdl")),
            },
            r#"{"folder_path":"/home/user","file_path":"/home/user/koshi.kdl"}"#.to_string(),
        ),
        (
            PathMessage {
                folder_path: path_outside_unicode.clone(),
                file_path: Some(path_outside_unicode),
            },
            format!(r#"{{"folder_path":{units_text},"file_path":{units_text}}}"#),
        ),
        (
            PathMessage {
                folder_path: PathBuf::new(),
                file_path: None,
            },
            r#"{"folder_path":"","file_path":null}"#.to_string(),
        ),
    ] {
        let message_text = serde_json::to_string(&path_message).expect("the message is written");
        assert_eq!(message_text, expected_text);
        assert_eq!(
            serde_json::from_str::<PathMessage>(&message_text).expect("the message reads"),
            path_message
        );
    }
}

#[test]
fn a_missing_optional_path_reads_as_none_and_another_value_is_an_error() {
    assert_eq!(
        serde_json::from_str::<PathMessage>(r#"{"folder_path":"/tmp"}"#).expect("it reads"),
        PathMessage {
            folder_path: PathBuf::from("/tmp"),
            file_path: None,
        }
    );
    serde_json::from_str::<PathMessage>(r#"{"folder_path":7}"#)
        .expect_err("a number names no path");
}
