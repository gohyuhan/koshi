//! Clipboard copy tests: the exact `OSC 52` bytes, which copies go to the
//! host clipboard writer and which go out as `OSC 52`, what a failed write and
//! a worker that ends without an answer write to the terminal, the one copy
//! that waits behind a running write, the wait at the end of an attachment, and
//! which environment variables turn the host clipboard writer off, and the
//! parts of a copy held up to `MAX_HELD_COPY_BYTE_COUNT`.
//!
//! No test writes the clipboard of the machine that runs it.

use super::*;
use koshi_core::clipboard::ClipboardTargets;
use std::sync::{Condvar, Mutex};

/// The longest a test waits for a worker thread.
const WORKER_WAIT_DURATION: Duration = Duration::from_secs(10);

/// Copies that `host_clipboard_writer` writes, and the loop's channel its
/// workers wake.
fn build_clipboard_copies(
    host_clipboard_writer: Option<HostClipboardWriter>,
) -> (ClipboardCopies, mpsc::Receiver<Incoming>) {
    let (incoming_sender, incoming_receiver) = mpsc::sync_channel(8);
    (
        ClipboardCopies::new(incoming_sender, host_clipboard_writer),
        incoming_receiver,
    )
}

/// Wait for the wake of the running write's worker, then settle that write.
fn settle_next_write(
    clipboard_copies: &mut ClipboardCopies,
    incoming_receiver: &mpsc::Receiver<Incoming>,
    terminal_bytes: &mut Vec<u8>,
) {
    assert!(matches!(
        incoming_receiver.recv_timeout(WORKER_WAIT_DURATION),
        Ok(Incoming::HostClipboardWriteEnded)
    ));
    clipboard_copies.settle_host_write(terminal_bytes);
}

/// A gate that a writer of a test waits at.
struct WriteGate {
    is_open: Mutex<bool>,
    open_condvar: Condvar,
}

impl WriteGate {
    /// A closed gate.
    const fn new() -> Self {
        WriteGate {
            is_open: Mutex::new(false),
            open_condvar: Condvar::new(),
        }
    }

    /// Let every writer through.
    fn open(&self) {
        *self.is_open.lock().expect("write gate") = true;
        self.open_condvar.notify_all();
    }

    /// Block until the gate is open.
    fn wait_until_open(&self) {
        let is_open = self.is_open.lock().expect("write gate");
        let _open_guard = self
            .open_condvar
            .wait_while(is_open, |is_open| !*is_open)
            .expect("write gate");
    }
}

/// A host clipboard writer that fails the test that calls it.
fn refuse_every_call(_copied_text: &str, _write_deadline: Instant) -> bool {
    panic!("this copy goes out as OSC 52 and starts no host write")
}

/// A host clipboard writer whose clipboard takes no text.
fn fail_every_write(_copied_text: &str, _write_deadline: Instant) -> bool {
    false
}

#[test]
fn the_sequence_is_osc_52_targets_base64_bel() {
    assert_eq!(
        encode_osc52_copy(&ClipboardTargets::from_target_bytes(b"c"), b"hello"),
        b"\x1b]52;c;aGVsbG8=\x07"
    );
    assert_eq!(
        encode_osc52_copy(&ClipboardTargets::from_target_bytes(b"pq7"), b"hello"),
        b"\x1b]52;pq7;aGVsbG8=\x07"
    );
}

#[test]
fn empty_targets_leave_the_first_field_empty() {
    assert_eq!(
        encode_osc52_copy(&ClipboardTargets::from_target_bytes(b""), b"hello"),
        b"\x1b]52;;aGVsbG8=\x07"
    );
}

#[test]
fn bytes_that_are_not_utf8_encode_as_they_are() {
    assert_eq!(
        encode_osc52_copy(
            &ClipboardTargets::from_target_bytes(b"c"),
            &[0xff, 0x00, 0xfe]
        ),
        b"\x1b]52;c;/wD+\x07"
    );
}

#[test]
fn the_payload_roundtrips_through_base64() {
    let clipboard_text = "line one\nline two\t– wide 世界";
    let clipboard_sequence = encode_osc52_copy(
        &ClipboardTargets::from_target_bytes(b"c"),
        clipboard_text.as_bytes(),
    );
    let clipboard_payload_bytes =
        &clipboard_sequence[b"\x1b]52;c;".len()..clipboard_sequence.len() - 1];
    let decoded_clipboard_bytes = STANDARD
        .decode(clipboard_payload_bytes)
        .expect("valid base64");
    assert_eq!(
        String::from_utf8(decoded_clipboard_bytes).expect("utf-8"),
        clipboard_text
    );
}

#[test]
fn empty_text_encodes_an_empty_payload() {
    assert_eq!(
        encode_osc52_copy(&ClipboardTargets::from_target_bytes(b"c"), b""),
        b"\x1b]52;c;\x07"
    );
    assert_eq!(
        encode_osc52_copy(&ClipboardTargets::from_target_bytes(b""), b""),
        b"\x1b]52;;\x07"
    );
}

#[test]
fn the_base64_padding_follows_the_text_length() {
    assert_eq!(
        encode_osc52_copy(&ClipboardTargets::from_target_bytes(b"c"), b"a"),
        b"\x1b]52;c;YQ==\x07"
    );
    assert_eq!(
        encode_osc52_copy(&ClipboardTargets::from_target_bytes(b"c"), b"ab"),
        b"\x1b]52;c;YWI=\x07"
    );
    assert_eq!(
        encode_osc52_copy(&ClipboardTargets::from_target_bytes(b"c"), b"abc"),
        b"\x1b]52;c;YWJj\x07"
    );
}

#[test]
fn an_escape_in_the_text_is_base64_and_cannot_end_the_sequence() {
    let clipboard_text = "\x1b]52;c;x\x07";

    let clipboard_sequence = encode_osc52_copy(
        &ClipboardTargets::from_target_bytes(b"c"),
        clipboard_text.as_bytes(),
    );

    assert_eq!(clipboard_sequence, b"\x1b]52;c;G101MjtjO3gH\x07");
    let clipboard_payload_bytes =
        &clipboard_sequence[b"\x1b]52;c;".len()..clipboard_sequence.len() - 1];
    assert_eq!(clipboard_payload_bytes, b"G101MjtjO3gH");
    assert_eq!(
        STANDARD
            .decode(clipboard_payload_bytes)
            .expect("valid base64"),
        clipboard_text.as_bytes()
    );
}

#[test]
fn a_copy_with_no_host_writer_goes_out_as_osc_52_with_its_targets_unchanged() {
    let (mut clipboard_copies, _incoming_receiver) = build_clipboard_copies(None);
    let mut terminal_bytes = Vec::new();

    clipboard_copies.take_clipboard_copy(
        &mut terminal_bytes,
        &ClipboardTargets::from_target_bytes(b"cp"),
        b"hello".to_vec(),
    );
    clipboard_copies.take_clipboard_copy(
        &mut terminal_bytes,
        &ClipboardTargets::from_target_bytes(b""),
        b"hello".to_vec(),
    );

    assert_eq!(
        terminal_bytes,
        b"\x1b]52;cp;aGVsbG8=\x07\x1b]52;;aGVsbG8=\x07"
    );
    assert!(!clipboard_copies.is_writing());
}

#[test]
fn a_copy_for_other_targets_goes_out_as_osc_52_and_starts_no_host_write() {
    let (mut clipboard_copies, _incoming_receiver) =
        build_clipboard_copies(Some(refuse_every_call));
    let mut terminal_bytes = Vec::new();

    clipboard_copies.take_clipboard_copy(
        &mut terminal_bytes,
        &ClipboardTargets::from_target_bytes(b"07pqs"),
        b"hello".to_vec(),
    );

    assert_eq!(terminal_bytes, b"\x1b]52;07pqs;aGVsbG8=\x07");
    assert!(!clipboard_copies.is_writing());
}

#[test]
fn a_copy_that_is_not_utf8_goes_out_as_osc_52_and_starts_no_host_write() {
    for (clipboard_targets, expected_terminal_bytes) in [
        ("", b"\x1b]52;;/wD+\x07".as_slice()),
        ("c", b"\x1b]52;c;/wD+\x07"),
        ("cp", b"\x1b]52;p;/wD+\x07\x1b]52;c;/wD+\x07"),
    ] {
        let (mut clipboard_copies, _incoming_receiver) =
            build_clipboard_copies(Some(refuse_every_call));
        let mut terminal_bytes = Vec::new();

        clipboard_copies.take_clipboard_copy(
            &mut terminal_bytes,
            &ClipboardTargets::from_target_bytes(clipboard_targets.as_bytes()),
            vec![0xff, 0x00, 0xfe],
        );

        assert_eq!(
            terminal_bytes, expected_terminal_bytes,
            "{clipboard_targets:?}"
        );
        assert!(!clipboard_copies.is_writing());
    }
}

#[test]
fn a_copy_for_the_clipboard_or_for_no_named_target_goes_to_the_host_writer() {
    static WRITTEN_TEXTS: Mutex<Vec<String>> = Mutex::new(Vec::new());
    fn record_write(copied_text: &str, _write_deadline: Instant) -> bool {
        WRITTEN_TEXTS
            .lock()
            .expect("written texts")
            .push(copied_text.to_owned());
        true
    }
    let (mut clipboard_copies, incoming_receiver) = build_clipboard_copies(Some(record_write));
    let mut terminal_bytes = Vec::new();

    for (clipboard_targets, copied_text) in [("c", "héllo 世界"), ("", "two"), ("c", "")] {
        clipboard_copies.take_clipboard_copy(
            &mut terminal_bytes,
            &ClipboardTargets::from_target_bytes(clipboard_targets.as_bytes()),
            copied_text.as_bytes().to_vec(),
        );
        assert!(clipboard_copies.is_writing());
        settle_next_write(
            &mut clipboard_copies,
            &incoming_receiver,
            &mut terminal_bytes,
        );
        assert!(!clipboard_copies.is_writing());
    }

    assert_eq!(terminal_bytes, b"");
    assert_eq!(
        *WRITTEN_TEXTS.lock().expect("written texts"),
        ["héllo 世界", "two", ""]
    );
}

#[test]
fn a_copy_for_the_clipboard_and_other_targets_goes_to_both() {
    static WRITTEN_TEXTS: Mutex<Vec<String>> = Mutex::new(Vec::new());
    fn record_write(copied_text: &str, _write_deadline: Instant) -> bool {
        WRITTEN_TEXTS
            .lock()
            .expect("written texts")
            .push(copied_text.to_owned());
        true
    }
    let (mut clipboard_copies, _incoming_receiver) = build_clipboard_copies(Some(record_write));
    let mut terminal_bytes = Vec::new();

    clipboard_copies.take_clipboard_copy(
        &mut terminal_bytes,
        &ClipboardTargets::from_target_bytes(b"cps"),
        b"hello".to_vec(),
    );
    clipboard_copies.finish_host_writes(&mut terminal_bytes);

    assert_eq!(terminal_bytes, b"\x1b]52;ps;aGVsbG8=\x07");
    assert_eq!(*WRITTEN_TEXTS.lock().expect("written texts"), ["hello"]);
}

#[test]
fn a_write_that_fails_goes_out_as_osc_52_with_the_targets_of_the_copy() {
    for (clipboard_targets, expected_terminal_bytes) in [
        ("", b"\x1b]52;;aGVsbG8=\x07".as_slice()),
        ("c", b"\x1b]52;c;aGVsbG8=\x07"),
        ("cp", b"\x1b]52;p;aGVsbG8=\x07\x1b]52;c;aGVsbG8=\x07"),
    ] {
        let (mut clipboard_copies, incoming_receiver) =
            build_clipboard_copies(Some(fail_every_write));
        let mut terminal_bytes = Vec::new();

        clipboard_copies.take_clipboard_copy(
            &mut terminal_bytes,
            &ClipboardTargets::from_target_bytes(clipboard_targets.as_bytes()),
            b"hello".to_vec(),
        );
        settle_next_write(
            &mut clipboard_copies,
            &incoming_receiver,
            &mut terminal_bytes,
        );

        assert_eq!(
            terminal_bytes, expected_terminal_bytes,
            "{clipboard_targets:?}"
        );
        assert!(!clipboard_copies.is_writing());
    }
}

#[test]
fn a_worker_that_ends_without_an_answer_counts_as_a_failed_write() {
    let (mut clipboard_copies, _incoming_receiver) = build_clipboard_copies(None);
    let (write_outcome_sender, write_outcome_receiver) = mpsc::channel();
    drop(write_outcome_sender);
    clipboard_copies.running_write = Some(RunningHostWrite {
        fallback_targets: ClipboardTargets::default(),
        copied_text: Arc::new("hello".to_owned()),
        write_outcome_receiver,
    });
    let mut terminal_bytes = Vec::new();

    clipboard_copies.settle_host_write(&mut terminal_bytes);

    assert_eq!(terminal_bytes, b"\x1b]52;;aGVsbG8=\x07");
    assert!(!clipboard_copies.is_writing());
}

#[test]
fn a_write_gets_five_seconds_from_its_own_start() {
    static WRITE_DEADLINES: Mutex<Vec<Instant>> = Mutex::new(Vec::new());
    fn record_deadline(_copied_text: &str, write_deadline: Instant) -> bool {
        WRITE_DEADLINES
            .lock()
            .expect("write deadlines")
            .push(write_deadline);
        true
    }
    let (mut clipboard_copies, _incoming_receiver) = build_clipboard_copies(Some(record_deadline));
    let started_after = Instant::now();

    clipboard_copies.take_clipboard_copy(
        &mut Vec::new(),
        &ClipboardTargets::from_target_bytes(b"c"),
        b"hello".to_vec(),
    );
    clipboard_copies.finish_host_writes(&mut Vec::new());

    let started_before = Instant::now();
    let write_deadlines = WRITE_DEADLINES.lock().expect("write deadlines");
    assert_eq!(write_deadlines.len(), 1);
    assert!(write_deadlines[0] >= started_after + Duration::from_secs(5));
    assert!(write_deadlines[0] <= started_before + Duration::from_secs(5));
}

#[test]
fn only_the_newest_copy_waits_behind_a_running_write() {
    static WRITE_GATE: WriteGate = WriteGate::new();
    static WRITTEN_TEXTS: Mutex<Vec<String>> = Mutex::new(Vec::new());
    fn record_write_behind_the_gate(copied_text: &str, _write_deadline: Instant) -> bool {
        WRITE_GATE.wait_until_open();
        WRITTEN_TEXTS
            .lock()
            .expect("written texts")
            .push(copied_text.to_owned());
        true
    }
    let (mut clipboard_copies, _incoming_receiver) =
        build_clipboard_copies(Some(record_write_behind_the_gate));
    let mut terminal_bytes = Vec::new();

    for copied_text in ["one", "two", "three"] {
        clipboard_copies.take_clipboard_copy(
            &mut terminal_bytes,
            &ClipboardTargets::from_target_bytes(b"c"),
            copied_text.as_bytes().to_vec(),
        );
    }
    assert_eq!(
        clipboard_copies
            .waiting_copy
            .as_ref()
            .map(|waiting_copy| waiting_copy.copied_bytes.as_slice()),
        Some(b"three".as_slice())
    );
    WRITE_GATE.open();
    clipboard_copies.finish_host_writes(&mut terminal_bytes);

    assert_eq!(
        *WRITTEN_TEXTS.lock().expect("written texts"),
        ["one", "three"]
    );
    assert_eq!(terminal_bytes, b"");
    assert!(!clipboard_copies.is_writing());
    assert!(clipboard_copies.waiting_copy.is_none());
}

#[test]
fn a_failed_write_with_a_newer_copy_waiting_sends_only_the_newer_one() {
    static WRITE_GATE: WriteGate = WriteGate::new();
    fn fail_behind_the_gate(_copied_text: &str, _write_deadline: Instant) -> bool {
        WRITE_GATE.wait_until_open();
        false
    }
    let (mut clipboard_copies, _incoming_receiver) =
        build_clipboard_copies(Some(fail_behind_the_gate));
    let mut terminal_bytes = Vec::new();

    clipboard_copies.take_clipboard_copy(
        &mut terminal_bytes,
        &ClipboardTargets::from_target_bytes(b"c"),
        b"old".to_vec(),
    );
    clipboard_copies.take_clipboard_copy(
        &mut terminal_bytes,
        &ClipboardTargets::from_target_bytes(b""),
        b"hello".to_vec(),
    );
    WRITE_GATE.open();
    clipboard_copies.finish_host_writes(&mut terminal_bytes);

    assert_eq!(terminal_bytes, b"\x1b]52;;aGVsbG8=\x07");
}

#[test]
fn a_copy_that_is_not_utf8_goes_out_only_after_the_running_write_ended() {
    static WRITE_GATE: WriteGate = WriteGate::new();
    fn write_behind_the_gate(_copied_text: &str, _write_deadline: Instant) -> bool {
        WRITE_GATE.wait_until_open();
        true
    }
    let (mut clipboard_copies, incoming_receiver) =
        build_clipboard_copies(Some(write_behind_the_gate));
    let mut terminal_bytes = Vec::new();

    clipboard_copies.take_clipboard_copy(
        &mut terminal_bytes,
        &ClipboardTargets::from_target_bytes(b"c"),
        b"old".to_vec(),
    );
    clipboard_copies.take_clipboard_copy(
        &mut terminal_bytes,
        &ClipboardTargets::from_target_bytes(b"c"),
        vec![0xff, 0x00, 0xfe],
    );
    assert_eq!(terminal_bytes, b"");
    WRITE_GATE.open();
    settle_next_write(
        &mut clipboard_copies,
        &incoming_receiver,
        &mut terminal_bytes,
    );

    assert_eq!(terminal_bytes, b"\x1b]52;c;/wD+\x07");
    assert!(!clipboard_copies.is_writing());
}

#[test]
fn settling_and_finishing_with_no_running_write_change_nothing() {
    let (mut clipboard_copies, _incoming_receiver) =
        build_clipboard_copies(Some(refuse_every_call));
    let mut terminal_bytes = Vec::new();

    clipboard_copies.settle_host_write(&mut terminal_bytes);
    clipboard_copies.finish_host_writes(&mut terminal_bytes);

    assert_eq!(terminal_bytes, b"");
    assert!(!clipboard_copies.is_writing());
}

#[test]
fn only_the_target_c_and_no_named_target_set_the_clipboard() {
    assert!(has_clipboard_target(&ClipboardTargets::from_target_bytes(
        b"c"
    )));
    assert!(has_clipboard_target(&ClipboardTargets::from_target_bytes(
        b"cp"
    )));
    assert!(has_clipboard_target(&ClipboardTargets::from_target_bytes(
        b""
    )));
    assert!(!has_clipboard_target(&ClipboardTargets::from_target_bytes(
        b"p"
    )));
    assert!(!has_clipboard_target(&ClipboardTargets::from_target_bytes(
        b"01234567pqs"
    )));
}

#[test]
fn a_terminal_is_on_this_machine_outside_every_ssh_login_and_koshi_pane() {
    assert!(is_terminal_on_this_machine(|_| false));
    assert!(is_terminal_on_this_machine(|variable_name| {
        variable_name == "SSH_AUTH_SOCK"
    }));
    for set_variable_name in ["KOSHI_PANE_ID", "SSH_CONNECTION", "SSH_TTY"] {
        assert!(
            !is_terminal_on_this_machine(|variable_name| variable_name == set_variable_name),
            "{set_variable_name} turns the host clipboard writer off"
        );
    }
}

#[test]
fn held_copy_parts_join_in_order_and_leave_nothing_behind() {
    let mut held_copy_parts = HeldCopyParts::default();
    held_copy_parts.add_copy_part(b"ab");
    held_copy_parts.add_copy_part(b"cd");

    assert_eq!(
        held_copy_parts.take_whole_copy(b"ef".to_vec()),
        Some(b"abcdef".to_vec())
    );
    assert_eq!(held_copy_parts, HeldCopyParts::Held(Vec::new()));
    assert_eq!(
        held_copy_parts.take_whole_copy(b"gh".to_vec()),
        Some(b"gh".to_vec())
    );
}

#[test]
fn a_part_past_the_held_limit_drops_every_held_byte_and_the_copy_it_belongs_to() {
    let mut held_copy_parts = HeldCopyParts::default();
    held_copy_parts.add_copy_part(&vec![b'a'; MAX_HELD_COPY_BYTE_COUNT - 1]);
    held_copy_parts.add_copy_part(b"b");
    assert_eq!(
        held_copy_parts,
        HeldCopyParts::Held(
            vec![b'a'; MAX_HELD_COPY_BYTE_COUNT - 1]
                .into_iter()
                .chain([b'b'])
                .collect()
        )
    );

    held_copy_parts.add_copy_part(b"c");
    assert_eq!(held_copy_parts, HeldCopyParts::OverLimit);
    held_copy_parts.add_copy_part(b"d");
    assert_eq!(held_copy_parts, HeldCopyParts::OverLimit);

    assert_eq!(held_copy_parts.take_whole_copy(b"e".to_vec()), None);
    assert_eq!(
        held_copy_parts.take_whole_copy(b"f".to_vec()),
        Some(b"f".to_vec())
    );
}

#[test]
fn a_last_part_that_takes_the_held_copy_past_the_limit_gives_no_copy() {
    let mut held_copy_parts = HeldCopyParts::default();
    held_copy_parts.add_copy_part(&vec![b'a'; MAX_HELD_COPY_BYTE_COUNT]);

    assert_eq!(held_copy_parts.take_whole_copy(b"b".to_vec()), None);
    assert_eq!(held_copy_parts, HeldCopyParts::Held(Vec::new()));
}
