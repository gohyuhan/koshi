//! Tests of the printed-address reader and of the ports a session looks
//! for.

use super::*;

/// The ports `output_chunks` name, read in order by one reader.
fn read_ports(output_chunks: &[&[u8]]) -> Vec<u16> {
    let mut port_hint_reader = PortHintReader::default();
    let mut ports = Vec::new();
    for output_chunk in output_chunks {
        port_hint_reader.read_pane_output(output_chunk, |port| ports.push(port));
    }
    ports
}

#[test]
fn each_loopback_form_names_its_port() {
    assert_eq!(
        read_ports(&[b"http://localhost:3000/ 127.0.0.1:3001, [::1]:3002 (0.0.0.0:3003)\n"]),
        vec![3000, 3001, 3002, 3003]
    );
}

#[test]
fn an_address_split_at_every_byte_reads_as_one() {
    let pane_output_bytes = b"  Local:   http://localhost:5173/\r\n";
    for split_index in 0..=pane_output_bytes.len() {
        let (first_chunk, second_chunk) = pane_output_bytes.split_at(split_index);
        assert_eq!(
            read_ports(&[first_chunk, second_chunk]),
            vec![5173],
            "split at {split_index}"
        );
    }
}

#[test]
fn color_and_character_set_sequences_before_the_port_are_passed_over() {
    assert_eq!(
        read_ports(&[b"\x1b[36mhttp://localhost:\x1b[1m5173\x1b[22m/\x1b[39m\n"]),
        vec![5173]
    );
    assert_eq!(
        read_ports(&[b"localhost:\x1b(B\x1b[1m8080\x1b(B "]),
        vec![8080]
    );
}

#[test]
fn text_that_is_no_loopback_address_names_no_port() {
    let outputs: [&[u8]; 8] = [
        b"example.localhost:3000 ",
        b"my-localhost:3000 ",
        b"10.127.0.0.1:3000 ",
        b"localhost 3000 ",
        b"localhost:/path ",
        b"localhost:0 ",
        b"localhost:65536 ",
        b"localhost:1234567890 ",
    ];
    for output in outputs {
        assert_eq!(read_ports(&[output]), Vec::<u16>::new(), "{output:?}");
    }
}

#[test]
fn a_cursor_move_or_a_line_end_ends_the_address() {
    assert_eq!(
        read_ports(&[b"localhost:\x1b[5;1H3000 "]),
        Vec::<u16>::new()
    );
    assert_eq!(read_ports(&[b"localhost:\n3000 "]), Vec::<u16>::new());
    assert_eq!(read_ports(&[b"localhost:30\r\n00 "]), vec![30]);
    assert_eq!(read_ports(&[b"localhost:65535\x1b[K"]), vec![65535]);
}

#[test]
fn a_longer_host_name_split_before_the_prefix_names_no_port() {
    assert_eq!(read_ports(&[b"my-", b"localhost:3000 "]), Vec::<u16>::new());
    assert_eq!(read_ports(&[b"my ", b"localhost:3000 "]), vec![3000]);
}

#[test]
fn a_port_past_the_limit_takes_the_place_of_the_one_with_the_fewest_scans_left() {
    let pane_id = PaneId::new();
    let mut port_hints = PortHints::default();
    for port in 1..=64 {
        port_hints.read_pane_output(pane_id, format!("localhost:{port}\n").as_bytes());
    }
    let scanned_ports = port_hints.list_ports();
    let answered_ports = scanned_ports
        .iter()
        .copied()
        .filter(|&port| port != 7)
        .collect();
    port_hints.note_scan(&scanned_ports, &answered_ports);

    port_hints.read_pane_output(pane_id, b"localhost:9000\n");

    let mut expected_ports: BTreeSet<u16> = (1..=64).filter(|&port| port != 7).collect();
    expected_ports.insert(9000);
    assert_eq!(port_hints.list_ports(), expected_ports);
}

#[test]
fn a_port_no_listener_answers_is_dropped_after_thirty_scans() {
    let pane_id = PaneId::new();
    let mut port_hints = PortHints::default();
    port_hints.read_pane_output(pane_id, b"localhost:3000 localhost:3001\n");
    let scanned_ports = BTreeSet::from([3000, 3001]);
    let answered_ports = BTreeSet::from([3001]);

    for _ in 0..29 {
        port_hints.note_scan(&scanned_ports, &answered_ports);
    }
    assert_eq!(port_hints.list_ports(), scanned_ports);
    port_hints.note_scan(&scanned_ports, &answered_ports);

    assert_eq!(port_hints.list_ports(), answered_ports);
}

#[test]
fn a_port_printed_after_the_scan_was_ordered_loses_no_scan() {
    let mut port_hints = PortHints::default();
    port_hints.read_pane_output(PaneId::new(), b"localhost:3000\n");

    for _ in 0..30 {
        port_hints.note_scan(&BTreeSet::new(), &BTreeSet::new());
    }

    assert_eq!(port_hints.list_ports(), BTreeSet::from([3000]));
}

#[test]
fn a_port_past_the_limit_with_no_scan_yet_takes_the_place_of_the_port_printed_first() {
    let pane_id = PaneId::new();
    let mut port_hints = PortHints::default();
    for port in 60000..=60062 {
        port_hints.read_pane_output(pane_id, format!("localhost:{port}\n").as_bytes());
    }
    port_hints.read_pane_output(pane_id, b"localhost:3000\n");

    port_hints.read_pane_output(pane_id, b"localhost:9000\n");

    let mut expected_ports: BTreeSet<u16> = (60001..=60062).collect();
    expected_ports.extend([3000, 9000]);
    assert_eq!(port_hints.list_ports(), expected_ports);
}

#[test]
fn a_port_printed_again_counts_as_printed_last() {
    let pane_id = PaneId::new();
    let mut port_hints = PortHints::default();
    for port in 1..=64 {
        port_hints.read_pane_output(pane_id, format!("localhost:{port}\n").as_bytes());
    }
    port_hints.read_pane_output(pane_id, b"localhost:1\n");

    port_hints.read_pane_output(pane_id, b"localhost:9000\n");

    let mut expected_ports: BTreeSet<u16> = (1..=64).filter(|&port| port != 2).collect();
    expected_ports.insert(9000);
    assert_eq!(port_hints.list_ports(), expected_ports);
}

#[test]
fn spaces_before_a_line_end_keep_the_port_apart_from_the_next_text() {
    assert_eq!(read_ports(&[b"localhost:3000  1\r\n"]), vec![3000]);
}
