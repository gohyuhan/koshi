//! Short strings: bounding and filtering the ones koshi takes from something it
//! does not control, checking a URL scheme, and counting a noun in the ones it
//! prints.
//!
//! Reported text is what a pane's own program reports about itself through
//! `OSC 0/1/2`, `OSC 7`, the notifications of `OSC 9`, `OSC 777` and `OSC 99`,
//! and the `title` and `msg` of an `OSC 7501` program status report, and what a
//! remote peer reports about its sessions, tabs, panes and server. A pane's
//! screen content is not reported text and passes through untouched.

/// The longest string [`sanitize_reported_text`] returns, in bytes. A longer
/// one is cut at the last character boundary that fits. 512 bytes holds 512
/// ASCII characters, or 170 three-byte characters such as `日`.
pub const MAX_REPORTED_TEXT_BYTE_COUNT: usize = 512;

/// Whether `scheme_text` is a URL scheme: one ASCII letter followed by one or
/// more ASCII letters, digits, `+`, `-` or `.`. A one-letter text is not a
/// scheme, so the drive letter of a Windows path is not one.
///
/// Example: `zoommtg` and `svn+ssh` are schemes, and `C`, `1http` and
/// `ht tp` are not.
#[must_use]
pub fn is_url_scheme(scheme_text: &str) -> bool {
    let mut scheme_characters = scheme_text.chars();
    scheme_text.len() >= 2
        && scheme_characters
            .next()
            .is_some_and(|first_character| first_character.is_ascii_alphabetic())
        && scheme_characters.all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '+' | '-' | '.')
        })
}

/// Whether [`sanitize_reported_text`] removes `character`.
///
/// Five classes are removed:
///
/// - control characters ([`char::is_control`], Unicode `Cc`): `U+0000`–`U+001F`,
///   `U+007F`, and `U+0080`–`U+009F`
/// - the twelve Unicode `Bidi_Control` characters: `U+202A`–`U+202E`,
///   `U+2066`–`U+2069`, `U+200E`, `U+200F`, `U+061C`
/// - the line and paragraph separators `U+2028` and `U+2029`
/// - the noncharacters `U+FFFE` and `U+FFFF`, and the interlinear annotation
///   marks `U+FFF9`–`U+FFFB`
/// - the tag characters `U+E0000`–`U+E007F`
///
/// Every other character is kept, including zero-width joiners, combining
/// marks and variation selectors. A tag-sequence flag keeps its base character
/// and loses its region.
pub fn is_refused_character(character: char) -> bool {
    matches!(character,
        '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        | '\u{200E}' | '\u{200F}' | '\u{061C}'
        | '\u{2028}' | '\u{2029}'
        | '\u{FFF9}'..='\u{FFFB}'
        | '\u{FFFE}' | '\u{FFFF}'
        | '\u{E0000}'..='\u{E007F}'
    ) || character.is_control()
}

/// `raw_reported_text` with every control, bidi-control, line and paragraph separator,
/// noncharacter, interlinear annotation and tag character removed, cut to
/// [`MAX_REPORTED_TEXT_BYTE_COUNT`].
///
/// A removed character consumes none of the byte budget. The cut keeps the
/// start and lands on a character boundary, so the result is never longer than
/// [`MAX_REPORTED_TEXT_BYTE_COUNT`] and never holds a partial character. It may end
/// inside a grapheme cluster: a string cut mid emoji sequence can end on a
/// joiner.
///
/// - `"a\u{7f}b"` → `"ab"`
/// - `"\u{202E}gpj.exe"` → `"gpj.exe"`
/// - 1000 `U+007F` followed by `"shell"` → `"shell"`
/// - 5 MiB of `"a"` → the first 512 of them
/// - `"日"` repeated 1000 times → 510 bytes, 170 characters
#[must_use]
pub fn sanitize_reported_text(raw_reported_text: &str) -> String {
    sanitize_text_to_byte_count(raw_reported_text, MAX_REPORTED_TEXT_BYTE_COUNT)
}

/// `raw_text` with every character [`sanitize_reported_text`] removes removed,
/// cut to `max_byte_count` bytes at the last character boundary that fits.
///
/// A removed character consumes none of the byte budget. Example — with a
/// `max_byte_count` of 4, `"ab\u{1b}cdef"` → `"abcd"`, and `"日日"` → `"日"`.
#[must_use]
pub fn sanitize_text_to_byte_count(raw_text: &str, max_byte_count: usize) -> String {
    let mut sanitized_text = String::with_capacity(raw_text.len().min(max_byte_count));
    for character in raw_text
        .chars()
        .filter(|character| !is_refused_character(*character))
    {
        if sanitized_text.len() + character.len_utf8() > max_byte_count {
            break;
        }
        sanitized_text.push(character);
    }
    sanitized_text
}

/// `raw_text` with every character [`sanitize_reported_text`] removes removed,
/// and nothing cut: the result is as long as `raw_text` less those characters.
///
/// Example — `"desk\u{1b}[2J.local:7654"` → `"desk[2J.local:7654"`.
#[must_use]
pub fn remove_refused_characters(raw_text: &str) -> String {
    raw_text
        .chars()
        .filter(|character| !is_refused_character(*character))
        .collect()
}

/// Whether `character` changes how a text reads and is not drawn itself: a
/// character [`is_refused_character`] names, or a Unicode
/// `Default_Ignorable_Code_Point` such as the zero-width space `U+200B` and
/// the soft hyphen `U+00AD`.
#[must_use]
pub fn is_hidden_character(character: char) -> bool {
    is_refused_character(character)
        || matches!(character,
            '\u{00AD}' | '\u{034F}' | '\u{061C}'
            | '\u{115F}'..='\u{1160}' | '\u{17B4}'..='\u{17B5}' | '\u{180B}'..='\u{180F}'
            | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{206F}'
            | '\u{3164}' | '\u{FE00}'..='\u{FE0F}' | '\u{FEFF}' | '\u{FFA0}'
            | '\u{FFF0}'..='\u{FFF8}' | '\u{1BCA0}'..='\u{1BCA3}'
            | '\u{1D173}'..='\u{1D17A}' | '\u{E0000}'..='\u{E0FFF}'
        )
}

/// `raw_text` with each hidden character ([`is_hidden_character`]) written as
/// `<U+XXXX>`, its code point in four or more hex digits. A result longer than
/// [`MAX_REPORTED_TEXT_BYTE_COUNT`] is cut at the last whole character or
/// `<U+XXXX>` that leaves room for the `…` that then ends it.
///
/// - `"\u{202E}gpj.exe"` → `"<U+202E>gpj.exe"`
/// - `"report.pdf"` → `"report.pdf"`
/// - 600 of `"a"` → 509 of them, then `…`
#[must_use]
pub fn format_visible_text(raw_text: &str) -> String {
    let mut visible_text = String::new();
    let mut cut_byte_count = 0;
    for character in raw_text.chars() {
        if is_hidden_character(character) {
            visible_text.push_str(&format!("<U+{:04X}>", u32::from(character)));
        } else {
            visible_text.push(character);
        }
        if visible_text.len() > MAX_REPORTED_TEXT_BYTE_COUNT {
            visible_text.truncate(cut_byte_count);
            visible_text.push('…');
            break;
        }
        if visible_text.len() + '…'.len_utf8() <= MAX_REPORTED_TEXT_BYTE_COUNT {
            cut_byte_count = visible_text.len();
        }
    }
    visible_text
}

/// The longest host name [`is_shareable_host_name`] accepts, in bytes: the
/// longest text form of a DNS name.
pub const MAX_HOST_NAME_BYTE_COUNT: usize = 253;

/// Whether `host_name` can name a machine to the people who connect to it: it
/// starts with an ASCII letter or digit, holds only ASCII letters, digits, `.`,
/// `-` and `_`, has no dot-separated part that reads `localhost` in any case,
/// and is at most [`MAX_HOST_NAME_BYTE_COUNT`] bytes long.
///
/// Example: `desk` and `desk.lan` can. `localhost.localdomain`, `-desk`,
/// `my desk`, `desk$(id)` and an empty text cannot.
#[must_use]
pub fn is_shareable_host_name(host_name: &str) -> bool {
    host_name.len() <= MAX_HOST_NAME_BYTE_COUNT
        && host_name.starts_with(|first_character: char| first_character.is_ascii_alphanumeric())
        && host_name.chars().all(|host_name_character| {
            host_name_character.is_ascii_alphanumeric()
                || matches!(host_name_character, '.' | '-' | '_')
        })
        && !host_name
            .split('.')
            .any(|host_name_part| host_name_part.eq_ignore_ascii_case("localhost"))
}

/// `quantity` and the noun for it: `singular_noun` when `quantity` is 1,
/// `plural_noun` otherwise. `(2, "grant", "grants")` gives `"2 grants"`, and
/// `(1, "process", "processes")` gives `"1 process"`.
#[must_use]
pub fn format_counted_noun(quantity: usize, singular_noun: &str, plural_noun: &str) -> String {
    if quantity == 1 {
        format!("{quantity} {singular_noun}")
    } else {
        format!("{quantity} {plural_noun}")
    }
}

#[cfg(test)]
mod tests;

/// `encoded_text` with each `%XX` replaced by the byte `XX` names. `None` for a
/// `%` not followed by two hex digits and for bytes that are not UTF-8.
///
/// Example: `/home/user/my%20notes.md` gives `/home/user/my notes.md`.
#[must_use]
pub fn decode_percent_escapes(encoded_text: &str) -> Option<String> {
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

/// The host and the percent-decoded path ([`decode_percent_escapes`]) of the
/// `file://` URL `url_text`: the host is the text between `file://` and the
/// next `/`, and the path starts at that `/`. `None` for a text that does
/// not start with `file://`, a URL with no `/` after its host, and a path
/// that does not decode.
///
/// The `file:` scheme is ASCII case-insensitive. A `?` or `#` before the
/// first path `/` gives `None`. A `?` or `#` in the path ends it before
/// percent-decoding.
///
/// Example: `file://desk/home/user/my%20notes.md` gives `desk` and
/// `/home/user/my notes.md`, `FILE:///C:/Users/x` gives an empty host and
/// `/C:/Users/x`, and `file://desk/home/user/report.pdf?download=1` gives
/// `desk` and `/home/user/report.pdf`.
#[must_use]
pub fn parse_file_url(url_text: &str) -> Option<(&str, String)> {
    let scheme_prefix = url_text.get(.."file://".len())?;
    if !scheme_prefix.eq_ignore_ascii_case("file://") {
        return None;
    }
    let url_rest = &url_text["file://".len()..];
    let path_start = url_rest.find('/')?;
    let host = &url_rest[..path_start];
    if host.contains(['?', '#']) {
        return None;
    }
    let path_with_suffix = &url_rest[path_start..];
    let path = path_with_suffix
        .find(['?', '#'])
        .map_or(path_with_suffix, |path_end| &path_with_suffix[..path_end]);
    let decoded_path = decode_percent_escapes(path)?;
    Some((host, decoded_path))
}

/// The `file://` URL of the path `url_path` on the machine `host_name`. Each
/// byte of the path is written as `%XX`, other than an ASCII letter or digit,
/// `-`, `.`, `_`, `~`, `/` and `:`. An empty `host_name` names no machine.
/// `url_path` starts with `/` and separates its folders with `/`, a Windows
/// path included: `/C:/Users/x`.
///
/// Example: `desk` and `/home/user/my notes.md` give
/// `file://desk/home/user/my%20notes.md`.
#[must_use]
pub fn format_file_url(host_name: &str, url_path: &str) -> String {
    let mut file_url = format!("file://{host_name}");
    for path_byte in url_path.bytes() {
        if path_byte.is_ascii_alphanumeric()
            || matches!(path_byte, b'-' | b'.' | b'_' | b'~' | b'/' | b':')
        {
            file_url.push(char::from(path_byte));
        } else {
            file_url.push_str(&format!("%{path_byte:02X}"));
        }
    }
    file_url
}

/// The Windows drive path in `url_path`, the decoded path of a `file://` URL
/// ([`parse_file_url`]): the text after its first `/` when a drive letter and
/// `:` follow that `/`. `None` for every other path.
///
/// Example: `/C:/Users/x` gives `C:/Users/x`, and `/home/user` gives `None`.
#[must_use]
pub fn find_drive_path_in_url_path(url_path: &str) -> Option<&str> {
    let drive_path = url_path.strip_prefix('/')?;
    let drive_path_bytes = drive_path.as_bytes();
    let has_drive = drive_path_bytes
        .first()
        .is_some_and(u8::is_ascii_alphabetic)
        && drive_path_bytes.get(1) == Some(&b':');
    has_drive.then_some(drive_path)
}
