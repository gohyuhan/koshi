//! Whether a paste is a drop of files and folders of this machine, read from
//! the paste text, and the paste text again with each dropped path replaced by
//! its path on the session machine.
//!
//! A paste is a drop when it holds at most
//! [`MAX_CLASSIFIED_PASTE_BYTE_COUNT`] bytes and splits into 1 to
//! [`MAX_CLASSIFIED_PASTE_WORD_COUNT`] words by the shell rules of this
//! machine's OS family, and every word is an absolute path. Example on Linux:
//! `/home/user/shot\ 1.png '/home/user/My Docs'` splits into two absolute paths,
//! and `see /etc/hosts` is text because `see` is not a path.

use std::ops::Range;
use std::path::PathBuf;

use koshi_ipc::transfer::OsFamily;

/// The longest paste read as a possible drop: 64 KiB.
pub(crate) const MAX_CLASSIFIED_PASTE_BYTE_COUNT: usize = 65_536;

/// The most words a paste read as a possible drop holds: 256.
pub(crate) const MAX_CLASSIFIED_PASTE_WORD_COUNT: usize = 256;

/// The characters that a POSIX shell reads as something other than a plain
/// character in an unquoted word. Each is written with a backslash before it.
const POSIX_SHELL_SPECIAL_CHARACTERS: &str = " \t\n\\'\"`$&;|*?!#~()<>[]{}";

/// The bytes a `file://` URL writes as they are: the unreserved characters of
/// RFC 3986, the path separator `/`, and the `:` of a Windows drive.
fn is_url_path_byte_kept(path_byte: u8) -> bool {
    path_byte.is_ascii_alphanumeric()
        || matches!(path_byte, b'-' | b'.' | b'_' | b'~' | b'/' | b':')
}

/// How one word of a paste is quoted. The word's replacement keeps it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WordQuoting {
    /// No quotes. On POSIX a backslash comes before each shell-special
    /// character: `/home/user/My\ Docs`.
    Bare,
    /// Inside single quotes, on POSIX only: `'/home/user/My Docs'`.
    SingleQuotes,
    /// Inside double quotes: `"C:\Users\user\my file.png"`.
    DoubleQuotes,
    /// A `file://` URL: `file:///home/user/My%20Docs`.
    FileUrl,
}

/// One word of a paste that names an absolute path of this machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PastedPath {
    /// Where the word sits in the paste text, its quotes included, in bytes.
    pub(crate) paste_byte_range: Range<usize>,
    /// The path the word names, its quotes removed, its escapes read, and a
    /// `file://` URL decoded.
    pub(crate) local_path: PathBuf,
    /// How the word is quoted.
    pub(crate) word_quoting: WordQuoting,
}

/// One word of a paste, before its path is read.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PastedWord {
    /// Where the word sits in the paste text, its quotes included, in bytes.
    paste_byte_range: Range<usize>,
    /// The word's text, its quotes removed and its escapes read.
    word_text: String,
    /// How the word is quoted.
    word_quoting: WordQuoting,
}

/// The absolute paths that `pasted_text` names, one per word, in paste order,
/// split by the shell rules of `os_family`. `None` when the paste is text: it
/// holds more than [`MAX_CLASSIFIED_PASTE_BYTE_COUNT`] bytes, no word, more
/// than [`MAX_CLASSIFIED_PASTE_WORD_COUNT`] words, an unclosed quote, or a
/// word that is not an absolute path.
///
/// - POSIX: `/home/user/shot\ 1.png` → `/home/user/shot 1.png`, bare.
/// - POSIX: `file:///home/user/My%20Docs` → `/home/user/My Docs`.
/// - Windows: `"C:\Users\user\my file.png"` → `C:\Users\user\my file.png`.
/// - `~/shot.png` and `see /etc/hosts` → `None`.
pub(crate) fn find_pasted_paths(pasted_text: &str, os_family: OsFamily) -> Option<Vec<PastedPath>> {
    if pasted_text.len() > MAX_CLASSIFIED_PASTE_BYTE_COUNT {
        return None;
    }
    let pasted_words = match os_family {
        OsFamily::Posix => split_posix_words(pasted_text)?,
        OsFamily::Windows => split_windows_words(pasted_text)?,
    };
    if pasted_words.is_empty() || pasted_words.len() > MAX_CLASSIFIED_PASTE_WORD_COUNT {
        return None;
    }
    pasted_words
        .into_iter()
        .map(|pasted_word| {
            let path_text = resolve_word_path(&pasted_word, os_family)?;
            is_absolute_path(&path_text, os_family).then(|| PastedPath {
                paste_byte_range: pasted_word.paste_byte_range,
                local_path: PathBuf::from(path_text),
                word_quoting: pasted_word.word_quoting,
            })
        })
        .collect()
}

/// The words of `pasted_text` by POSIX shell rules: blanks separate words; a
/// backslash takes the next character as it is, and a backslash before a
/// newline joins two lines; single quotes take every character up to the next
/// single quote; double quotes take every character up to the next double
/// quote, a backslash taking a following `$`, backquote, `"`, `\` or newline. A word's
/// quoting is the first quote it holds. `None` for an unclosed quote or a
/// backslash at the end.
fn split_posix_words(pasted_text: &str) -> Option<Vec<PastedWord>> {
    let mut pasted_words = Vec::new();
    let mut characters = pasted_text.char_indices().peekable();
    loop {
        while characters
            .next_if(|(_, character)| is_word_separator(*character))
            .is_some()
        {}
        let Some(&(word_start, _)) = characters.peek() else {
            return Some(pasted_words);
        };
        let mut word_text = String::new();
        let mut word_quoting = None;
        let mut word_end = word_start;
        while let Some((character_start, character)) =
            characters.next_if(|(_, character)| !is_word_separator(*character))
        {
            word_end = character_start + character.len_utf8();
            match character {
                '\\' => {
                    let (escaped_start, escaped_character) = characters.next()?;
                    word_end = escaped_start + escaped_character.len_utf8();
                    if escaped_character != '\n' {
                        word_text.push(escaped_character);
                    }
                }
                '\'' => {
                    word_quoting.get_or_insert(WordQuoting::SingleQuotes);
                    loop {
                        let (quoted_start, quoted_character) = characters.next()?;
                        word_end = quoted_start + quoted_character.len_utf8();
                        if quoted_character == '\'' {
                            break;
                        }
                        word_text.push(quoted_character);
                    }
                }
                '"' => {
                    word_quoting.get_or_insert(WordQuoting::DoubleQuotes);
                    loop {
                        let (quoted_start, quoted_character) = characters.next()?;
                        word_end = quoted_start + quoted_character.len_utf8();
                        match quoted_character {
                            '"' => break,
                            '\\' => {
                                let (_, escaped_character) = characters.next()?;
                                match escaped_character {
                                    '$' | '`' | '"' | '\\' => word_text.push(escaped_character),
                                    '\n' => {}
                                    other_character => {
                                        word_text.push('\\');
                                        word_text.push(other_character);
                                    }
                                }
                            }
                            other_character => word_text.push(other_character),
                        }
                    }
                }
                other_character => word_text.push(other_character),
            }
        }
        pasted_words.push(build_pasted_word(
            word_start..word_end,
            word_text,
            word_quoting,
        ));
    }
}

/// The words of `pasted_text` by Windows command line rules: blanks separate
/// words outside double quotes, a double quote opens or closes a quoted run,
/// and a backslash is a path separator like any other character. A word's
/// quoting is `DoubleQuotes` when it holds a double quote. `None` for an
/// unclosed double quote.
fn split_windows_words(pasted_text: &str) -> Option<Vec<PastedWord>> {
    let mut pasted_words = Vec::new();
    let mut characters = pasted_text.char_indices().peekable();
    loop {
        while characters
            .next_if(|(_, character)| is_word_separator(*character))
            .is_some()
        {}
        let Some(&(word_start, _)) = characters.peek() else {
            return Some(pasted_words);
        };
        let mut word_text = String::new();
        let mut word_quoting = None;
        let mut word_end = word_start;
        let mut is_inside_quotes = false;
        while let Some((character_start, character)) =
            characters.next_if(|(_, character)| is_inside_quotes || !is_word_separator(*character))
        {
            word_end = character_start + character.len_utf8();
            if character == '"' {
                word_quoting = Some(WordQuoting::DoubleQuotes);
                is_inside_quotes = !is_inside_quotes;
            } else {
                word_text.push(character);
            }
        }
        if is_inside_quotes {
            return None;
        }
        pasted_words.push(build_pasted_word(
            word_start..word_end,
            word_text,
            word_quoting,
        ));
    }
}

/// Whether `character` separates two words: a space, a tab, a carriage return or
/// a newline.
fn is_word_separator(character: char) -> bool {
    matches!(character, ' ' | '\t' | '\r' | '\n')
}

/// The word at `paste_byte_range` holding `word_text`, quoted by `word_quoting`.
/// A word with no quote whose text starts with `file://` is a [`WordQuoting::FileUrl`].
fn build_pasted_word(
    paste_byte_range: Range<usize>,
    word_text: String,
    word_quoting: Option<WordQuoting>,
) -> PastedWord {
    let word_quoting = match word_quoting {
        Some(word_quoting) => word_quoting,
        None if word_text.starts_with("file://") => WordQuoting::FileUrl,
        None => WordQuoting::Bare,
    };
    PastedWord {
        paste_byte_range,
        word_text,
        word_quoting,
    }
}

/// The path `pasted_word` names. A `file://` URL with an empty or `localhost`
/// host gives its percent-decoded path, and on Windows `file:///C:/Users/x`
/// gives `C:\Users\x`. `None` for a URL of another host, a URL whose decoded
/// path is not UTF-8, and a URL holding a `%` not followed by two hex digits.
fn resolve_word_path(pasted_word: &PastedWord, os_family: OsFamily) -> Option<String> {
    if pasted_word.word_quoting != WordQuoting::FileUrl {
        return Some(pasted_word.word_text.clone());
    }
    let url_rest = pasted_word.word_text.strip_prefix("file://")?;
    let path_start = url_rest.find('/')?;
    let url_host = &url_rest[..path_start];
    if !url_host.is_empty() && !url_host.eq_ignore_ascii_case("localhost") {
        return None;
    }
    let decoded_path = decode_percent_escapes(&url_rest[path_start..])?;
    let is_drive_path = decoded_path.len() >= 3
        && decoded_path.as_bytes()[1].is_ascii_alphabetic()
        && decoded_path.as_bytes()[2] == b':';
    match os_family {
        OsFamily::Windows if is_drive_path => Some(decoded_path[1..].replace('/', "\\")),
        OsFamily::Windows | OsFamily::Posix => Some(decoded_path),
    }
}

/// Whether `path_text` is an absolute path of `os_family`. POSIX: it starts
/// with `/`. Windows: it starts with a drive letter, `:` and `\` or `/`,
/// such as `C:\Users\user`, or with `\\`. `C:x` and `\Users` are relative
/// on Windows.
fn is_absolute_path(path_text: &str, os_family: OsFamily) -> bool {
    match os_family {
        OsFamily::Posix => path_text.starts_with('/'),
        OsFamily::Windows => {
            let path_bytes = path_text.as_bytes();
            let is_drive_root_path = path_bytes.len() >= 3
                && path_bytes[0].is_ascii_alphabetic()
                && path_bytes[1] == b':'
                && matches!(path_bytes[2], b'\\' | b'/');
            is_drive_root_path || path_text.starts_with("\\\\")
        }
    }
}

/// `encoded_text` with each `%XX` replaced by the byte `XX` names. `None` for a
/// `%` not followed by two hex digits and for bytes that are not UTF-8.
fn decode_percent_escapes(encoded_text: &str) -> Option<String> {
    let encoded_bytes = encoded_text.as_bytes();
    let mut decoded_bytes = Vec::with_capacity(encoded_bytes.len());
    let mut byte_index = 0;
    while byte_index < encoded_bytes.len() {
        if encoded_bytes[byte_index] != b'%' {
            decoded_bytes.push(encoded_bytes[byte_index]);
            byte_index += 1;
            continue;
        }
        let hex_digits = encoded_text.get(byte_index + 1..byte_index + 3)?;
        decoded_bytes.push(u8::from_str_radix(hex_digits, 16).ok()?);
        byte_index += 3;
    }
    String::from_utf8(decoded_bytes).ok()
}

/// Whether `pasted_text` is the clipboard text `clipboard_text`: equal once each
/// `\r\n` and `\r` reads as `\n` and the blanks at the end of both are removed.
pub(crate) fn is_paste_the_clipboard_text(pasted_text: &str, clipboard_text: &str) -> bool {
    let normalize_line_ends = |compared_text: &str| -> String {
        compared_text
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .trim_end()
            .to_string()
    };
    normalize_line_ends(pasted_text) == normalize_line_ends(clipboard_text)
}

/// The OS family whose path `remote_path` is: Windows for a path that starts
/// with a drive letter and `:`, such as `C:\Users\user`, or with `\\`; POSIX for
/// every other path.
pub(crate) fn find_path_os_family(remote_path: &str) -> OsFamily {
    let path_bytes = remote_path.as_bytes();
    let is_drive_path =
        path_bytes.len() >= 2 && path_bytes[0].is_ascii_alphabetic() && path_bytes[1] == b':';
    if is_drive_path || remote_path.starts_with("\\\\") {
        OsFamily::Windows
    } else {
        OsFamily::Posix
    }
}

/// `pasted_text` with the word of each of `pasted_paths` replaced by the remote
/// path at the same index of `remote_paths`, and every other byte kept.
///
/// When `viewer_os_family` is the family of the remote path
/// ([`find_path_os_family`]), the word keeps its own quoting. Otherwise the
/// session's quoting applies: [`WordQuoting::Bare`]. The quoting is written as
/// [`format_quoted_path`] writes it.
///
/// Example on POSIX: `/Users/user/My\ Docs` with the remote path
/// `/home/user/.local/state/koshi/uploads/20261127T100000Z-3f9a0c1d/My Docs`
/// gives `/home/user/.local/state/koshi/uploads/20261127T100000Z-3f9a0c1d/My\ Docs`.
///
/// # Panics
/// Panics when `remote_paths` holds fewer paths than `pasted_paths`.
pub(crate) fn rewrite_paste_with_remote_paths(
    pasted_text: &str,
    pasted_paths: &[PastedPath],
    remote_paths: &[String],
    viewer_os_family: OsFamily,
) -> String {
    assert!(
        remote_paths.len() >= pasted_paths.len(),
        "every pasted path has a remote path"
    );
    let mut rewritten_text = String::with_capacity(pasted_text.len());
    let mut copied_byte_count = 0;
    for (pasted_path, remote_path) in pasted_paths.iter().zip(remote_paths) {
        let session_os_family = find_path_os_family(remote_path);
        let word_quoting = if session_os_family == viewer_os_family {
            pasted_path.word_quoting
        } else {
            WordQuoting::Bare
        };
        rewritten_text
            .push_str(&pasted_text[copied_byte_count..pasted_path.paste_byte_range.start]);
        rewritten_text.push_str(&format_quoted_path(
            remote_path,
            word_quoting,
            session_os_family,
        ));
        copied_byte_count = pasted_path.paste_byte_range.end;
    }
    rewritten_text.push_str(&pasted_text[copied_byte_count..]);
    rewritten_text
}

/// Whether `remote_path` is a Windows path, as [`find_path_os_family`] reads
/// it, that holds `%`, `$` or `` ` ``: characters that `cmd.exe` or
/// PowerShell expand inside double quotes. `C:\up\50%off.txt` gives `true`,
/// and `/home/user/50%off.txt` gives `false`.
pub(crate) fn has_windows_shell_expanded_character(remote_path: &str) -> bool {
    find_path_os_family(remote_path) == OsFamily::Windows && remote_path.contains(['%', '$', '`'])
}

/// Whether `path_character` stays a plain character of a bare word in
/// `cmd.exe` and in PowerShell: a letter or a digit of any script, or one of
/// `\ / : . _ - ~`. Every other character, such as a space, `&`, `(`, `;`,
/// `'` or `%`, makes a Windows path go inside double quotes.
fn is_plain_windows_path_character(path_character: char) -> bool {
    path_character.is_alphanumeric()
        || matches!(path_character, '\\' | '/' | ':' | '.' | '_' | '-' | '~')
}

/// `remote_path` written as a word quoted by `word_quoting` under the rules of
/// `session_os_family`:
///
/// | Family | Quoting | `/a b/it's.txt` or `C:\a b\x.txt` |
/// |---|---|---|
/// | POSIX | bare | `/a\ b/it\'s.txt`, or the single-quoted word for a path holding a newline |
/// | POSIX | single quotes | `'/a b/it'\''s.txt'` |
/// | POSIX | double quotes | `"/a b/it's.txt"`, with `\` before `$`, backquote, `"` and `\` |
/// | Windows | bare | `"C:\a b\x.txt"` for a path holding a character [`is_plain_windows_path_character`] rejects, else as it is |
/// | Windows | double quotes | `"C:\a b\x.txt"` |
/// | either | `file://` URL | `file:///a%20b/it%27s.txt` or `file:///C:/a%20b/x.txt` |
pub(crate) fn format_quoted_path(
    remote_path: &str,
    word_quoting: WordQuoting,
    session_os_family: OsFamily,
) -> String {
    match (word_quoting, session_os_family) {
        (WordQuoting::FileUrl, _) => format_file_url(remote_path, session_os_family),
        (WordQuoting::Bare | WordQuoting::SingleQuotes, OsFamily::Windows) => {
            if remote_path.chars().all(is_plain_windows_path_character) {
                remote_path.to_string()
            } else {
                format!("\"{remote_path}\"")
            }
        }
        (WordQuoting::DoubleQuotes, OsFamily::Windows) => format!("\"{remote_path}\""),
        (WordQuoting::Bare, OsFamily::Posix) if remote_path.contains('\n') => {
            format_quoted_path(remote_path, WordQuoting::SingleQuotes, OsFamily::Posix)
        }
        (WordQuoting::Bare, OsFamily::Posix) => {
            let mut quoted_path = String::with_capacity(remote_path.len());
            for path_character in remote_path.chars() {
                if POSIX_SHELL_SPECIAL_CHARACTERS.contains(path_character) {
                    quoted_path.push('\\');
                }
                quoted_path.push(path_character);
            }
            quoted_path
        }
        (WordQuoting::SingleQuotes, OsFamily::Posix) => {
            format!("'{}'", remote_path.replace('\'', "'\\''"))
        }
        (WordQuoting::DoubleQuotes, OsFamily::Posix) => {
            let mut quoted_path = String::with_capacity(remote_path.len() + 2);
            quoted_path.push('"');
            for path_character in remote_path.chars() {
                if matches!(path_character, '$' | '`' | '"' | '\\') {
                    quoted_path.push('\\');
                }
                quoted_path.push(path_character);
            }
            quoted_path.push('"');
            quoted_path
        }
    }
}

/// `remote_path` as a `file://` URL with an empty host: each byte that
/// [`is_url_path_byte_kept`] does not keep is written as `%XX`, and on Windows
/// each `\` becomes `/` and the drive path gets a leading `/`.
fn format_file_url(remote_path: &str, session_os_family: OsFamily) -> String {
    let url_path = match session_os_family {
        OsFamily::Windows => format!("/{}", remote_path.replace('\\', "/")),
        OsFamily::Posix => remote_path.to_string(),
    };
    let mut file_url = String::from("file://");
    for path_byte in url_path.bytes() {
        if is_url_path_byte_kept(path_byte) {
            file_url.push(char::from(path_byte));
        } else {
            file_url.push_str(&format!("%{path_byte:02X}"));
        }
    }
    file_url
}

#[cfg(test)]
mod tests;
