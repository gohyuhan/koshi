//! The check of one URL that a pane asks this terminal to open.
//!
//! [`check_url`] refuses a URL that a browser or an app can read as something
//! else than one address. It marks a URL whose text can mislead the person
//! about where it goes, and writes the text that shows where. It reads the
//! host of an `http` or `https` URL as a browser does (the WHATWG URL
//! Standard): `\` counts as `/`, the host starts after the last `@`, and
//! `2852039166` is the address `169.254.169.254`.
//!
//! Example: `https://user:pw@evil.test@good.test/` is marked, and its text
//! ends with ` (host good.test)`.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use koshi_core::text::{decode_percent_escapes, format_visible_text, is_hidden_character};
use koshi_ipc::protocol::find_url_scheme;

/// The schemes whose URLs run the script or show the page that the URL itself
/// holds.
const CONTENT_URL_SCHEMES: [&str; 3] = ["javascript", "data", "vbscript"];

/// One URL that [`check_url`] did not refuse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct CheckedUrl {
    /// The scheme in ASCII lower case, such as `https`.
    pub(super) url_scheme: String,
    /// The URL as a question shows it ([`format_visible_text`]), with the
    /// host it opens after a misleading `http` or `https` URL.
    pub(super) shown_text: String,
    /// Whether the person answers a question about this URL whatever
    /// `open-url-schemes` lists.
    pub(super) should_ask: bool,
}

/// The host that an `http` or `https` URL opens.
#[derive(Debug, Clone, PartialEq, Eq)]
enum WebHost {
    /// An IP address.
    Address(IpAddr),
    /// A name, percent-decoded.
    Name(String),
}

/// Check `url`. `None` refuses it:
///
/// - a URL with a control character, a space or another Unicode white space;
/// - a text with no scheme ([`find_url_scheme`]), and the scheme `file`;
/// - a URL whose user name or host starts with `-`, percent-decoded, after
///   `//` and for any scheme;
/// - an `http` or `https` URL whose host or port a browser refuses.
///
/// [`should_ask`](CheckedUrl::should_ask) is set for:
///
/// - the schemes `javascript`, `data` and `vbscript`;
/// - a URL of any scheme with a hidden character ([`is_hidden_character`]);
/// - an `http` or `https` URL that [`is_misleading_web_url`] names.
pub(super) fn check_url(url: &str) -> Option<CheckedUrl> {
    let has_refused_character = url
        .chars()
        .any(|character| character.is_control() || character.is_whitespace());
    if has_refused_character {
        return None;
    }
    let url_scheme = find_url_scheme(url)?;
    let scheme_rest = &url[url_scheme.len() + 1..];
    let url_scheme = url_scheme.to_ascii_lowercase();
    if url_scheme == "file" || has_option_like_authority(scheme_rest) {
        return None;
    }
    let mut shown_text = format_visible_text(url);
    let mut should_ask =
        CONTENT_URL_SCHEMES.contains(&url_scheme.as_str()) || url.chars().any(is_hidden_character);
    if url_scheme == "http" || url_scheme == "https" {
        let (user_info, host_text) = split_web_authority(scheme_rest)?;
        let web_host = parse_web_host(host_text)?;
        if is_misleading_web_url(scheme_rest, user_info, host_text, &web_host) {
            should_ask = true;
        }
        if should_ask {
            shown_text.push_str(&format!(" ({})", format_web_host(&web_host)));
        }
    }
    Some(CheckedUrl {
        url_scheme,
        shown_text,
        should_ask,
    })
}

/// Whether `scheme_rest`, the text of a URL after its scheme and `:`, has an
/// authority whose user name or host starts with `-` once it is
/// percent-decoded, or does not percent-decode.
///
/// Example: `//-oProxyCommand=id/x` and `//user@%2Dhost` have one.
fn has_option_like_authority(scheme_rest: &str) -> bool {
    let Some(authority_and_path) = scheme_rest.strip_prefix("//") else {
        return false;
    };
    let authority_end = authority_and_path
        .find(['/', '\\', '?', '#'])
        .unwrap_or(authority_and_path.len());
    authority_and_path[..authority_end]
        .split('@')
        .any(|authority_part| {
            decode_percent_escapes(authority_part)
                .is_none_or(|decoded_part| decoded_part.starts_with('-'))
        })
}

/// The user information and the host of an `http` or `https` URL, with
/// `scheme_rest` the text after its scheme and `:`. The user information is
/// `None` for a URL with no `@` before its path. `None` for a port that is not
/// a number up to 65535.
///
/// Example: `//user:pw@good.test:8080/x` gives `user:pw` and `good.test`.
fn split_web_authority(scheme_rest: &str) -> Option<(Option<&str>, &str)> {
    let authority_and_path = scheme_rest.trim_start_matches(['/', '\\']);
    let authority_end = authority_and_path
        .find(['/', '\\', '?', '#'])
        .unwrap_or(authority_and_path.len());
    let authority = &authority_and_path[..authority_end];
    let (user_info, host_and_port) = match authority.rsplit_once('@') {
        Some((user_info, host_and_port)) => (Some(user_info), host_and_port),
        None => (None, authority),
    };
    let host_end = match host_and_port.find(']') {
        Some(bracket_index) => bracket_index + 1,
        None => host_and_port.find(':').unwrap_or(host_and_port.len()),
    };
    let (host_text, port_part) = host_and_port.split_at(host_end);
    let port_text = match port_part.strip_prefix(':') {
        Some(port_text) => port_text,
        None if port_part.is_empty() => "",
        None => return None,
    };
    let is_port_valid = port_text.is_empty()
        || (port_text
            .bytes()
            .all(|port_byte| port_byte.is_ascii_digit())
            && port_text.parse::<u16>().is_ok());
    is_port_valid.then_some((user_info, host_text))
}

/// The host that `host_text` names in an `http` or `https` URL. `None` for a
/// host that a browser refuses: an empty one, one with a character that no host
/// holds, and one that ends in a number and is no IPv4 address.
///
/// Example: `[::1]` and `0x7f.1` give the addresses `::1` and `127.0.0.1`, and
/// `good.test` gives a name.
fn parse_web_host(host_text: &str) -> Option<WebHost> {
    if let Some(bracketed_text) = host_text.strip_prefix('[') {
        let address: Ipv6Addr = bracketed_text.strip_suffix(']')?.parse().ok()?;
        return Some(WebHost::Address(IpAddr::V6(address)));
    }
    let host_name = decode_percent_escapes(host_text)?;
    let has_refused_character = host_name.chars().any(|character| {
        character.is_control() || character.is_whitespace() || "#/:<>?@[\\]^|%".contains(character)
    });
    if host_name.is_empty() || has_refused_character {
        return None;
    }
    let dotted_name = host_name.strip_suffix('.').unwrap_or(&host_name);
    let last_part = dotted_name.rsplit('.').next().unwrap_or(dotted_name);
    let is_number = !last_part.is_empty()
        && (last_part
            .bytes()
            .all(|part_byte| part_byte.is_ascii_digit())
            || parse_ipv4_part(last_part).is_some());
    if is_number {
        return parse_ipv4_number_form(dotted_name)
            .map(|address| WebHost::Address(IpAddr::V4(address)));
    }
    Some(WebHost::Name(host_name))
}

/// The IPv4 address that `dotted_name` writes as one to four numbers, where
/// the last number fills every byte the others leave. `None` for any other
/// text.
///
/// Example: `2852039166`, `0xa9.254.43518` and `169.254.169.254` give
/// `169.254.169.254`.
fn parse_ipv4_number_form(dotted_name: &str) -> Option<Ipv4Addr> {
    let part_numbers: Vec<u32> = dotted_name
        .split('.')
        .map(parse_ipv4_part)
        .collect::<Option<_>>()?;
    let (last_number, first_numbers) = part_numbers.split_last()?;
    if first_numbers.len() > 3 {
        return None;
    }
    let mut address_number: u64 = 0;
    for first_number in first_numbers {
        address_number = address_number * 256 + u64::from(u8::try_from(*first_number).ok()?);
    }
    let last_number_limit = 256_u64.pow(4 - u32::try_from(first_numbers.len()).ok()?);
    if u64::from(*last_number) >= last_number_limit {
        return None;
    }
    address_number = address_number * last_number_limit + u64::from(*last_number);
    u32::try_from(address_number).ok().map(Ipv4Addr::from)
}

/// The number one part of an IPv4 address writes: hex after `0x` or `0X`, octal
/// after another leading `0`, decimal otherwise. `0x` alone is `0`. `None` for
/// any other text.
fn parse_ipv4_part(part_text: &str) -> Option<u32> {
    let hex_digits = part_text
        .strip_prefix("0x")
        .or_else(|| part_text.strip_prefix("0X"));
    let (digits, radix) = match hex_digits {
        Some("") => return Some(0),
        Some(hex_digits) => (hex_digits, 16),
        None if part_text.len() > 1 && part_text.starts_with('0') => (&part_text[1..], 8),
        None => (part_text, 10),
    };
    if digits.starts_with('+') {
        return None;
    }
    u32::from_str_radix(digits, radix).ok()
}

/// Whether an `http` or `https` URL opens a host that its text can hide, or an
/// address of this machine or its own network link. `scheme_rest` is the text
/// after the scheme and `:`, `user_info` and `host_text` are its parts
/// ([`split_web_authority`]), and `web_host` is the host they name. One of
/// these is enough:
///
/// - the authority does not follow exactly `//`, or a `\` ends it;
/// - the URL holds user information;
/// - the host holds a `%`, a character that is not ASCII, or a part that starts
///   with `xn--`;
/// - an IPv4 host is not written as four plain numbers, such as `2852039166`;
/// - the host is a link-local address, such as `169.254.169.254`;
/// - the host is this machine, and is not written `localhost`, `127.0.0.1` or
///   `[::1]`.
fn is_misleading_web_url(
    scheme_rest: &str,
    user_info: Option<&str>,
    host_text: &str,
    web_host: &WebHost,
) -> bool {
    let has_plain_start = scheme_rest
        .strip_prefix("//")
        .is_some_and(|authority_and_path| {
            !authority_and_path.starts_with(['/', '\\'])
                && authority_and_path
                    .find(['/', '\\', '?', '#'])
                    .is_none_or(|authority_end| {
                        !authority_and_path[authority_end..].starts_with('\\')
                    })
        });
    if !has_plain_start || user_info.is_some() || host_text.contains('%') || !host_text.is_ascii() {
        return true;
    }
    match web_host {
        WebHost::Address(address) => {
            let plain_address = address.to_canonical();
            let is_plainly_written = address.is_ipv6() || host_text == address.to_string();
            let is_link_local = match plain_address {
                IpAddr::V4(address) => address.is_link_local(),
                IpAddr::V6(address) => address.is_unicast_link_local(),
            };
            let is_hidden_loopback = (plain_address.is_loopback()
                || plain_address.is_unspecified())
                && *address != IpAddr::V4(Ipv4Addr::LOCALHOST)
                && *address != IpAddr::V6(Ipv6Addr::LOCALHOST);
            !is_plainly_written || is_link_local || is_hidden_loopback
        }
        WebHost::Name(host_name) => {
            has_encoded_name_part(host_name)
                || (!host_name.eq_ignore_ascii_case("localhost") && is_localhost_name(host_name))
        }
    }
}

/// Whether `host_name` is `localhost` or ends in `.localhost`, in any case and
/// with or without a last `.`.
fn is_localhost_name(host_name: &str) -> bool {
    host_name
        .strip_suffix('.')
        .unwrap_or(host_name)
        .rsplit('.')
        .next()
        .is_some_and(|last_part| last_part.eq_ignore_ascii_case("localhost"))
}

/// Whether a part of `host_name` starts with `xn--`, the ASCII form of a name
/// with other letters.
fn has_encoded_name_part(host_name: &str) -> bool {
    host_name.split('.').any(|name_part| {
        name_part
            .get(..4)
            .is_some_and(|part_start| part_start.eq_ignore_ascii_case("xn--"))
    })
}

/// The words that name `web_host` after a misleading URL.
///
/// - `good.test` → `host good.test`
/// - `xn--e1awd7f.com` → `host xn--e1awd7f.com, a name with letters that are
///   not English`
fn format_web_host(web_host: &WebHost) -> String {
    match web_host {
        WebHost::Address(address) => format!("host {address}"),
        WebHost::Name(host_name) => {
            let shown_host = format_visible_text(host_name);
            if host_name.is_ascii() && !has_encoded_name_part(host_name) {
                format!("host {shown_host}")
            } else {
                format!("host {shown_host}, a name with letters that are not English")
            }
        }
    }
}

#[cfg(test)]
mod tests;
