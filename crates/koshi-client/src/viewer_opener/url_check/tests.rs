//! Tests for the check of one URL that a pane asks this terminal to open:
//! what is refused, what asks, and the text that shows where a URL goes.

use super::*;

/// The shown text of `url` when it always asks, or `None` when it does not.
fn find_asking_text(url: &str) -> Option<String> {
    let checked_url = check_url(url).unwrap_or_else(|| panic!("{url:?} is not refused"));
    checked_url.should_ask.then_some(checked_url.shown_text)
}

#[test]
fn a_url_that_an_app_can_read_as_something_else_is_refused() {
    for url in [
        "https://good.test/\u{1b}]0;pwn\u{7}",
        "https://good.test/\n",
        "https://good.test/a b",
        "https://good.test/\u{a0}",
        "https://good.test/\u{2028}x",
        "ssh://x -oProxyCommand=id",
        "ssh://-oProxyCommand=id/x",
        "ssh://user@-oProxyCommand=id",
        "ssh://%2DoProxyCommand=id",
        "ssh://-user@host",
        "--app=Terminal",
        "",
        "calc.exe",
        "C:\\Windows\\System32\\cmd.exe",
        "file:///etc/passwd",
        "FILE:///etc/passwd",
        "http://",
        "https:///?x=1",
        "http://user@/",
        "http://good.test:99999/",
        "http://good.test:+80/",
        "http://good.test:80:90/",
        "http://[::1/",
        "http://[::1]x/",
        "http://[localhost]/",
        "http://[fe80::1%25en0]/",
        "http://256.1.1.1/",
        "http://1.2.3.4.5/",
        "http://127.0.0.08/",
        "http://4294967296/",
        "http://good%00.test/",
        "http://good%2Ftest/",
        "http://good%zz.test/",
        "https://%2Dgood.test/",
    ] {
        assert_eq!(check_url(url), None, "{url:?}");
    }
}

#[test]
fn a_plain_url_asks_nothing_and_keeps_its_text() {
    for (url, url_scheme) in [
        ("https://good.test", "https"),
        ("HTTPS://Good.Test:8443/a?b=c#d", "https"),
        ("https://good.test/user@host:80/x", "https"),
        ("https://good.test?next=//-x@y", "https"),
        ("https://good.test/%E6%97%A5", "https"),
        ("https://good.test/日本", "https"),
        ("http://93.184.216.34/", "http"),
        ("http://192.168.1.10:8080/", "http"),
        ("http://[2001:db8::1]:8080/", "http"),
        ("http://localhost:5173/", "http"),
        ("http://LOCALHOST/", "http"),
        ("http://127.0.0.1:5173/", "http"),
        ("http://[::1]:5173/", "http"),
        ("http://notlocalhost/", "http"),
        ("ZoomMtg://join?id=1", "zoommtg"),
        ("mailto:-user@host.test", "mailto"),
        ("vscode://file/home/user/100%", "vscode"),
    ] {
        assert_eq!(
            check_url(url),
            Some(CheckedUrl {
                url_scheme: url_scheme.to_string(),
                shown_text: url.to_string(),
                should_ask: false,
            }),
            "{url:?}"
        );
    }
}

#[test]
fn a_url_that_runs_or_holds_its_own_content_always_asks() {
    for url in [
        "javascript:alert(1)",
        "JavaScript:alert(1)",
        "data:text/html,x",
        "vbscript:x",
    ] {
        assert_eq!(find_asking_text(url), Some(url.to_string()), "{url:?}");
    }
}

#[test]
fn a_misleading_web_url_asks_and_shows_the_host_it_opens() {
    for (url, shown_host) in [
        ("https://user:pw@evil.test@good.test/", "good.test"),
        ("https://good.test@evil.test/", "evil.test"),
        ("https://evil.test\\@good.test/", "evil.test"),
        ("https:evil.test", "evil.test"),
        ("https:/evil.test", "evil.test"),
        ("https:///evil.test/", "evil.test"),
        ("https:\\\\evil.test/", "evil.test"),
        ("https://%65vil.test/", "evil.test"),
        ("http://169.254.169.254/latest", "169.254.169.254"),
        ("http://2852039166/latest", "169.254.169.254"),
        ("http://0xA9.0376.43518/latest", "169.254.169.254"),
        ("http://169.254.169.254./", "169.254.169.254"),
        ("http://[::ffff:169.254.169.254]/", "::ffff:169.254.169.254"),
        ("http://[fe80::1]/", "fe80::1"),
        ("http://127.1/", "127.0.0.1"),
        ("http://127.5.0.9:8080/", "127.5.0.9"),
        ("http://0.0.0.0:8080/", "0.0.0.0"),
        ("http://0x/", "0.0.0.0"),
        ("http://[::]/", "::"),
        ("http://[::ffff:127.0.0.1]/", "::ffff:127.0.0.1"),
        ("http://localhost./", "localhost."),
        ("http://app.localhost/", "app.localhost"),
    ] {
        assert_eq!(
            find_asking_text(url),
            Some(format!("{url} (host {shown_host})")),
            "{url:?}"
        );
    }
}

#[test]
fn a_host_with_other_letters_asks_in_words() {
    for (url, shown_host) in [
        ("https://xn--e1awd7f.com", "xn--e1awd7f.com"),
        ("https://www.XN--e1awd7f.com/", "www.XN--e1awd7f.com"),
        ("https://аррle.test/", "аррle.test"),
        ("https://%D0%B0pple.test/", "аpple.test"),
    ] {
        assert_eq!(
            find_asking_text(url),
            Some(format!(
                "{url} (host {shown_host}, a name with letters that are not English)"
            )),
            "{url:?}"
        );
    }
}

#[test]
fn a_hidden_character_asks_and_is_written_out() {
    assert_eq!(
        find_asking_text("https://good.test/\u{202e}gpj.exe"),
        Some("https://good.test/<U+202E>gpj.exe (host good.test)".to_string())
    );
    assert_eq!(
        find_asking_text("zoommtg://jo\u{200b}in"),
        Some("zoommtg://jo<U+200B>in".to_string())
    );
    assert_eq!(
        find_asking_text("https://go\u{200b}od.test/"),
        Some(
            "https://go<U+200B>od.test/ (host go<U+200B>od.test, a name with letters that are \
             not English)"
                .to_string()
        )
    );
}

#[test]
fn the_host_stands_after_a_url_too_long_to_show_whole() {
    let url = format!("https://{}@evil.test/", "a".repeat(600));
    let shown_text = find_asking_text(&url).expect("the URL asks");
    assert_eq!(
        shown_text,
        format!("https://{}… (host evil.test)", "a".repeat(501))
    );
}

#[test]
fn every_short_authority_is_checked_without_a_panic() {
    let pieces = [
        "/", "\\", "@", ":", "[", "]", "%", "%2", "%41", "-", ".", "0x", "9", "é", "?",
    ];
    for first_piece in pieces {
        for second_piece in pieces {
            for third_piece in pieces {
                let url = format!("http:{first_piece}{second_piece}{third_piece}");
                if let Some(checked_url) = check_url(&url) {
                    assert_eq!(checked_url.url_scheme, "http", "{url:?}");
                }
            }
        }
    }
}
