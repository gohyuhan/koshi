//! Tests of the forward spec grammar, the loopback URL port, and the
//! started and listing line shapes.

use super::*;

use koshi_core::forward::{
    ForwardConnectEnd, ForwardDirection, ForwardListenEnd, ForwardRecordState,
};

/// Parse a spec that must parse.
fn parse_ok(spec_text: &str, direction: ForwardDirection) -> ForwardSpec {
    parse_forward_spec(spec_text, direction).expect("the spec parses")
}

#[test]
fn a_bare_port_forwards_the_same_number() {
    assert_eq!(
        parse_ok("5173", ForwardDirection::ViewerListen),
        ForwardSpec {
            direction: ForwardDirection::ViewerListen,
            listen_end: ForwardListenEnd::Tcp {
                bind_address: None,
                port: 5173,
            },
            connect_end: ForwardConnectEnd::Tcp {
                host: "localhost".to_string(),
                port: 5173,
            },
        }
    );
}

#[test]
fn two_numbers_listen_and_connect_localhost() {
    assert_eq!(
        parse_ok("3001:3000", ForwardDirection::ViewerListen),
        ForwardSpec {
            direction: ForwardDirection::ViewerListen,
            listen_end: ForwardListenEnd::Tcp {
                bind_address: None,
                port: 3001,
            },
            connect_end: ForwardConnectEnd::Tcp {
                host: "localhost".to_string(),
                port: 3000,
            },
        }
    );
}

#[test]
fn three_parts_name_a_connect_host() {
    assert_eq!(
        parse_ok("5173:db.internal:5432", ForwardDirection::ViewerListen),
        ForwardSpec {
            direction: ForwardDirection::ViewerListen,
            listen_end: ForwardListenEnd::Tcp {
                bind_address: None,
                port: 5173,
            },
            connect_end: ForwardConnectEnd::Tcp {
                host: "db.internal".to_string(),
                port: 5432,
            },
        }
    );
}

#[test]
fn four_parts_name_a_bind_address() {
    assert_eq!(
        parse_ok(
            "192.168.1.20:3000:localhost:3000",
            ForwardDirection::RouterListen
        ),
        ForwardSpec {
            direction: ForwardDirection::RouterListen,
            listen_end: ForwardListenEnd::Tcp {
                bind_address: Some("192.168.1.20".to_string()),
                port: 3000,
            },
            connect_end: ForwardConnectEnd::Tcp {
                host: "localhost".to_string(),
                port: 3000,
            },
        }
    );
    assert_eq!(
        parse_ok("*:3000:localhost:3000", ForwardDirection::RouterListen).listen_end,
        ForwardListenEnd::Tcp {
            bind_address: Some("*".to_string()),
            port: 3000,
        }
    );
}

#[test]
fn a_bracketed_ipv6_bind_parses() {
    assert_eq!(
        parse_ok("[::1]:5173:localhost:5173", ForwardDirection::ViewerListen).listen_end,
        ForwardListenEnd::Tcp {
            bind_address: Some("[::1]".to_string()),
            port: 5173,
        }
    );
}

#[test]
fn a_socket_path_pair_parses() {
    assert_eq!(
        parse_ok(
            "/tmp/docker.sock:/var/run/docker.sock",
            ForwardDirection::ViewerListen
        ),
        ForwardSpec {
            direction: ForwardDirection::ViewerListen,
            listen_end: ForwardListenEnd::UnixSocket {
                socket_path_names: vec!["tmp".to_string(), "docker.sock".to_string()],
            },
            connect_end: ForwardConnectEnd::UnixSocket {
                socket_path_names: vec![
                    "var".to_string(),
                    "run".to_string(),
                    "docker.sock".to_string()
                ],
            },
        }
    );
}

#[test]
fn a_named_pipe_pair_parses() {
    assert_eq!(
        parse_ok(
            r"\\.\pipe\koshi-a:\\.\pipe\koshi-b",
            ForwardDirection::ViewerListen
        ),
        ForwardSpec {
            direction: ForwardDirection::ViewerListen,
            listen_end: ForwardListenEnd::NamedPipe {
                pipe_name: "koshi-a".to_string(),
            },
            connect_end: ForwardConnectEnd::NamedPipe {
                pipe_name: "koshi-b".to_string(),
            },
        }
    );
}

#[test]
fn breaking_specs_are_invalid_arguments() {
    for spec_text in [
        "",
        "abc",
        "5173:localhost",
        "99999",
        "5173:localhost:abc",
        "a:b:c:d:e",
        "/tmp/../etc/passwd:/var/run/app.sock",
        "5173:",
    ] {
        assert!(
            parse_forward_spec(spec_text, ForwardDirection::ViewerListen).is_err(),
            "{spec_text} must not parse"
        );
    }
}

#[test]
fn loopback_urls_name_their_port() {
    assert_eq!(
        find_loopback_url_port("http://localhost:5173/app"),
        Some(5173)
    );
    assert_eq!(
        find_loopback_url_port("http://127.0.0.1:38121/oauth"),
        Some(38121)
    );
    assert_eq!(find_loopback_url_port("http://[::1]:3000/"), Some(3000));
    assert_eq!(
        find_loopback_url_port("https://localhost/callback"),
        Some(443)
    );
    assert_eq!(find_loopback_url_port("http://localhost/"), Some(80));
}

#[test]
fn non_loopback_urls_name_no_port() {
    assert_eq!(find_loopback_url_port("https://example.com:5173/"), None);
    assert_eq!(find_loopback_url_port("ftp://localhost:21/"), None);
    assert_eq!(find_loopback_url_port("http://128.0.0.1:5173/"), None);
    assert_eq!(find_loopback_url_port("localhost:5173"), None);
    assert_eq!(find_loopback_url_port("http://127.5.0.9:8080/"), None);
    assert_eq!(find_loopback_url_port("http://localhost:0/"), None);
}

#[test]
fn started_lines_name_the_listen_place_first() {
    assert_eq!(
        format_started_line(
            ForwardDirection::ViewerListen,
            &ForwardListenEnd::Tcp {
                bind_address: None,
                port: 5173,
            },
            &ForwardConnectEnd::Tcp {
                host: "localhost".to_string(),
                port: 5173,
            },
            None,
            "desk",
        ),
        "localhost:5173 → desk"
    );
    assert_eq!(
        format_started_line(
            ForwardDirection::RouterListen,
            &ForwardListenEnd::Tcp {
                bind_address: None,
                port: 41234,
            },
            &ForwardConnectEnd::Tcp {
                host: "localhost".to_string(),
                port: 3000,
            },
            None,
            "desk",
        ),
        "desk:41234 → localhost:3000"
    );
}

#[test]
fn pane_started_lines_name_the_viewer_terminal_and_this_machine() {
    assert_eq!(
        format_started_line(
            ForwardDirection::ViewerListen,
            &ForwardListenEnd::Tcp {
                bind_address: None,
                port: 5173,
            },
            &ForwardConnectEnd::Tcp {
                host: "localhost".to_string(),
                port: 5173,
            },
            Some("alice"),
            "this machine",
        ),
        "alice:5173 → this machine"
    );
    assert_eq!(
        format_started_line(
            ForwardDirection::RouterListen,
            &ForwardListenEnd::Tcp {
                bind_address: None,
                port: 41234,
            },
            &ForwardConnectEnd::Tcp {
                host: "localhost".to_string(),
                port: 3000,
            },
            Some("alice"),
            "this machine",
        ),
        "this machine:41234 → alice:localhost:3000"
    );
}

#[test]
fn an_ipv6_connect_host_prints_in_brackets() {
    assert_eq!(
        format_started_line(
            ForwardDirection::RouterListen,
            &ForwardListenEnd::Tcp {
                bind_address: None,
                port: 41234,
            },
            &ForwardConnectEnd::Tcp {
                host: "::1".to_string(),
                port: 3000,
            },
            None,
            "desk",
        ),
        "desk:41234 → [::1]:3000"
    );
}

#[test]
fn a_bind_and_port_pair_listens_on_the_bind_and_connects_localhost() {
    assert_eq!(
        parse_ok("0.0.0.0:5173", ForwardDirection::RouterListen),
        ForwardSpec {
            direction: ForwardDirection::RouterListen,
            listen_end: ForwardListenEnd::Tcp {
                bind_address: Some("0.0.0.0".to_string()),
                port: 5173,
            },
            connect_end: ForwardConnectEnd::Tcp {
                host: "localhost".to_string(),
                port: 5173,
            },
        }
    );
}

#[test]
fn a_zero_connect_port_or_a_zero_same_number_port_is_invalid() {
    for spec_text in ["0", "5173:0", "*:0", "5173:db:0", "*:5173:db:0"] {
        assert!(
            parse_forward_spec(spec_text, ForwardDirection::ViewerListen).is_err(),
            "{spec_text} must not parse"
        );
    }
}

#[test]
fn a_zero_listen_port_with_a_connect_port_parses() {
    assert_eq!(
        parse_ok("0:3000", ForwardDirection::RouterListen).listen_end,
        ForwardListenEnd::Tcp {
            bind_address: None,
            port: 0,
        }
    );
    assert_eq!(
        parse_ok("*:0:localhost:3000", ForwardDirection::RouterListen).listen_end,
        ForwardListenEnd::Tcp {
            bind_address: Some("*".to_string()),
            port: 0,
        }
    );
}

#[test]
fn a_bracketed_ipv6_connect_host_parses_without_its_brackets() {
    assert_eq!(
        parse_ok("5173:[::1]:5432", ForwardDirection::ViewerListen).connect_end,
        ForwardConnectEnd::Tcp {
            host: "::1".to_string(),
            port: 5432,
        }
    );
    assert_eq!(
        parse_ok("*:5173:[fe80::1]:5432", ForwardDirection::ViewerListen).connect_end,
        ForwardConnectEnd::Tcp {
            host: "fe80::1".to_string(),
            port: 5432,
        }
    );
}

#[test]
fn a_connect_host_that_is_not_a_host_is_invalid() {
    for spec_text in [
        "5173:[db]:5432",
        "5173:[]:5432",
        "5173::5432",
        "*:5173::5432",
    ] {
        assert!(
            parse_forward_spec(spec_text, ForwardDirection::ViewerListen).is_err(),
            "{spec_text} must not parse"
        );
    }
}

#[test]
fn listing_rows_name_state_and_the_open_mark() {
    let open_row = ForwardRecordRow {
        forward_id: 3,
        direction: ForwardDirection::RouterListen,
        bound_listen_end: ForwardListenEnd::Tcp {
            bind_address: Some("*".to_string()),
            port: 3000,
        },
        connect_end: ForwardConnectEnd::Tcp {
            host: "localhost".to_string(),
            port: 3000,
        },
        state: ForwardRecordState::Away,
        is_open_to_other_machines: true,
        is_carried_by_this_connection: false,
    };
    assert_eq!(
        format_forward_row(&open_row, "desk"),
        "3  away  desk:*:3000 → localhost:3000  open to other machines"
    );
}
