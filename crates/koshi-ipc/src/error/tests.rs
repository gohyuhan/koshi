//! Tests for the `Display` wording of every [`IpcError`] variant, including
//! which remote access file a failure names and the changed-certificate
//! refusal, and for the part of each message
//! [`IpcError::render_sanitized_message`] cuts.

use koshi_core::text::MAX_REPORTED_TEXT_BYTE_COUNT;

use super::*;

#[test]
fn transport_error_display_carries_the_detail() {
    let ipc_error = IpcError::Transport {
        error_detail: "socket reset".to_string(),
    };
    assert_eq!(ipc_error.to_string(), "ipc transport error: socket reset");
}

#[test]
fn disconnected_error_display_is_a_fixed_message() {
    assert_eq!(IpcError::Disconnected.to_string(), "ipc peer disconnected");
}

#[test]
fn frame_too_large_display_names_both_sizes() {
    let ipc_error = IpcError::FrameTooLarge {
        frame_byte_count: 20_000_000,
        maximum_frame_byte_count: 16_777_216,
    };
    assert_eq!(
        ipc_error.to_string(),
        "ipc frame of 20000000 bytes exceeds the 16777216-byte limit"
    );
}

#[test]
fn malformed_frame_display_carries_the_detail() {
    let ipc_error = IpcError::MalformedFrame {
        error_detail: "expected value at line 1 column 1".to_string(),
    };
    assert_eq!(
        ipc_error.to_string(),
        "ipc frame is not a readable message: expected value at line 1 column 1"
    );
}

#[test]
fn untrusted_socket_display_names_the_address_and_reason() {
    let ipc_error = IpcError::UntrustedSocket {
        socket_address: "/tmp/evil.sock".to_string(),
        trust_failure_reason: "not directly inside the koshi runtime directory".to_string(),
    };
    assert_eq!(
        ipc_error.to_string(),
        "untrusted socket address /tmp/evil.sock: not directly inside the koshi runtime directory"
    );
}

#[test]
fn no_listener_display_names_the_address() {
    let ipc_error = IpcError::NoListener {
        socket_address: "/run/koshi/session-abc.sock".to_string(),
    };
    assert_eq!(
        ipc_error.to_string(),
        "no koshi is listening at /run/koshi/session-abc.sock"
    );
}

#[test]
fn peer_is_other_user_display_names_the_address() {
    let ipc_error = IpcError::PeerIsOtherUser {
        socket_address: "koshi-router-1".to_string(),
    };
    assert_eq!(
        ipc_error.to_string(),
        "the koshi listening at koshi-router-1 runs as another user"
    );
}

#[test]
fn socket_busy_display_names_the_address() {
    let ipc_error = IpcError::SocketBusy {
        socket_address: "/run/koshi/session-abc.sock".to_string(),
    };
    assert_eq!(
        ipc_error.to_string(),
        "another process is already listening at /run/koshi/session-abc.sock"
    );
}

#[test]
fn endpoint_file_missing_display_names_the_path() {
    let ipc_error = IpcError::EndpointFileMissing {
        endpoint_file_path: "/run/koshi/session-abc.json".to_string(),
    };
    assert_eq!(
        ipc_error.to_string(),
        "no endpoint file at /run/koshi/session-abc.json"
    );
}

#[test]
fn endpoint_file_unreadable_display_names_the_path_and_detail() {
    let ipc_error = IpcError::EndpointFileUnreadable {
        endpoint_file_path: "/run/koshi/session-abc.json".to_string(),
        error_detail: "expected value at line 1 column 1".to_string(),
    };
    assert_eq!(
        ipc_error.to_string(),
        "endpoint file /run/koshi/session-abc.json is unreadable: expected value at line 1 column 1"
    );
}

#[test]
fn endpoint_file_write_display_names_the_path_and_detail() {
    let ipc_error = IpcError::EndpointFileWrite {
        endpoint_file_path: "/run/koshi/session-abc.json".to_string(),
        error_detail: "storage io error: permission denied".to_string(),
    };
    assert_eq!(
        ipc_error.to_string(),
        "endpoint file /run/koshi/session-abc.json could not be written: storage io error: permission denied"
    );
}

#[test]
fn connect_refused_display_names_the_address_and_the_way_out() {
    let ipc_error = IpcError::ConnectRefused {
        server_address: "laptop.local:7654".to_string(),
    };
    assert_eq!(
        ipc_error.to_string(),
        "laptop.local:7654 refused the connection: nothing is listening on that port. \
         if remote access is not enabled on that machine, run `koshi share open` \
         there to open the port"
    );
}

#[test]
fn connect_timed_out_display_names_the_address_and_what_to_check() {
    let ipc_error = IpcError::ConnectTimedOut {
        server_address: "laptop.local:7654".to_string(),
    };
    assert_eq!(
        ipc_error.to_string(),
        "connecting to laptop.local:7654 timed out: nothing answered. check that the \
         machine is up, the address and port are right, and the network path \
         allows it"
    );
}

#[test]
fn tls_handshake_failed_display_names_the_address_and_detail() {
    let ipc_error = IpcError::TlsHandshakeFailed {
        server_address: "laptop.local:7654".to_string(),
        error_detail: "received fatal alert: HandshakeFailure".to_string(),
    };
    assert_eq!(
        ipc_error.to_string(),
        "the TLS handshake with laptop.local:7654 failed: received fatal alert: HandshakeFailure"
    );
}

#[test]
fn tls_key_exchange_refused_display_names_the_address_the_group_and_the_next_step() {
    let ipc_error = IpcError::TlsKeyExchangeRefused {
        server_address: "laptop.local:7654".to_string(),
    };
    assert_eq!(
        ipc_error.to_string(),
        "laptop.local:7654 refused koshi's TLS key exchange. koshi connects only with the \
         X25519MLKEM768 key exchange, and every koshi server offers it. check that \
         laptop.local:7654 is the address and port that `koshi share open` prints on that \
         machine"
    );
    assert_eq!(ipc_error.render_sanitized_message(), ipc_error.to_string());
}

#[test]
fn tls_handshake_closed_display_names_the_address_every_cause_and_the_next_step() {
    let ipc_error = IpcError::TlsHandshakeClosed {
        server_address: "laptop.local:7654".to_string(),
    };
    assert_eq!(
        ipc_error.to_string(),
        "the connection to laptop.local:7654 closed during the TLS handshake. a koshi server \
         closes a connection this way when it restarts or stops, when 64 others wait to \
         present a secret, and when the address it comes from opened 10 that were not \
         admitted in 60 seconds. dial again in 60 seconds. if it keeps happening, run `koshi \
         doctor` on that machine to check that koshi serves that port"
    );
}

#[test]
fn each_remote_file_displays_as_its_own_name() {
    assert_eq!(RemoteFile::SavedServers.to_string(), "saved servers file");
    assert_eq!(
        RemoteFile::Certificate.to_string(),
        "remote access certificate"
    );
    assert_eq!(
        RemoteFile::RemoteAccessRecord.to_string(),
        "remote access record"
    );
    assert_eq!(
        RemoteFile::TokenStore.to_string(),
        "remote access token store"
    );
}

#[test]
fn a_remote_file_names_which_file_it_is_as_well_as_its_path() {
    // Each of the four reads as its own thing, so a saved-servers failure on
    // the dialling machine never reads as a token store failure on the
    // serving one.
    assert_eq!(
        IpcError::RemoteFileUnreadable {
            remote_file: RemoteFile::SavedServers,
            remote_file_path: "/home/alice/.local/share/koshi/remote/servers".to_string(),
            error_detail: "expected value at line 1 column 1".to_string(),
        }
        .to_string(),
        "the saved servers file at /home/alice/.local/share/koshi/remote/servers is unreadable: \
         expected value at line 1 column 1"
    );
    assert_eq!(
        IpcError::RemoteFileUnreadable {
            remote_file: RemoteFile::Certificate,
            remote_file_path: "/var/lib/koshi/remote/cert".to_string(),
            error_detail: "format 2 is not the 1 this build reads".to_string(),
        }
        .to_string(),
        "the remote access certificate at /var/lib/koshi/remote/cert is unreadable: \
         format 2 is not the 1 this build reads"
    );
    assert_eq!(
        IpcError::RemoteFileWrite {
            remote_file: RemoteFile::RemoteAccessRecord,
            remote_file_path: "/var/lib/koshi/remote/enabled".to_string(),
            error_detail: "permission denied".to_string(),
        }
        .to_string(),
        "the remote access record at /var/lib/koshi/remote/enabled could not be written: \
         permission denied"
    );
    assert_eq!(
        IpcError::RemoteFileUnreadable {
            remote_file: RemoteFile::TokenStore,
            remote_file_path: "/var/lib/koshi/remote/tokens".to_string(),
            error_detail: "format 2 is not the 1 this build reads".to_string(),
        }
        .to_string(),
        "the remote access token store at /var/lib/koshi/remote/tokens is unreadable: \
         format 2 is not the 1 this build reads"
    );
    assert_eq!(
        IpcError::RemoteFileWrite {
            remote_file: RemoteFile::TokenStore,
            remote_file_path: "/var/lib/koshi/remote/tokens".to_string(),
            error_detail: "permission denied".to_string(),
        }
        .to_string(),
        "the remote access token store at /var/lib/koshi/remote/tokens could not be written: \
         permission denied"
    );
}

#[test]
fn a_remote_file_from_a_newer_koshi_names_both_formats_and_the_koshi_to_use() {
    assert_eq!(
        IpcError::RemoteFileFromNewerKoshi {
            remote_file: RemoteFile::SavedServers,
            remote_file_path: "/home/user/.local/share/koshi/remote/servers".to_string(),
            found_format: 4,
            readable_format: 3,
        }
        .render_sanitized_message(),
        "the saved servers file at /home/user/.local/share/koshi/remote/servers is from a newer \
         koshi: it is in format 4, and this koshi reads format 3; use the newer koshi"
    );
}

#[test]
fn a_certificate_mismatch_names_both_fingerprints_and_where_the_new_one_comes_from() {
    let ipc_error = IpcError::CertificateMismatch {
        server_address: "laptop.local:7654".to_string(),
        expected_certificate_fingerprint: "aa".repeat(32),
        presented_certificate_fingerprint: "bb".repeat(32),
        saved_server_label: None,
    };
    assert_eq!(
        ipc_error.to_string(),
        format!(
            "the certificate laptop.local:7654 presented is not the expected one: expected \
             sha256:{}, presented sha256:{}. the secret was not sent. if that machine's certificate changed on \
             purpose, `koshi share open` there prints the new fingerprint: give it with \
             --certificate-fingerprint, or with `koshi remote edit` for a saved server",
            "aa".repeat(32),
            "bb".repeat(32)
        )
    );
}

#[test]
fn a_certificate_mismatch_of_a_saved_server_names_the_edit_of_that_server() {
    let ipc_error = IpcError::CertificateMismatch {
        server_address: "laptop.local:7654".to_string(),
        expected_certificate_fingerprint: "aa".repeat(32),
        presented_certificate_fingerprint: "bb".repeat(32),
        saved_server_label: Some("work".to_string()),
    };
    assert_eq!(
        ipc_error.to_string(),
        format!(
            "the certificate laptop.local:7654 presented is not the expected one: expected \
             sha256:{}, presented sha256:{}. the secret was not sent. if that machine's certificate changed on \
             purpose, `koshi share open` there prints the new fingerprint: give it with `koshi \
             remote edit work`",
            "aa".repeat(32),
            "bb".repeat(32)
        )
    );
}

#[test]
fn only_the_text_a_message_ends_with_that_koshi_did_not_write_is_cut() {
    let reported_text = "x".repeat(600);
    let cut_reported_text = "x".repeat(MAX_REPORTED_TEXT_BYTE_COUNT);
    let free_text_errors = vec![
        IpcError::Transport {
            error_detail: reported_text.clone(),
        },
        IpcError::MalformedFrame {
            error_detail: reported_text.clone(),
        },
        IpcError::UntrustedSocket {
            socket_address: "/home/user/.koshi/router.sock".to_string(),
            trust_failure_reason: reported_text.clone(),
        },
        IpcError::EndpointFileUnreadable {
            endpoint_file_path: "/home/user/.koshi/session.json".to_string(),
            error_detail: reported_text.clone(),
        },
        IpcError::EndpointFileWrite {
            endpoint_file_path: "/home/user/.koshi/session.json".to_string(),
            error_detail: reported_text.clone(),
        },
        IpcError::ProgramFileUnreadable {
            program_file_path: "/home/user/.koshi/program.json".to_string(),
            error_detail: reported_text.clone(),
        },
        IpcError::ProgramFileWrite {
            program_file_path: "/home/user/.koshi/program.json".to_string(),
            error_detail: reported_text.clone(),
        },
        IpcError::RemoteFileUnreadable {
            remote_file: RemoteFile::SavedServers,
            remote_file_path: "/home/user/.koshi/remote/servers".to_string(),
            error_detail: reported_text.clone(),
        },
        IpcError::RemoteFileWrite {
            remote_file: RemoteFile::TokenStore,
            remote_file_path: "/home/user/.koshi/remote/tokens".to_string(),
            error_detail: reported_text.clone(),
        },
        IpcError::TlsHandshakeFailed {
            server_address: "desk.local:7654".to_string(),
            error_detail: reported_text.clone(),
        },
    ];

    for ipc_error in free_text_errors {
        let message = ipc_error.to_string();
        let koshi_words = message
            .strip_suffix(reported_text.as_str())
            .unwrap_or_else(|| panic!("{message:?} ends with the text koshi did not write"));
        assert_eq!(
            ipc_error.render_sanitized_message(),
            format!("{koshi_words}{cut_reported_text}")
        );
    }
}

#[test]
fn a_message_koshi_wrote_is_filtered_and_never_cut() {
    let longest_host_name = format!(
        "{}.{}.{}.{}",
        "a".repeat(63),
        "b".repeat(63),
        "c".repeat(63),
        "d".repeat(61)
    );
    assert_eq!(longest_host_name.len(), 253);
    let certificate_mismatch_error = IpcError::CertificateMismatch {
        server_address: format!("{longest_host_name}:7654"),
        expected_certificate_fingerprint: "aa".repeat(32),
        presented_certificate_fingerprint: "bb".repeat(32),
        saved_server_label: Some("work".to_string()),
    };
    let refused_error = IpcError::ConnectRefused {
        server_address: "desk\u{1b}[2J.local:7654".to_string(),
    };

    assert!(certificate_mismatch_error.to_string().len() > MAX_REPORTED_TEXT_BYTE_COUNT);
    assert_eq!(
        certificate_mismatch_error.render_sanitized_message(),
        certificate_mismatch_error.to_string()
    );
    assert_eq!(
        refused_error.render_sanitized_message(),
        "desk[2J.local:7654 refused the connection: nothing is listening on that port. if \
         remote access is not enabled on that machine, run `koshi share open` there to open \
         the port"
    );
}

/// The failure of the dial to `server_address` that `build_address_error`
/// gives for that address.
fn build_address_failure(
    server_address: &str,
    build_address_error: impl FnOnce(String) -> IpcError,
) -> ServerAddressFailure {
    ServerAddressFailure {
        server_address: server_address.to_string(),
        address_error: build_address_error(server_address.to_string()),
    }
}

#[test]
fn a_server_no_address_of_which_answered_names_each_address_with_its_reason() {
    let ipc_error = IpcError::NoServerAddressAnswered {
        server_label: Some("desk".to_string()),
        address_failures: vec![
            build_address_failure("192.0.2.20:7654", |server_address| {
                IpcError::ConnectTimedOut { server_address }
            }),
            build_address_failure("100.101.102.103:7654", |server_address| {
                IpcError::ConnectRefused { server_address }
            }),
        ],
    };
    assert_eq!(
        ipc_error.to_string(),
        "desk could not be reached: 192.0.2.20:7654 timed out; 100.101.102.103:7654 refused the \
         connection. check that the machine is up and that both machines share a network, a VPN \
         or Tailscale, or that one address is public. run `koshi share open` on that machine if \
         remote access is not enabled there"
    );
    assert_eq!(ipc_error.render_sanitized_message(), ipc_error.to_string());
}

#[test]
fn each_reason_an_address_gave_no_stream_reads_in_its_own_words() {
    let server_address = "desk.local:7654";
    for (build_address_error, expected_message) in [
        (
            (|server_address| IpcError::TlsHandshakeClosed { server_address })
                as fn(String) -> IpcError,
            "the server could not be reached: desk.local:7654 closed the connection during the TLS \
             handshake"
                .to_string(),
        ),
        (
            |server_address| IpcError::TlsKeyExchangeRefused { server_address },
            "the server could not be reached: desk.local:7654 refused koshi's TLS key exchange"
                .to_string(),
        ),
        (
            |server_address| IpcError::TlsHandshakeFailed {
                server_address,
                error_detail: "bad record".to_string(),
            },
            "the server could not be reached: desk.local:7654 failed: bad record".to_string(),
        ),
        (
            |server_address| IpcError::Transport {
                error_detail: format!("{server_address} could not be looked up: no such host"),
            },
            "the server could not be reached: desk.local:7654 could not be looked up: no such host. \
             check that the machine is up and that both machines share a network, a VPN or \
             Tailscale, or that one address is public"
                .to_string(),
        ),
        (
            |_| IpcError::Transport {
                error_detail: "no thread\u{1b}[2J started".to_string(),
            },
            "the server could not be reached: desk.local:7654 failed: no thread[2J started. check that \
             the machine is up and that both machines share a network, a VPN or Tailscale, or \
             that one address is public"
                .to_string(),
        ),
        (
            |server_address| IpcError::CertificateMismatch {
                server_address,
                expected_certificate_fingerprint: "aa".repeat(32),
                presented_certificate_fingerprint: "bb".repeat(32),
                saved_server_label: None,
            },
            format!(
                "the server could not be reached: desk.local:7654 presented another certificate, \
                 sha256:{}. an address with another certificate got no secret. if that machine's \
                 certificate changed on purpose, `koshi share open` there prints the new \
                 fingerprint: give it with --certificate-fingerprint, or with `koshi remote \
                 edit` for a saved server",
                "bb".repeat(32)
            ),
        ),
    ] {
        let ipc_error = IpcError::NoServerAddressAnswered {
            server_label: None,
            address_failures: vec![build_address_failure(server_address, build_address_error)],
        };
        assert_eq!(ipc_error.to_string(), expected_message);
    }
}
