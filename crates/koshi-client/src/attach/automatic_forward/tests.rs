//! Tests for the automatic forward book: which ports each reconcile
//! closes, which ports its start walk hands out, which ports it leaves
//! out, and the exact notices.

use super::*;

/// The pane whose short label is `pane …a1b2`.
fn build_test_pane_id() -> PaneId {
    PaneId::from_uuid(uuid::Uuid::from_u128(0xa1b2))
}

/// One desired port of `build_test_pane_id`'s `vite`, dialed on
/// `127.0.0.1`.
fn build_desired_port(port: u16) -> PaneListeningPort {
    PaneListeningPort {
        pane_id: build_test_pane_id(),
        port,
        connect_host: "127.0.0.1".to_string(),
        program_name: "vite".to_string(),
    }
}

/// A book for the server `desk` whose desired set is `desired_ports`.
fn build_book(desired_ports: Vec<PaneListeningPort>) -> AutomaticForwardBook {
    let mut automatic_forward_book = AutomaticForwardBook::new("desk".to_string());
    automatic_forward_book.set_desired_ports(desired_ports);
    automatic_forward_book
}

/// The notice of `build_desired_port(5173)` refused as taken.
fn build_taken_notice() -> ForwardNotice {
    ForwardNotice {
        severity: NotificationSeverity::Warning,
        text: "localhost:5173 is in use on this machine, so desk's 5173 (pane …a1b2, vite) is \
               not forwarded; koshi forward -L 5174:5173"
            .to_string(),
    }
}

/// The cap notice of the server `desk`.
fn build_cap_notice() -> ForwardNotice {
    ForwardNotice {
        severity: NotificationSeverity::Warning,
        text: "desk listens on more ports than koshi forwards by itself (64); \
               koshi forward -L <port>"
            .to_string(),
    }
}

/// The closing ports and the started ports of one reconcile, as
/// [`plan_and_take_starts`] returns them.
fn build_plan(
    closing_ports: Vec<u16>,
    starting_ports: Vec<PaneListeningPort>,
) -> (Vec<u16>, Vec<PaneListeningPort>) {
    (closing_ports, starting_ports)
}

/// Plan one reconcile of `automatic_forward_book` over `held_listen_ends`
/// for `trigger`, then take every start the walk hands out with no
/// outcome noted. Returns the closing ports and the started ports.
fn plan_and_take_starts(
    automatic_forward_book: &mut AutomaticForwardBook,
    held_listen_ends: &[ForwardListenEnd],
    trigger: AutomaticForwardTrigger,
) -> (Vec<u16>, Vec<PaneListeningPort>) {
    let closing_ports = automatic_forward_book.plan_reconcile(held_listen_ends, trigger);
    let mut starting_ports = Vec::new();
    while let AutomaticStartStep::Start(starting_port) = automatic_forward_book.take_next_start() {
        starting_ports.push(starting_port);
    }
    (closing_ports, starting_ports)
}

/// Take the next start of `automatic_forward_book`'s walk.
///
/// # Panics
/// When the walk finished.
fn take_start(automatic_forward_book: &mut AutomaticForwardBook) -> PaneListeningPort {
    match automatic_forward_book.take_next_start() {
        AutomaticStartStep::Start(starting_port) => starting_port,
        finished_step => panic!("the walk hands out a start, not {finished_step:?}"),
    }
}

#[test]
fn a_new_desired_port_starts() {
    let mut automatic_forward_book = build_book(vec![build_desired_port(5173)]);
    assert_eq!(
        plan_and_take_starts(
            &mut automatic_forward_book,
            &[],
            AutomaticForwardTrigger::ReceivedPorts
        ),
        build_plan(vec![], vec![build_desired_port(5173)])
    );
}

#[test]
fn a_started_port_that_leaves_the_set_closes() {
    let mut automatic_forward_book = build_book(vec![build_desired_port(5173)]);
    automatic_forward_book.note_forward_started(build_desired_port(5173));
    automatic_forward_book.set_desired_ports(vec![]);
    assert_eq!(
        plan_and_take_starts(
            &mut automatic_forward_book,
            &[build_automatic_listen_end(5173)],
            AutomaticForwardTrigger::ReceivedPorts
        ),
        build_plan(vec![5173], vec![])
    );
    assert_eq!(
        plan_and_take_starts(
            &mut automatic_forward_book,
            &[],
            AutomaticForwardTrigger::ReceivedPorts
        ),
        build_plan(vec![], vec![])
    );
}

#[test]
fn a_standing_forward_is_left_alone() {
    let mut automatic_forward_book = build_book(vec![build_desired_port(5173)]);
    automatic_forward_book.note_forward_started(build_desired_port(5173));
    assert_eq!(
        plan_and_take_starts(
            &mut automatic_forward_book,
            &[build_automatic_listen_end(5173)],
            AutomaticForwardTrigger::ReceivedPorts
        ),
        build_plan(vec![], vec![])
    );
}

#[test]
fn a_new_connect_host_closes_the_forward_and_starts_it_on_the_new_host() {
    let mut automatic_forward_book = build_book(vec![build_desired_port(5173)]);
    automatic_forward_book.note_forward_started(build_desired_port(5173));
    let moved_port = PaneListeningPort {
        connect_host: "::1".to_string(),
        ..build_desired_port(5173)
    };
    automatic_forward_book.set_desired_ports(vec![moved_port.clone()]);
    assert_eq!(
        plan_and_take_starts(
            &mut automatic_forward_book,
            &[build_automatic_listen_end(5173)],
            AutomaticForwardTrigger::ReceivedPorts
        ),
        build_plan(vec![5173], vec![moved_port.clone()])
    );
    automatic_forward_book.note_forward_started(moved_port.clone());
    assert_eq!(
        automatic_forward_book.started_port_by_port.get(&5173),
        Some(&moved_port)
    );
}

#[test]
fn a_new_pane_or_program_keeps_the_forward_and_takes_the_new_labels() {
    let mut automatic_forward_book = build_book(vec![build_desired_port(5173)]);
    automatic_forward_book.note_forward_started(build_desired_port(5173));
    let relabelled_port = PaneListeningPort {
        pane_id: PaneId::from_uuid(uuid::Uuid::from_u128(0xc3d4)),
        program_name: "node".to_string(),
        ..build_desired_port(5173)
    };
    automatic_forward_book.set_desired_ports(vec![relabelled_port.clone()]);
    assert_eq!(
        plan_and_take_starts(
            &mut automatic_forward_book,
            &[build_automatic_listen_end(5173)],
            AutomaticForwardTrigger::ReceivedPorts
        ),
        build_plan(vec![], vec![])
    );
    assert_eq!(
        automatic_forward_book.started_port_by_port.get(&5173),
        Some(&relabelled_port)
    );
}

#[test]
fn a_started_port_the_carrier_no_longer_holds_starts_again() {
    let mut automatic_forward_book = build_book(vec![build_desired_port(5173)]);
    automatic_forward_book.note_forward_started(build_desired_port(5173));
    assert_eq!(
        plan_and_take_starts(
            &mut automatic_forward_book,
            &[],
            AutomaticForwardTrigger::ConsentChanged
        ),
        build_plan(vec![], vec![build_desired_port(5173)])
    );
}

#[test]
fn a_port_another_forward_listens_on_is_skipped_with_no_notice() {
    let mut automatic_forward_book = build_book(vec![build_desired_port(5173)]);
    let pane_forward_listen_end = ForwardListenEnd::Tcp {
        bind_address: Some("127.0.0.2".to_string()),
        port: 5173,
    };
    assert_eq!(
        plan_and_take_starts(
            &mut automatic_forward_book,
            &[pane_forward_listen_end],
            AutomaticForwardTrigger::ReceivedPorts
        ),
        build_plan(vec![], vec![])
    );
}

#[test]
fn a_taken_port_posts_one_notice_and_starts_again_only_on_a_received_set() {
    let mut automatic_forward_book = build_book(vec![build_desired_port(5173)]);
    let taken_refusal = ForwardRegisterRefusal::ListenPortTaken { port: 5173 };
    assert_eq!(
        automatic_forward_book.note_forward_refused(&build_desired_port(5173), &taken_refusal),
        Some(build_taken_notice())
    );
    for trigger in [
        AutomaticForwardTrigger::ConsentChanged,
        AutomaticForwardTrigger::LinkRestored,
        AutomaticForwardTrigger::ForwardEnded,
        AutomaticForwardTrigger::LinkRetryDue,
    ] {
        assert_eq!(
            plan_and_take_starts(&mut automatic_forward_book, &[], trigger),
            build_plan(vec![], vec![]),
            "{trigger:?} does not start a refused port"
        );
    }
    assert_eq!(
        plan_and_take_starts(
            &mut automatic_forward_book,
            &[],
            AutomaticForwardTrigger::ReceivedPorts
        ),
        build_plan(vec![], vec![build_desired_port(5173)])
    );
    assert_eq!(
        automatic_forward_book.note_forward_refused(&build_desired_port(5173), &taken_refusal),
        None,
        "a port refused again while it stays desired posts no second notice"
    );
}

#[test]
fn a_refused_port_that_leaves_and_returns_posts_its_notice_again() {
    let mut automatic_forward_book = build_book(vec![build_desired_port(5173)]);
    let taken_refusal = ForwardRegisterRefusal::ListenPortTaken { port: 5173 };
    automatic_forward_book.note_forward_refused(&build_desired_port(5173), &taken_refusal);
    automatic_forward_book.set_desired_ports(vec![]);
    automatic_forward_book.set_desired_ports(vec![build_desired_port(5173)]);
    assert_eq!(
        plan_and_take_starts(
            &mut automatic_forward_book,
            &[],
            AutomaticForwardTrigger::ConsentChanged
        ),
        build_plan(vec![], vec![build_desired_port(5173)])
    );
    assert_eq!(
        automatic_forward_book.note_forward_refused(&build_desired_port(5173), &taken_refusal),
        Some(build_taken_notice())
    );
}

#[test]
fn a_refused_port_that_starts_posts_its_notice_again_on_its_next_refusal() {
    let mut automatic_forward_book = build_book(vec![build_desired_port(5173)]);
    let taken_refusal = ForwardRegisterRefusal::ListenPortTaken { port: 5173 };
    automatic_forward_book.note_forward_refused(&build_desired_port(5173), &taken_refusal);
    automatic_forward_book.note_forward_started(build_desired_port(5173));
    assert_eq!(
        automatic_forward_book.note_forward_refused(&build_desired_port(5173), &taken_refusal),
        Some(build_taken_notice())
    );
}

#[test]
fn a_permission_refusal_suggests_a_port_above_1024() {
    let mut automatic_forward_book = build_book(vec![build_desired_port(80)]);
    assert_eq!(
        automatic_forward_book.note_forward_refused(
            &build_desired_port(80),
            &ForwardRegisterRefusal::ListenPermissionDenied { port: 80 }
        ),
        Some(ForwardNotice {
            severity: NotificationSeverity::Warning,
            text: "this account cannot listen on port 80; koshi forward -L 8080:80".to_string(),
        })
    );
}

#[test]
fn another_refusal_posts_the_forward_refusal_sentence() {
    let mut automatic_forward_book = build_book(vec![build_desired_port(5173)]);
    assert_eq!(
        automatic_forward_book.note_forward_refused(
            &build_desired_port(5173),
            &ForwardRegisterRefusal::BindAddressNotAllowed
        ),
        Some(ForwardNotice {
            severity: NotificationSeverity::Warning,
            text: "an explicit bind address needs a whole-machine grant".to_string(),
        })
    );
}

#[test]
fn a_record_ended_at_registration_marks_the_port_ended_with_no_notice() {
    let mut automatic_forward_book = build_book(vec![build_desired_port(5173)]);
    assert_eq!(
        automatic_forward_book.note_forward_refused(
            &build_desired_port(5173),
            &ForwardRegisterRefusal::RecordEndedDuringRegistration
        ),
        None
    );
    assert_eq!(
        plan_and_take_starts(
            &mut automatic_forward_book,
            &[],
            AutomaticForwardTrigger::ReceivedPorts
        ),
        build_plan(vec![], vec![])
    );
}

#[test]
fn starts_that_failed_on_the_link_start_again_only_on_a_restored_link_or_a_received_set() {
    let both_ports = vec![build_desired_port(5173), build_desired_port(8000)];
    let mut automatic_forward_book = build_book(both_ports.clone());
    let both_failed_notice = ForwardNotice {
        severity: NotificationSeverity::Warning,
        text: "desk's ports 5173, 8000 are not forwarded: the forward link dropped".to_string(),
    };
    automatic_forward_book.plan_reconcile(&[], AutomaticForwardTrigger::ReceivedPorts);
    let first_port = take_start(&mut automatic_forward_book);
    assert_eq!(first_port, build_desired_port(5173));
    assert_eq!(
        automatic_forward_book.note_starts_failed_on_link(first_port, "the forward link dropped"),
        Some(both_failed_notice)
    );
    assert_eq!(
        automatic_forward_book.take_next_start(),
        AutomaticStartStep::Finished { cap_notice: None },
        "the failure empties the walk's queue"
    );
    automatic_forward_book.plan_reconcile(&[], AutomaticForwardTrigger::LinkRestored);
    let first_port = take_start(&mut automatic_forward_book);
    assert_eq!(
        automatic_forward_book.note_starts_failed_on_link(first_port, "the forward link dropped"),
        None,
        "ports already marked link-failed post no second notice"
    );
    for trigger in [
        AutomaticForwardTrigger::ConsentChanged,
        AutomaticForwardTrigger::ForwardEnded,
    ] {
        assert_eq!(
            plan_and_take_starts(&mut automatic_forward_book, &[], trigger),
            build_plan(vec![], vec![]),
            "{trigger:?} does not start a link-failed port"
        );
    }
    for trigger in [
        AutomaticForwardTrigger::LinkRestored,
        AutomaticForwardTrigger::ReceivedPorts,
        AutomaticForwardTrigger::LinkRetryDue,
    ] {
        assert_eq!(
            plan_and_take_starts(&mut automatic_forward_book, &[], trigger),
            build_plan(vec![], both_ports.clone()),
            "{trigger:?} starts the link-failed ports again"
        );
    }
}

#[test]
fn one_port_that_failed_on_the_link_is_named_in_the_singular() {
    let mut automatic_forward_book = build_book(vec![build_desired_port(5173)]);
    automatic_forward_book.plan_reconcile(&[], AutomaticForwardTrigger::ReceivedPorts);
    let failed_port = take_start(&mut automatic_forward_book);
    assert_eq!(
        automatic_forward_book
            .note_starts_failed_on_link(failed_port, "the forward link dropped")
            .map(|forward_notice| forward_notice.text),
        Some("desk's port 5173 is not forwarded: the forward link dropped".to_string())
    );
}

#[test]
fn a_forward_the_router_ended_starts_again_only_after_its_port_leaves_and_returns() {
    let mut automatic_forward_book = build_book(vec![build_desired_port(5173)]);
    automatic_forward_book.note_forward_started(build_desired_port(5173));
    automatic_forward_book.note_forward_ended(
        ForwardDirection::ViewerListen,
        &build_automatic_listen_end(5173),
    );
    assert_eq!(
        plan_and_take_starts(
            &mut automatic_forward_book,
            &[],
            AutomaticForwardTrigger::ReceivedPorts
        ),
        build_plan(vec![], vec![])
    );
    automatic_forward_book.set_desired_ports(vec![]);
    automatic_forward_book.set_desired_ports(vec![build_desired_port(5173)]);
    assert_eq!(
        plan_and_take_starts(
            &mut automatic_forward_book,
            &[],
            AutomaticForwardTrigger::ReceivedPorts
        ),
        build_plan(vec![], vec![build_desired_port(5173)])
    );
}

#[test]
fn an_ended_forward_that_is_not_automatic_changes_nothing() {
    let mut automatic_forward_book = build_book(vec![build_desired_port(5173)]);
    automatic_forward_book.note_forward_started(build_desired_port(5173));
    automatic_forward_book.note_forward_ended(
        ForwardDirection::ViewerListen,
        &ForwardListenEnd::Tcp {
            bind_address: Some("127.0.0.2".to_string()),
            port: 5173,
        },
    );
    automatic_forward_book.note_forward_ended(
        ForwardDirection::RouterListen,
        &build_automatic_listen_end(5173),
    );
    assert_eq!(
        automatic_forward_book.started_port_by_port.get(&5173),
        Some(&build_desired_port(5173))
    );
    assert!(automatic_forward_book.ended_ports.is_empty());
}

#[test]
fn an_ended_forward_whose_port_left_the_set_is_forgotten() {
    let mut automatic_forward_book = build_book(vec![build_desired_port(5173)]);
    automatic_forward_book.note_forward_started(build_desired_port(5173));
    automatic_forward_book.set_desired_ports(vec![]);
    automatic_forward_book.note_forward_ended(
        ForwardDirection::ViewerListen,
        &build_automatic_listen_end(5173),
    );
    assert!(automatic_forward_book.started_port_by_port.is_empty());
    assert!(automatic_forward_book.ended_ports.is_empty());
}

#[test]
fn a_hundred_ports_start_sixty_four_and_post_one_cap_notice_until_none_is_left_out() {
    let hundred_ports: Vec<PaneListeningPort> = (6000..6100).map(build_desired_port).collect();
    let mut automatic_forward_book = build_book(hundred_ports.clone());
    automatic_forward_book.plan_reconcile(&[], AutomaticForwardTrigger::ReceivedPorts);
    let mut held_listen_ends = Vec::new();
    for expected_port in &hundred_ports[..64] {
        let started_port = take_start(&mut automatic_forward_book);
        assert_eq!(&started_port, expected_port);
        held_listen_ends.push(build_automatic_listen_end(started_port.port));
        automatic_forward_book.note_forward_started(started_port);
    }
    assert_eq!(
        automatic_forward_book.take_next_start(),
        AutomaticStartStep::Finished {
            cap_notice: Some(build_cap_notice())
        }
    );
    automatic_forward_book
        .plan_reconcile(&held_listen_ends, AutomaticForwardTrigger::ReceivedPorts);
    assert_eq!(
        automatic_forward_book.take_next_start(),
        AutomaticStartStep::Finished { cap_notice: None },
        "a cap notice that stands posted is not posted twice"
    );
    automatic_forward_book.set_desired_ports(hundred_ports[..64].to_vec());
    automatic_forward_book
        .plan_reconcile(&held_listen_ends, AutomaticForwardTrigger::ReceivedPorts);
    assert_eq!(
        automatic_forward_book.take_next_start(),
        AutomaticStartStep::Finished { cap_notice: None },
        "a walk that leaves no port out clears the mark"
    );
    automatic_forward_book.set_desired_ports(hundred_ports);
    automatic_forward_book
        .plan_reconcile(&held_listen_ends, AutomaticForwardTrigger::ReceivedPorts);
    assert_eq!(
        automatic_forward_book.take_next_start(),
        AutomaticStartStep::Finished {
            cap_notice: Some(build_cap_notice())
        }
    );
}

#[test]
fn refused_starts_leave_their_slots_to_the_ports_after_them() {
    let desired_ports: Vec<PaneListeningPort> = (6000..=6064).map(build_desired_port).collect();
    let mut automatic_forward_book = build_book(desired_ports);
    automatic_forward_book.plan_reconcile(&[], AutomaticForwardTrigger::ReceivedPorts);
    for refused_port_number in 6000..6064 {
        let refused_port = take_start(&mut automatic_forward_book);
        assert_eq!(refused_port.port, refused_port_number);
        automatic_forward_book.note_forward_refused(
            &refused_port,
            &ForwardRegisterRefusal::ListenPortTaken {
                port: refused_port_number,
            },
        );
    }
    let free_port = take_start(&mut automatic_forward_book);
    assert_eq!(free_port, build_desired_port(6064));
    automatic_forward_book.note_forward_started(free_port);
    assert_eq!(
        automatic_forward_book.take_next_start(),
        AutomaticStartStep::Finished { cap_notice: None }
    );
}

#[test]
fn a_started_forward_names_its_pane_and_program() {
    let mut automatic_forward_book = build_book(vec![build_desired_port(5173)]);
    assert_eq!(
        automatic_forward_book.note_forward_started(build_desired_port(5173)),
        ForwardNotice {
            severity: NotificationSeverity::Info,
            text: "localhost:5173 \u{2192} desk (pane …a1b2, vite)".to_string(),
        }
    );
}

#[test]
fn an_empty_program_name_leaves_the_program_out_of_each_notice() {
    let unnamed_port = PaneListeningPort {
        program_name: String::new(),
        ..build_desired_port(5173)
    };
    let mut automatic_forward_book = build_book(vec![unnamed_port.clone()]);
    assert_eq!(
        automatic_forward_book
            .note_forward_refused(
                &unnamed_port,
                &ForwardRegisterRefusal::ListenPortTaken { port: 5173 }
            )
            .map(|forward_notice| forward_notice.text),
        Some(
            "localhost:5173 is in use on this machine, so desk's 5173 (pane …a1b2) is not \
             forwarded; koshi forward -L 5174:5173"
                .to_string()
        )
    );
    assert_eq!(
        automatic_forward_book
            .note_forward_started(unnamed_port)
            .text,
        "localhost:5173 \u{2192} desk (pane …a1b2)"
    );
}

#[test]
fn the_suggested_ports_name_each_edge_case() {
    assert_eq!(compute_suggested_port_after_taken(5173), 5174);
    assert_eq!(compute_suggested_port_after_taken(65535), 65534);
    assert_eq!(compute_suggested_port_after_permission_denied(80), 8080);
    assert_eq!(compute_suggested_port_after_permission_denied(443), 8443);
    assert_eq!(compute_suggested_port_after_permission_denied(1023), 9023);
    assert_eq!(compute_suggested_port_after_permission_denied(1024), 1025);
    assert_eq!(compute_suggested_port_after_permission_denied(65535), 65534);
}

#[test]
fn a_released_refused_port_starts_once_with_no_second_notice() {
    let mut automatic_forward_book =
        build_book(vec![build_desired_port(5173), build_desired_port(8000)]);
    let taken_refusal = ForwardRegisterRefusal::ListenPortTaken { port: 5173 };
    automatic_forward_book.note_forward_refused(&build_desired_port(5173), &taken_refusal);
    automatic_forward_book
        .note_starts_failed_on_link(build_desired_port(8000), "the forward link dropped");

    automatic_forward_book.note_forward_port_released(5173);
    assert_eq!(
        plan_and_take_starts(
            &mut automatic_forward_book,
            &[],
            AutomaticForwardTrigger::PortReleased
        ),
        build_plan(vec![], vec![build_desired_port(5173)]),
        "the release starts the refused port and leaves the link-failed port"
    );
    assert_eq!(
        automatic_forward_book.note_forward_refused(&build_desired_port(5173), &taken_refusal),
        None,
        "a port refused again after its release posts no second notice"
    );
    assert_eq!(
        plan_and_take_starts(
            &mut automatic_forward_book,
            &[],
            AutomaticForwardTrigger::PortReleased
        ),
        build_plan(vec![], vec![]),
        "the release mark lasts one plan"
    );
}

#[test]
fn a_release_of_a_port_that_is_not_refused_changes_nothing() {
    let mut automatic_forward_book = build_book(vec![build_desired_port(5173)]);
    automatic_forward_book.note_forward_port_released(5173);
    let taken_refusal = ForwardRegisterRefusal::ListenPortTaken { port: 5173 };
    automatic_forward_book.note_forward_refused(&build_desired_port(5173), &taken_refusal);
    assert_eq!(
        plan_and_take_starts(
            &mut automatic_forward_book,
            &[],
            AutomaticForwardTrigger::PortReleased
        ),
        build_plan(vec![], vec![]),
        "a release noted before the refusal does not start the port"
    );
}

#[test]
fn a_failed_port_lock_posts_one_notice_and_starts_again_only_on_a_received_set() {
    let mut automatic_forward_book = build_book(vec![build_desired_port(5173)]);
    let lock_failure_text = "the lock of localhost:5173 could not be taken: Permission denied";
    assert_eq!(
        automatic_forward_book
            .note_forward_lock_failed(&build_desired_port(5173), lock_failure_text),
        Some(ForwardNotice {
            severity: NotificationSeverity::Warning,
            text: "desk's port 5173 is not forwarded: the lock of localhost:5173 could not be \
                   taken: Permission denied"
                .to_string(),
        })
    );
    assert_eq!(
        automatic_forward_book
            .note_forward_lock_failed(&build_desired_port(5173), lock_failure_text),
        None
    );
    assert_eq!(
        plan_and_take_starts(
            &mut automatic_forward_book,
            &[],
            AutomaticForwardTrigger::LinkRestored
        ),
        build_plan(vec![], vec![])
    );
    assert_eq!(
        plan_and_take_starts(
            &mut automatic_forward_book,
            &[],
            AutomaticForwardTrigger::ReceivedPorts
        ),
        build_plan(vec![], vec![build_desired_port(5173)])
    );
}

#[test]
fn a_walk_hands_out_at_most_128_starts_when_every_start_is_refused() {
    let desired_ports: Vec<PaneListeningPort> = (7000..7200).map(build_desired_port).collect();
    let mut automatic_forward_book = build_book(desired_ports);
    automatic_forward_book.plan_reconcile(&[], AutomaticForwardTrigger::ReceivedPorts);
    let taken_refusal_of = |port: u16| ForwardRegisterRefusal::ListenPortTaken { port };
    let mut handed_out_ports: Vec<u16> = Vec::new();
    let finished_step = loop {
        match automatic_forward_book.take_next_start() {
            AutomaticStartStep::Start(starting_port) => {
                automatic_forward_book
                    .note_forward_refused(&starting_port, &taken_refusal_of(starting_port.port));
                handed_out_ports.push(starting_port.port);
            }
            finished_step => break finished_step,
        }
    };
    assert_eq!(handed_out_ports, (7000..7128).collect::<Vec<u16>>());
    assert_eq!(
        finished_step,
        AutomaticStartStep::Finished {
            cap_notice: Some(build_cap_notice())
        }
    );
    assert_eq!(
        plan_and_take_starts(
            &mut automatic_forward_book,
            &[],
            AutomaticForwardTrigger::ForwardEnded
        ),
        build_plan(vec![], (7128..7200).map(build_desired_port).collect()),
        "the next walk takes the ports that were never tried, and skips the refused ones"
    );
}
