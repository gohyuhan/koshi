//! Tests for which carrier failures a retry can pass, and for how long the
//! credential slot keeps a watcher waiting on a grant secret and on a ticket.

use std::sync::mpsc;

use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_wire::{
    CONNECTION_LIMIT_MESSAGE, CONNECTION_NOT_SERVED_MESSAGE, REMOTE_REFUSED,
};

use super::*;

/// The pause the ticket tests give a wait.
const TEST_RETRY_DELAY_DURATION: Duration = Duration::from_millis(20);

/// How long a test watches a wait that must not end.
const QUIET_DURATION: Duration = Duration::from_millis(300);

/// The longest a test waits for a wait that must end.
const MAX_WAIT_DURATION: Duration = Duration::from_secs(30);

/// Run `wait_for_credential` on its own thread, and hand back the receiver of
/// the generation it gives, `None` for a stopped slot.
fn spawn_credential_wait(
    credential_slot: &Arc<CredentialSlot>,
    after_generation: u64,
    ticket_retry_delay: Option<Duration>,
) -> mpsc::Receiver<Option<u64>> {
    let (generation_sender, generation_receiver) = mpsc::channel();
    let credential_slot = Arc::clone(credential_slot);
    std::thread::spawn(move || {
        let waited_credential =
            credential_slot.wait_for_credential(after_generation, ticket_retry_delay);
        let _ = generation_sender.send(waited_credential.map(|(_, generation)| generation));
    });
    generation_receiver
}

/// A slot that holds one ticket, and the generation of that ticket.
fn build_ticket_slot() -> (Arc<CredentialSlot>, u64) {
    let credential_slot = Arc::new(CredentialSlot::new());
    let generation = credential_slot.set_credential(ForwardCredential::TransferTicket(
        ConnectionToken::generate(),
    ));
    (credential_slot, generation)
}

#[test]
fn only_a_failure_that_the_same_dial_can_pass_is_retryable() {
    for (carrier_error, is_retryable) in [
        (
            CarrierForwardError::Dial(ForwardDialError::Transport(
                koshi_ipc::error::IpcError::Disconnected,
            )),
            true,
        ),
        (CarrierForwardError::LinkDropped, true),
        (
            CarrierForwardError::Dial(ForwardDialError::ConnectionClosed),
            true,
        ),
        (
            CarrierForwardError::Start(StartForwardError::LinkDropped),
            true,
        ),
        (
            CarrierForwardError::Refused(CONNECTION_LIMIT_MESSAGE.to_string()),
            true,
        ),
        (
            CarrierForwardError::Refused(CONNECTION_NOT_SERVED_MESSAGE.to_string()),
            true,
        ),
        (
            CarrierForwardError::Refused(REMOTE_REFUSED.to_string()),
            false,
        ),
        (
            CarrierForwardError::NotAdmitted(CliError::OutdatedServer {
                detail: "update koshi on desk:7654".to_string(),
            }),
            false,
        ),
        (
            CarrierForwardError::Dial(ForwardDialError::UnexpectedFrame),
            false,
        ),
        (
            CarrierForwardError::Start(StartForwardError::EndedAtStart),
            false,
        ),
    ] {
        assert_eq!(
            carrier_error.is_retryable(),
            is_retryable,
            "{carrier_error:?}"
        );
    }
}

#[test]
fn a_standing_ticket_is_given_again_after_its_pause() {
    let (credential_slot, generation) = build_ticket_slot();

    let generation_receiver = spawn_credential_wait(
        &credential_slot,
        generation,
        Some(TEST_RETRY_DELAY_DURATION),
    );

    assert_eq!(
        generation_receiver.recv_timeout(MAX_WAIT_DURATION),
        Ok(Some(generation))
    );
}

#[test]
fn a_ticket_with_no_pause_waits_for_a_new_one() {
    let (credential_slot, generation) = build_ticket_slot();

    let generation_receiver = spawn_credential_wait(&credential_slot, generation, None);

    assert_eq!(
        generation_receiver.recv_timeout(QUIET_DURATION),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    let new_generation = credential_slot.set_credential(ForwardCredential::TransferTicket(
        ConnectionToken::generate(),
    ));
    assert_eq!(
        generation_receiver.recv_timeout(MAX_WAIT_DURATION),
        Ok(Some(new_generation))
    );
}

#[test]
fn a_ticket_is_not_given_again_while_its_attach_link_is_down() {
    let (credential_slot, generation) = build_ticket_slot();
    credential_slot.set_attach_link_up(false);

    let generation_receiver = spawn_credential_wait(
        &credential_slot,
        generation,
        Some(TEST_RETRY_DELAY_DURATION),
    );

    assert_eq!(
        generation_receiver.recv_timeout(QUIET_DURATION),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    credential_slot.set_attach_link_up(true);
    assert_eq!(
        generation_receiver.recv_timeout(MAX_WAIT_DURATION),
        Ok(Some(generation))
    );
}

#[test]
fn a_grant_secret_is_given_again_with_no_attach_link_and_no_ticket_pause() {
    let credential_slot = Arc::new(CredentialSlot::new());
    let generation =
        credential_slot.set_credential(ForwardCredential::GrantSecret(ConnectionToken::generate()));
    credential_slot.set_attach_link_up(false);

    let generation_receiver = spawn_credential_wait(&credential_slot, generation, None);

    assert_eq!(
        generation_receiver.recv_timeout(MAX_WAIT_DURATION),
        Ok(Some(generation))
    );
}

#[test]
fn a_carrier_that_holds_no_forward_reports_it_when_the_empty_reporter_is_installed() {
    let data_directory = tempfile::tempdir().expect("a test folder");
    let forward_carrier = AttachedForwardCarrier::new(
        SavedServerHandle::from_store_directory(
            data_directory.path().to_path_buf(),
            koshi_ipc::remote_servers::ServerAddresses::from_single_address(
                "127.0.0.1:9".to_string(),
            ),
            None,
        ),
        String::new(),
        data_directory.path().join("forward-ports"),
    );
    let (empty_sender, empty_receiver) = mpsc::channel();
    forward_carrier.set_empty_reporter(Arc::new(move || {
        let _ = empty_sender.send(());
    }));
    assert_eq!(empty_receiver.try_recv(), Ok(()));
    assert_eq!(empty_receiver.try_recv(), Err(mpsc::TryRecvError::Empty));
    assert!(forward_carrier.take_lasting_refusal().is_none());
}
