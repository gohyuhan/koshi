//! Tests for the router's half of an invite: what reaches the store, each
//! refusal, the limit counted in router run time, what a Tailscale device
//! collects, and the connection a replaced grant admitted.
//!
//! A create, the start of a collect, a collect and a redeem read the clock that
//! the test gives, and drop each invite that ended 24 hours or longer before it. A
//! cancel reads no clock.

use std::sync::{mpsc, Arc};
use std::time::Duration;

use koshi_core::ids::SessionId;
use koshi_ipc::protocol::{ConnectionToken, IpcRequest, IpcRequestKind, IpcResponse, IpcResult};
use koshi_ipc::remote_invites::{InviteRecord, InviteRedemption};
use koshi_ipc::remote_tokens::{resolve_token_store_path, AdmittedGrant, GrantPeriod, TokenScope};
use koshi_test_support::fixtures::{build_accepted_hello_result, build_test_runtime_directory};
use tempfile::TempDir;

use super::super::tests::{
    advertise_listening_session, build_latest_clock_second, build_loopback_connection_pair,
    build_no_remote_state, open_test_remote_listener,
};
use super::super::{load_or_create_certificate, AdmittedRemoteConnection, RemoteConnectionRole};
use super::*;
use crate::router::remote_port::RemotePortState;

/// The token store of one test, and the remote state of the router that owns it.
struct InviteRouter {
    /// The runtime and data directory of the router.
    test_directory: TempDir,
    /// The remote state, with no connection admitted.
    remote_state: RemoteState,
    /// When the router started.
    started_at: Instant,
}

impl InviteRouter {
    /// A router that starts now, with no token store on disk.
    fn start() -> InviteRouter {
        let started_at = Instant::now();
        let mut remote_state = build_no_remote_state();
        remote_state.invite_run_clock = InviteRunClock::from_router_start(started_at);
        InviteRouter {
            test_directory: build_test_runtime_directory(),
            remote_state,
            started_at,
        }
    }

    /// Ask for an invite with no name for the whole machine that never expires.
    fn create_invite_at(
        &mut self,
        read_current_time: fn() -> SystemTime,
        now: Instant,
    ) -> RouterResult {
        create_invite(
            Some(&resolve_token_store_path(self.test_directory.path())),
            &mut self.remote_state.invite_run_clock,
            InviteRequest {
                invited_identity: None,
                scope: TokenScope::HostWide,
                grant_lifetime_duration: None,
                tailscale_node_id: None,
            },
            read_current_time,
            now,
        )
    }

    /// Make one invite at the router start, by the real clock, and give its
    /// secret.
    fn create_test_invite(&mut self) -> ConnectionToken {
        let started_at = self.started_at;
        match self.create_invite_at(SystemTime::now, started_at) {
            RouterResult::InviteCreated { invite_secret } => invite_secret,
            unexpected_router_result => {
                panic!("the invite was refused: {unexpected_router_result:?}")
            }
        }
    }

    /// Make one invite for the Tailscale device `nLaptop` at the router start, by
    /// the real clock, and give its secret.
    fn create_tailscale_invite(&mut self) -> ConnectionToken {
        let create_result = create_invite(
            Some(&resolve_token_store_path(self.test_directory.path())),
            &mut self.remote_state.invite_run_clock,
            InviteRequest {
                invited_identity: Some("laptop".to_string()),
                scope: TokenScope::HostWide,
                grant_lifetime_duration: None,
                tailscale_node_id: Some("nLaptop".to_string()),
            },
            SystemTime::now,
            self.started_at,
        );
        match create_result {
            RouterResult::InviteCreated { invite_secret } => invite_secret,
            unexpected_router_result => {
                panic!("the invite was refused: {unexpected_router_result:?}")
            }
        }
    }

    /// Open the remote port on a free port of `127.0.0.1`, and give it.
    fn open_port(&mut self) -> RemotePort {
        let (certificate_file, _) = load_or_create_certificate(self.test_directory.path())
            .expect("the certificate is made");
        let serving_listener = open_test_remote_listener(&certificate_file, &mpsc::channel().0);
        let remote_port = build_remote_port(&serving_listener);
        self.remote_state.remote_port_state = RemotePortState::Open(serving_listener);
        remote_port
    }

    /// Start a collect, and drop the permit it gives.
    fn start_collect_at(
        &self,
        read_current_time: fn() -> SystemTime,
        now: Instant,
    ) -> Result<(), CollectRefusal> {
        start_invite_collect(
            Some(&resolve_token_store_path(self.test_directory.path())),
            &self.remote_state,
            read_current_time,
            now,
        )
        .map(drop)
    }

    /// Collect the invite of the Tailscale device `tailscale_node_id`, which
    /// holds no secret of this machine.
    fn collect_invite_at(
        &mut self,
        tailscale_node_id: &str,
        read_current_time: fn() -> SystemTime,
        now: Instant,
    ) -> Result<(ConnectionToken, RemotePort), CollectRefusal> {
        collect_invite(
            Some(&resolve_token_store_path(self.test_directory.path())),
            &mut self.remote_state,
            tailscale_node_id,
            None,
            read_current_time,
            now,
        )
    }

    /// Use the invite of `redeem_request`.
    fn redeem_invite_at(
        &mut self,
        redeem_request: &InviteRedeemRequest,
        read_current_time: fn() -> SystemTime,
        now: Instant,
    ) -> Result<(), InviteRefusal> {
        redeem_invite(
            self.test_directory.path(),
            Some(&resolve_token_store_path(self.test_directory.path())),
            &mut self.remote_state,
            redeem_request,
            read_current_time,
            now,
        )
    }

    /// Cancel the invites that no device has used.
    fn cancel_test_invites(&self) -> RouterResult {
        cancel_invites(Some(&resolve_token_store_path(self.test_directory.path())))
    }

    /// The bytes of the store on disk.
    fn read_store_bytes(&self) -> Vec<u8> {
        std::fs::read(resolve_token_store_path(self.test_directory.path()))
            .expect("the store is on disk")
    }

    /// The store on disk.
    fn load_token_store(&self) -> TokenStore {
        TokenStore::load_token_store_from_path(&resolve_token_store_path(
            self.test_directory.path(),
        ))
        .expect("the store reads")
    }

    /// Register one connection that the grant holding `token_hash` admitted,
    /// numbered `remote_connection_id`.
    fn admit_connection(&mut self, token_hash: String, remote_connection_id: u64) {
        let (_caller_stream, served_stream) = build_loopback_connection_pair();
        self.remote_state
            .admitted_remote_connections
            .push(AdmittedRemoteConnection {
                token_hash,
                tcp_stream: served_stream,
                remote_connection_id,
                granted_identity: "laptop".to_string(),
                has_whole_machine_grant: true,
                grant_period: GrantPeriod {
                    issued_at: SystemTime::UNIX_EPOCH,
                    expires_at: None,
                },
                connection_role: RemoteConnectionRole::Admitted,
            });
    }

    /// The number of each admitted connection.
    fn list_admitted_connection_ids(&self) -> Vec<u64> {
        self.remote_state
            .admitted_remote_connections
            .iter()
            .map(|admitted_connection| admitted_connection.remote_connection_id)
            .collect()
    }
}

/// The use of the invite `invite_secret` by `laptop`, which made the lasting
/// secret `granted_secret_text` and held none before.
fn build_redeem_request(
    invite_secret: &ConnectionToken,
    granted_secret_text: &str,
) -> InviteRedeemRequest {
    InviteRedeemRequest {
        invite_secret: invite_secret.clone(),
        device_name: "laptop".to_string(),
        granted_token_hash: hash_secret_text(granted_secret_text),
        previous_token_hash: None,
    }
}

/// The hash of the secret `secret_text`.
fn hash_secret_text(secret_text: &str) -> String {
    hash_connection_token(&ConnectionToken::from_secret(secret_text))
}

/// One hour before the real time.
fn read_time_one_hour_back() -> SystemTime {
    SystemTime::now() - Duration::from_secs(3_600)
}

/// The clock two days behind, longer than a used or ended invite stays in the
/// store.
fn read_time_two_days_back() -> SystemTime {
    SystemTime::now() - Duration::from_secs(2 * 86_400)
}

/// One hour before 1970. The store cannot write a time before 1970.
fn read_unwritable_time() -> SystemTime {
    SystemTime::UNIX_EPOCH - Duration::from_secs(3_600)
}

#[test]
fn an_invite_reaches_the_store_as_a_hash_and_a_ten_minute_end() {
    let mut invite_router = InviteRouter::start();
    let earliest_creation_time = SystemTime::now();

    let invite_secret = invite_router.create_test_invite();

    let latest_creation_time = SystemTime::now();
    let token_store = invite_router.load_token_store();
    assert_eq!(token_store.token_records, Vec::new());
    assert_eq!(token_store.invite_records.len(), 1);
    let invite_record = &token_store.invite_records[0];
    assert_eq!(
        invite_record.secret_hash,
        hash_connection_token(&invite_secret)
    );
    assert_eq!(invite_record.redemption, None);
    assert!(invite_record.expires_at >= earliest_creation_time + Duration::from_secs(600));
    assert!(invite_record.expires_at <= latest_creation_time + Duration::from_secs(600));
    assert!(
        !String::from_utf8_lossy(&invite_router.read_store_bytes())
            .contains(invite_secret.expose_secret()),
        "the one-time secret never reaches the disk"
    );
}

#[test]
fn an_invite_that_cannot_be_made_is_refused_and_stores_nothing() {
    let mut invite_router = InviteRouter::start();
    let token_store_path = resolve_token_store_path(invite_router.test_directory.path());
    let started_at = invite_router.started_at;
    let mut create_invite_with =
        |token_store_path: Option<&Path>,
         grant_lifetime_duration: Option<Duration>,
         read_current_time: fn() -> SystemTime| {
            create_invite(
                token_store_path,
                &mut invite_router.remote_state.invite_run_clock,
                InviteRequest {
                    invited_identity: None,
                    scope: TokenScope::HostWide,
                    grant_lifetime_duration,
                    tailscale_node_id: None,
                },
                read_current_time,
                started_at,
            )
        };

    assert_eq!(
        create_invite_with(None, None, SystemTime::now),
        build_refused_result(
            "this machine has no data directory, so no remote access token can be stored"
                .to_string()
        )
    );
    assert_eq!(
        create_invite_with(
            Some(&token_store_path),
            Some(MAX_TOKEN_LIFETIME_DURATION + Duration::from_secs(1)),
            SystemTime::now,
        ),
        build_refused_result(
            "access lasts at most 36500d; use never for access that does not end".to_string()
        )
    );
    let clock_limit_refusal = build_refused_result(
        "the expiry is further ahead than this machine's clock can represent".to_string(),
    );
    assert_eq!(
        create_invite_with(Some(&token_store_path), None, build_latest_clock_second),
        clock_limit_refusal,
        "the end of the invite is past the clock"
    );
    assert_eq!(
        create_invite_with(
            Some(&token_store_path),
            Some(Duration::from_secs(3_600)),
            || build_latest_clock_second() - Duration::from_secs(1_200),
        ),
        clock_limit_refusal,
        "the end of the grant is past the clock"
    );
    let unwritable_result = create_invite_with(Some(&token_store_path), None, read_unwritable_time);
    let RouterResult::Error(write_refusal) = unwritable_result else {
        panic!("an unwritable store gives no secret, got {unwritable_result:?}");
    };
    assert_eq!(
        write_refusal.message,
        format!(
            "the remote access token store at {} could not be written: SystemTime must be later \
             than UNIX_EPOCH",
            token_store_path.display()
        )
    );
    assert!(!token_store_path.exists());
}

#[test]
fn a_grant_can_last_36500_days_from_the_use_of_the_invite() {
    let mut invite_router = InviteRouter::start();
    let started_at = invite_router.started_at;
    let create_result = create_invite(
        Some(&resolve_token_store_path(
            invite_router.test_directory.path(),
        )),
        &mut invite_router.remote_state.invite_run_clock,
        InviteRequest {
            invited_identity: None,
            scope: TokenScope::HostWide,
            grant_lifetime_duration: Some(MAX_TOKEN_LIFETIME_DURATION),
            tailscale_node_id: None,
        },
        SystemTime::now,
        started_at,
    );
    let RouterResult::InviteCreated { invite_secret } = create_result else {
        panic!("the invite was refused: {create_result:?}")
    };

    assert_eq!(
        invite_router.redeem_invite_at(
            &build_redeem_request(&invite_secret, "granted-secret"),
            SystemTime::now,
            started_at,
        ),
        Ok(())
    );
    let token_store = invite_router.load_token_store();
    let [token_record] = token_store.token_records.as_slice() else {
        panic!("the store holds one grant: {token_store:?}")
    };
    assert_eq!(
        token_record.expires_at,
        Some(token_record.issued_at + MAX_TOKEN_LIFETIME_DURATION)
    );
}

#[test]
fn a_seventeenth_waiting_invite_is_refused_until_a_cancel() {
    let mut invite_router = InviteRouter::start();
    let started_at = invite_router.started_at;
    for _ in 0..16 {
        invite_router.create_test_invite();
    }
    let full_store_bytes = invite_router.read_store_bytes();

    assert_eq!(
        invite_router.create_invite_at(SystemTime::now, started_at),
        build_refused_result(
            "16 invites wait for a device, and that is the most at once; run `koshi invite \
             --cancel` to end them all"
                .to_string()
        )
    );
    assert_eq!(invite_router.read_store_bytes(), full_store_bytes);

    assert_eq!(
        invite_router.cancel_test_invites(),
        RouterResult::InvitesCancelled {
            cancelled_invite_count: 16
        }
    );
    assert_eq!(
        invite_router.cancel_test_invites(),
        RouterResult::InvitesCancelled {
            cancelled_invite_count: 0
        }
    );
    invite_router.create_test_invite();
}

#[test]
fn a_cancelled_code_is_unknown() {
    let mut invite_router = InviteRouter::start();
    let started_at = invite_router.started_at;
    let invite_secret = invite_router.create_test_invite();
    invite_router.cancel_test_invites();

    assert_eq!(
        invite_router.redeem_invite_at(
            &build_redeem_request(&invite_secret, "laptop-secret"),
            SystemTime::now,
            started_at,
        ),
        Err(InviteRefusal::UnknownCode)
    );
    assert_eq!(invite_router.load_token_store().token_records, Vec::new());
}

#[test]
fn a_clock_that_moved_back_does_not_keep_an_invite_past_ten_minutes_of_run_time() {
    let mut invite_router = InviteRouter::start();
    let started_at = invite_router.started_at;
    let late_secret = invite_router.create_test_invite();
    let early_secret = invite_router.create_test_invite();

    assert_eq!(
        invite_router.redeem_invite_at(
            &build_redeem_request(&early_secret, "early-secret"),
            read_time_one_hour_back,
            started_at + Duration::from_secs(599),
        ),
        Ok(())
    );
    assert_eq!(
        invite_router.redeem_invite_at(
            &build_redeem_request(&late_secret, "late-secret"),
            read_time_one_hour_back,
            started_at + Duration::from_secs(600),
        ),
        Err(InviteRefusal::CodeEnded)
    );
    assert_eq!(
        invite_router.cancel_test_invites(),
        RouterResult::InvitesCancelled {
            cancelled_invite_count: 1
        },
        "the cancel removes the ended invite and keeps the used one"
    );
}

#[test]
fn a_code_cancelled_while_the_clock_was_ahead_stays_cancelled_when_the_clock_is_corrected() {
    let read_corrected_times: [fn() -> SystemTime; 2] =
        [read_time_one_hour_back, read_time_two_days_back];
    for read_corrected_time in read_corrected_times {
        let mut invite_router = InviteRouter::start();
        let started_at = invite_router.started_at;
        let RouterResult::InviteCreated { invite_secret } =
            invite_router.create_invite_at(read_corrected_time, started_at)
        else {
            panic!("the invite was refused");
        };

        assert_eq!(
            invite_router.cancel_test_invites(),
            RouterResult::InvitesCancelled {
                cancelled_invite_count: 1
            }
        );
        assert_eq!(invite_router.load_token_store(), TokenStore::new());
        assert_eq!(
            invite_router.redeem_invite_at(
                &build_redeem_request(&invite_secret, "laptop-secret"),
                read_corrected_time,
                started_at + Duration::from_secs(120),
            ),
            Err(InviteRefusal::UnknownCode)
        );
        assert_eq!(invite_router.load_token_store(), TokenStore::new());
    }
}

#[test]
fn an_invite_ended_by_run_time_frees_its_place() {
    let mut invite_router = InviteRouter::start();
    let started_at = invite_router.started_at;
    for _ in 0..16 {
        invite_router.create_test_invite();
    }

    let create_result = invite_router.create_invite_at(
        read_time_one_hour_back,
        started_at + Duration::from_secs(600),
    );

    let RouterResult::InviteCreated { invite_secret } = create_result else {
        panic!("the ended invites free their places, got {create_result:?}");
    };
    assert_eq!(
        invite_router.redeem_invite_at(
            &build_redeem_request(&invite_secret, "laptop-secret"),
            read_time_one_hour_back,
            started_at + Duration::from_secs(1_199),
        ),
        Ok(()),
        "the new invite counts from its own creation"
    );
}

#[test]
fn an_invite_of_a_router_that_restarted_still_works_and_counts_from_the_new_start() {
    let mut invite_router = InviteRouter::start();
    let first_secret = invite_router.create_test_invite();
    let second_secret = invite_router.create_test_invite();
    let restarted_at = invite_router.started_at + Duration::from_secs(300);
    invite_router.remote_state.invite_run_clock = InviteRunClock::from_router_start(restarted_at);

    assert_eq!(
        invite_router.redeem_invite_at(
            &build_redeem_request(&first_secret, "laptop-secret"),
            SystemTime::now,
            restarted_at + Duration::from_secs(599),
        ),
        Ok(())
    );
    assert_eq!(
        invite_router.redeem_invite_at(
            &build_redeem_request(&second_secret, "phone-secret"),
            SystemTime::now,
            restarted_at + Duration::from_secs(600),
        ),
        Err(InviteRefusal::CodeEnded)
    );
}

#[test]
fn a_used_invite_admits_the_secret_of_its_device_and_a_repeat_writes_nothing() {
    let mut invite_router = InviteRouter::start();
    let started_at = invite_router.started_at;
    let invite_secret = invite_router.create_test_invite();
    let redeem_request = build_redeem_request(&invite_secret, "laptop-secret");

    assert_eq!(
        invite_router.redeem_invite_at(&redeem_request, SystemTime::now, started_at),
        Ok(())
    );
    let store_bytes_after_first_use = invite_router.read_store_bytes();
    let issued_at = invite_router.load_token_store().token_records[0].issued_at;
    assert_eq!(
        invite_router.redeem_invite_at(&redeem_request, SystemTime::now, started_at),
        Ok(())
    );
    assert_eq!(
        invite_router.redeem_invite_at(
            &build_redeem_request(&invite_secret, "phone-secret"),
            SystemTime::now,
            started_at,
        ),
        Err(InviteRefusal::UsedByOtherDevice {
            device_name: "laptop".to_string()
        })
    );

    assert_eq!(
        invite_router.read_store_bytes(),
        store_bytes_after_first_use
    );
    assert_eq!(
        invite_router.load_token_store().find_token_grant(
            &ConnectionToken::from_secret("laptop-secret"),
            SystemTime::now()
        ),
        Some(AdmittedGrant {
            token_scope: TokenScope::HostWide,
            granted_identity: "laptop".to_string(),
            grant_period: GrantPeriod {
                issued_at,
                expires_at: None,
            },
        })
    );
}

#[test]
fn a_cancelled_code_from_a_device_with_a_standing_grant_is_accepted_and_writes_nothing() {
    let mut invite_router = InviteRouter::start();
    let started_at = invite_router.started_at;
    let used_secret = invite_router.create_test_invite();
    invite_router
        .redeem_invite_at(
            &build_redeem_request(&used_secret, "laptop-secret"),
            SystemTime::now,
            started_at,
        )
        .expect("the invite waits");
    let cancelled_secret = invite_router.create_test_invite();
    invite_router.cancel_test_invites();
    invite_router.admit_connection(hash_secret_text("laptop-secret"), 1);
    let store_bytes_before = invite_router.read_store_bytes();

    assert_eq!(
        invite_router.redeem_invite_at(
            &build_redeem_request(&cancelled_secret, "laptop-secret"),
            SystemTime::now,
            started_at,
        ),
        Ok(())
    );

    assert_eq!(invite_router.read_store_bytes(), store_bytes_before);
    assert_eq!(invite_router.list_admitted_connection_ids(), [1]);
}

#[test]
fn a_new_grant_ends_only_the_connection_of_the_grant_it_replaces() {
    let mut invite_router = InviteRouter::start();
    let started_at = invite_router.started_at;
    let first_invite_secret = invite_router.create_test_invite();
    let second_invite_secret = invite_router.create_test_invite();
    invite_router
        .redeem_invite_at(
            &build_redeem_request(&first_invite_secret, "first-secret"),
            SystemTime::now,
            started_at,
        )
        .expect("the first invite waits");
    invite_router.admit_connection(hash_secret_text("first-secret"), 7);
    invite_router.admit_connection(hash_secret_text("secret of another device"), 8);
    let second_redeem_request = InviteRedeemRequest {
        previous_token_hash: Some(hash_secret_text("first-secret")),
        ..build_redeem_request(&second_invite_secret, "second-secret")
    };

    assert_eq!(
        invite_router.redeem_invite_at(&second_redeem_request, read_unwritable_time, started_at),
        Err(InviteRefusal::JoinNotSaved)
    );
    assert_eq!(
        invite_router.list_admitted_connection_ids(),
        [7, 8],
        "a store that was not written ends no connection"
    );

    assert_eq!(
        invite_router.redeem_invite_at(&second_redeem_request, SystemTime::now, started_at),
        Ok(()),
        "the invite still waits after the failed write"
    );
    assert_eq!(invite_router.list_admitted_connection_ids(), [8]);
    let token_records = invite_router.load_token_store().token_records;
    assert_eq!(token_records.len(), 1);
    assert_eq!(
        token_records[0].token_hash,
        hash_secret_text("second-secret")
    );
}

#[test]
fn a_new_grant_tells_every_session_the_hash_of_the_grant_it_replaced() {
    let mut invite_router = InviteRouter::start();
    let started_at = invite_router.started_at;
    let first_invite_secret = invite_router.create_test_invite();
    let second_invite_secret = invite_router.create_test_invite();
    invite_router
        .redeem_invite_at(
            &build_redeem_request(&first_invite_secret, "first-secret"),
            SystemTime::now,
            started_at,
        )
        .expect("the first invite waits");
    let session_listener =
        advertise_listening_session(invite_router.test_directory.path(), SessionId::new());
    let (told_request_sender, told_request_receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut router_connection = session_listener.accept().expect("the router connects");
        for answer_result in [build_accepted_hello_result(), IpcResult::RemoteGrantsEnded] {
            let ipc_request: IpcRequest = router_connection.recv().expect("the router asks");
            router_connection
                .send(&IpcResponse {
                    request_id: Some(ipc_request.request_id),
                    answer_result,
                })
                .expect("the session answers");
            let _ = told_request_sender.send(ipc_request.request_kind);
        }
    });

    invite_router
        .redeem_invite_at(
            &InviteRedeemRequest {
                previous_token_hash: Some(hash_secret_text("first-secret")),
                ..build_redeem_request(&second_invite_secret, "second-secret")
            },
            SystemTime::now,
            started_at,
        )
        .expect("the second invite waits");

    let hello_request_kind = told_request_receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("the router opens with a Hello");
    assert!(
        matches!(hello_request_kind, IpcRequestKind::Hello { .. }),
        "{hello_request_kind:?}"
    );
    assert_eq!(
        told_request_receiver
            .recv_timeout(Duration::from_secs(10))
            .expect("the session is told"),
        IpcRequestKind::EndRemoteGrants {
            grant_token_hashes: vec![hash_secret_text("first-secret")],
        }
    );
}

#[test]
fn a_write_drops_an_invite_that_ended_a_day_ago_and_keeps_one_that_ended_an_hour_ago() {
    let mut invite_router = InviteRouter::start();
    let build_ended_record =
        |secret_hash_character: &str, ended_ago_duration: Duration| InviteRecord {
            secret_hash: secret_hash_character.repeat(64),
            invited_identity: None,
            scope: TokenScope::HostWide,
            grant_lifetime_duration: None,
            tailscale_node_id: None,
            expires_at: SystemTime::now() - ended_ago_duration,
            redemption: None,
        };
    let mut token_store = TokenStore::new();
    token_store.invite_records = vec![
        build_ended_record("a", Duration::from_secs(24 * 3_600)),
        build_ended_record("b", Duration::from_secs(3_600)),
    ];
    token_store
        .write_token_store_to_path(&resolve_token_store_path(
            invite_router.test_directory.path(),
        ))
        .expect("the store is written");

    let invite_secret = invite_router.create_test_invite();

    let stored_secret_hashes: Vec<String> = invite_router
        .load_token_store()
        .invite_records
        .into_iter()
        .map(|invite_record| invite_record.secret_hash)
        .collect();
    assert_eq!(
        stored_secret_hashes,
        ["b".repeat(64), hash_connection_token(&invite_secret)]
    );
}

#[test]
fn a_store_that_cannot_be_read_gives_no_grant_and_stays() {
    let mut invite_router = InviteRouter::start();
    let started_at = invite_router.started_at;
    let invite_secret = invite_router.create_test_invite();
    let token_store_path = resolve_token_store_path(invite_router.test_directory.path());
    std::fs::write(&token_store_path, b"damaged").expect("damage the store");

    assert_eq!(
        invite_router.redeem_invite_at(
            &build_redeem_request(&invite_secret, "laptop-secret"),
            SystemTime::now,
            started_at,
        ),
        Err(InviteRefusal::JoinNotSaved)
    );
    assert_eq!(invite_router.read_store_bytes(), b"damaged");
}

#[test]
fn the_run_clock_forgets_an_invite_the_store_no_longer_holds() {
    let mut invite_router = InviteRouter::start();
    let started_at = invite_router.started_at;
    invite_router.create_test_invite();
    invite_router.cancel_test_invites();

    let invite_secret = invite_router.create_test_invite();

    assert_eq!(
        invite_router
            .remote_state
            .invite_run_clock
            .created_at_by_secret_hash,
        HashMap::from([(hash_connection_token(&invite_secret), started_at)])
    );
}

#[test]
fn a_collected_invite_gives_the_open_port_and_a_secret_that_works_once() {
    let mut invite_router = InviteRouter::start();
    let started_at = invite_router.started_at;
    let created_secret = invite_router.create_tailscale_invite();
    let open_port = invite_router.open_port();

    let (collected_secret, collected_port) = invite_router
        .collect_invite_at("nLaptop", SystemTime::now, started_at)
        .expect("the invite waits");

    assert_eq!(collected_port, open_port);
    assert_eq!(
        invite_router.redeem_invite_at(
            &build_redeem_request(&created_secret, "laptop-secret"),
            SystemTime::now,
            started_at,
        ),
        Err(InviteRefusal::UnknownCode)
    );
    assert_eq!(
        invite_router.redeem_invite_at(
            &build_redeem_request(&collected_secret, "laptop-secret"),
            SystemTime::now,
            started_at,
        ),
        Ok(())
    );
    assert_eq!(
        invite_router.collect_invite_at("nLaptop", SystemTime::now, started_at),
        Err(CollectRefusal::InviteUsed)
    );
}

#[test]
fn a_collect_does_not_restart_the_ten_minutes_of_run_time() {
    let mut invite_router = InviteRouter::start();
    // The entry of this invite is `started_at`, and the clock counts an invite
    // with no entry from ten minutes before it.
    let started_at = invite_router.started_at + INVITE_LIFETIME_DURATION;
    invite_router.started_at = started_at;
    invite_router.create_tailscale_invite();
    invite_router.open_port();

    let (collected_secret, _) = invite_router
        .collect_invite_at(
            "nLaptop",
            read_time_one_hour_back,
            started_at + Duration::from_secs(300),
        )
        .expect("the invite waits");
    assert_eq!(
        invite_router
            .remote_state
            .invite_run_clock
            .created_at_by_secret_hash,
        HashMap::from([(hash_connection_token(&collected_secret), started_at)])
    );
    invite_router
        .collect_invite_at(
            "nLaptop",
            read_time_one_hour_back,
            started_at + Duration::from_secs(599),
        )
        .expect("the invite waits for one more second");

    assert_eq!(
        invite_router.collect_invite_at(
            "nLaptop",
            read_time_one_hour_back,
            started_at + Duration::from_secs(600),
        ),
        Err(CollectRefusal::NoInvite)
    );
}

#[test]
fn an_invite_collected_after_a_router_restart_counts_from_the_new_start() {
    let mut invite_router = InviteRouter::start();
    invite_router.create_tailscale_invite();
    invite_router.open_port();
    let restarted_at = invite_router.started_at + Duration::from_secs(300);
    invite_router.remote_state.invite_run_clock = InviteRunClock::from_router_start(restarted_at);

    let (collected_secret, _) = invite_router
        .collect_invite_at("nLaptop", SystemTime::now, restarted_at)
        .expect("the invite waits");

    assert_eq!(
        invite_router.redeem_invite_at(
            &build_redeem_request(&collected_secret, "laptop-secret"),
            SystemTime::now,
            restarted_at + Duration::from_secs(600),
        ),
        Err(InviteRefusal::CodeEnded)
    );
}

#[test]
fn a_collect_that_fails_keeps_the_secret_the_invite_had() {
    let mut invite_router = InviteRouter::start();
    let started_at = invite_router.started_at;
    let created_secret = invite_router.create_tailscale_invite();
    let store_bytes = invite_router.read_store_bytes();

    assert_eq!(
        invite_router.collect_invite_at("nLaptop", SystemTime::now, started_at),
        Err(CollectRefusal::CodeNotMade),
        "no port is open"
    );
    invite_router.open_port();
    assert_eq!(
        invite_router.collect_invite_at("nPhone", SystemTime::now, started_at),
        Err(CollectRefusal::NoInvite)
    );
    assert_eq!(invite_router.read_store_bytes(), store_bytes);
    assert_eq!(
        invite_router
            .remote_state
            .invite_run_clock
            .created_at_by_secret_hash,
        HashMap::from([(hash_connection_token(&created_secret), started_at)])
    );
}

#[test]
fn a_store_that_cannot_be_read_gives_a_tailscale_device_no_code_and_stays() {
    let mut invite_router = InviteRouter::start();
    let started_at = invite_router.started_at;
    invite_router.create_tailscale_invite();
    invite_router.open_port();
    let token_store_path = resolve_token_store_path(invite_router.test_directory.path());
    std::fs::write(&token_store_path, b"damaged").expect("damage the store");

    assert_eq!(
        invite_router.collect_invite_at("nLaptop", SystemTime::now, started_at),
        Err(CollectRefusal::CodeNotMade)
    );
    assert_eq!(
        invite_router.start_collect_at(SystemTime::now, started_at),
        Err(CollectRefusal::CodeNotMade)
    );
    assert_eq!(
        start_invite_collect(
            None,
            &invite_router.remote_state,
            SystemTime::now,
            started_at
        )
        .map(drop),
        Err(CollectRefusal::CodeNotMade),
        "a machine with no data directory"
    );
    assert_eq!(invite_router.read_store_bytes(), b"damaged");
}

#[test]
fn only_an_invite_for_a_tailscale_device_starts_a_collect() {
    let mut invite_router = InviteRouter::start();
    let started_at = invite_router.started_at;

    assert_eq!(
        invite_router.start_collect_at(SystemTime::now, started_at),
        Err(CollectRefusal::NoInvite),
        "a store that does not exist"
    );
    invite_router.create_test_invite();
    assert_eq!(
        invite_router.start_collect_at(SystemTime::now, started_at),
        Err(CollectRefusal::NoInvite)
    );
    invite_router.create_tailscale_invite();
    assert_eq!(
        invite_router.start_collect_at(SystemTime::now, started_at),
        Ok(())
    );
}

#[test]
fn an_invite_used_a_day_ago_starts_no_collect_and_one_used_an_hour_ago_does() {
    let invite_router = InviteRouter::start();
    let token_store_path = resolve_token_store_path(invite_router.test_directory.path());

    for (used_ago_duration, collect_start) in [
        (Duration::from_secs(3_600), Ok(())),
        (
            Duration::from_secs(24 * 3_600),
            Err(CollectRefusal::NoInvite),
        ),
    ] {
        let redeemed_at = SystemTime::now() - used_ago_duration;
        let mut token_store = TokenStore::new();
        token_store.invite_records = vec![InviteRecord {
            secret_hash: "a".repeat(64),
            invited_identity: None,
            scope: TokenScope::HostWide,
            grant_lifetime_duration: None,
            tailscale_node_id: Some("nLaptop".to_string()),
            expires_at: redeemed_at + Duration::from_secs(60),
            redemption: Some(InviteRedemption {
                device_name: "laptop".to_string(),
                token_hash: "b".repeat(64),
                redeemed_at,
            }),
        }];
        token_store
            .write_token_store_to_path(&token_store_path)
            .expect("the store is written");

        assert_eq!(
            invite_router.start_collect_at(SystemTime::now, invite_router.started_at),
            collect_start,
            "used {used_ago_duration:?} ago"
        );
    }
}

#[test]
fn an_invite_past_ten_minutes_of_run_time_starts_no_collect_when_the_clock_is_set_back() {
    let mut invite_router = InviteRouter::start();
    let started_at = invite_router.started_at;
    invite_router.create_tailscale_invite();

    assert_eq!(
        invite_router.start_collect_at(
            read_time_one_hour_back,
            started_at + Duration::from_secs(599)
        ),
        Ok(())
    );
    assert_eq!(
        invite_router.start_collect_at(
            read_time_one_hour_back,
            started_at + Duration::from_secs(600)
        ),
        Err(CollectRefusal::NoInvite)
    );
}

#[test]
fn a_started_collect_holds_up_a_restart_and_a_due_restart_starts_none() {
    let mut invite_router = InviteRouter::start();
    let started_at = invite_router.started_at;
    invite_router.create_tailscale_invite();
    let write_context = Arc::clone(&invite_router.remote_state.file_service_write_context);
    let token_store_path = resolve_token_store_path(invite_router.test_directory.path());

    let restart_hold = start_invite_collect(
        Some(&token_store_path),
        &invite_router.remote_state,
        SystemTime::now,
        started_at,
    )
    .expect("the invite waits");
    assert!(write_context.commit_gate.has_running_commit());
    drop(restart_hold);
    assert!(!write_context.commit_gate.has_running_commit());

    write_context.commit_gate.close_to_new_commits();
    assert_eq!(
        invite_router.start_collect_at(SystemTime::now, started_at),
        Err(CollectRefusal::CodeNotMade)
    );
}
