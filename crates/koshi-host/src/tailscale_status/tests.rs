//! Tests for the status of Tailscale: each field koshi reads, each error, and
//! the three lookups. Every name and address is invented.

use super::*;

use std::net::Ipv4Addr;

use serde_json::{json, Value};

/// The `UserID` of `bob@example.com`, who owns `desk` and `laptop`.
const BOB_USER_ID: i64 = 11;

/// The `UserID` of `eve@example.com`.
const EVE_USER_ID: i64 = 22;

/// The `UserID` that both tagged devices have.
const TAGGED_USER_ID: i64 = 33;

/// One device as Tailscale writes it, with a `HostName` that koshi does not
/// read.
fn build_device_json(
    node_id: &str,
    dns_name: &str,
    ip_address: &str,
    owner_user_id: i64,
    tags: &[&str],
) -> Value {
    let mut device_json = json!({
        "ID": node_id,
        "HostName": "desk",
        "DNSName": dns_name,
        "TailscaleIPs": [ip_address],
        "UserID": owner_user_id,
    });
    if !tags.is_empty() {
        device_json["Tags"] = json!(tags);
    }
    device_json
}

/// The status of `desk`, a device of bob, with these other devices:
///
/// - `laptop.example-tailnet.ts.net`, a device of bob;
/// - `laptop.other-tailnet.ts.net` and `tablet.other-tailnet.ts.net`, shared
///   by eve;
/// - `build.example-tailnet.ts.net` and `backup.example-tailnet.ts.net`, each
///   with a tag.
fn build_status_json() -> Value {
    json!({
        "Version": "1.90.1-tabc",
        "TUN": true,
        "BackendState": "Running",
        "FieldOfANewerRelease": { "Any": [1, "two"] },
        "Self": build_device_json(
            "nDESK", "desk.example-tailnet.ts.net.", "100.101.102.103", BOB_USER_ID, &[]
        ),
        "Peer": {
            "nodekey:01": build_device_json(
                "nLAPTOP", "laptop.example-tailnet.ts.net.", "100.101.102.104", BOB_USER_ID, &[]
            ),
            "nodekey:02": build_device_json(
                "nEVELAPTOP", "laptop.other-tailnet.ts.net.", "100.101.102.105", EVE_USER_ID, &[]
            ),
            "nodekey:03": build_device_json(
                "nTABLET", "tablet.other-tailnet.ts.net.", "100.101.102.106", EVE_USER_ID, &[]
            ),
            "nodekey:04": build_device_json(
                "nBUILD", "build.example-tailnet.ts.net.", "100.101.102.107", TAGGED_USER_ID,
                &["tag:server"]
            ),
            "nodekey:05": build_device_json(
                "nBACKUP", "backup.example-tailnet.ts.net.", "100.101.102.108", TAGGED_USER_ID,
                &["tag:server"]
            ),
        },
        "User": {
            "11": { "ID": BOB_USER_ID, "LoginName": "bob@example.com" },
            "22": { "ID": EVE_USER_ID, "LoginName": "eve@example.com" },
        },
    })
}

/// The status read from `status_json`.
fn parse_status_json(status_json: &Value) -> Result<TailscaleStatus, TailscaleStatusError> {
    parse_tailscale_status(status_json.to_string().as_bytes())
}

/// The status of [`build_status_json`].
fn build_status() -> TailscaleStatus {
    parse_status_json(&build_status_json()).expect("the status is readable")
}

/// The `node_id` that `device_word` finds, or the `node_id` of each device
/// that needs its whole name.
fn find_node_id<'status>(
    status: &'status TailscaleStatus,
    device_word: &str,
) -> Result<&'status str, Vec<&'status str>> {
    match status.find_device_by_word(device_word) {
        Ok(device) => Ok(&device.node_id),
        Err(TailscaleDeviceLookupError::NeedsWholeName { devices }) => Err(devices
            .into_iter()
            .map(|device| device.node_id.as_str())
            .collect()),
        Err(lookup_error) => panic!("{device_word} gives {lookup_error:?}"),
    }
}

/// The error of a status of Tailscale `1.90.1-tabc` that koshi cannot read.
fn build_unreadable_error() -> TailscaleStatusError {
    TailscaleStatusError::Unreadable {
        tailscale_version: Some("1.90.1-tabc".to_string()),
    }
}

/// The command that prints the file at `status_path`.
fn build_print_command(status_path: &std::path::Path) -> Command {
    let mut print_command = if cfg!(windows) {
        let mut shell_command = Command::new("cmd");
        shell_command.args(["/C", "type"]);
        shell_command
    } else {
        Command::new("cat")
    };
    print_command.arg(status_path);
    print_command
}

#[test]
fn a_status_gives_this_machine_and_every_other_device() {
    let status = build_status();

    assert!(status.has_network_interface);
    assert_eq!(
        status.this_device,
        TailscaleDevice {
            node_id: "nDESK".to_string(),
            dns_name: Some("desk.example-tailnet.ts.net".to_string()),
            ip_addresses: vec![IpAddr::V4(Ipv4Addr::new(100, 101, 102, 103))],
            owner_login_name: Some("bob@example.com".to_string()),
            owner_user_id: BOB_USER_ID,
            is_tagged: false,
        }
    );
    assert_eq!(status.other_devices.len(), 5);
    assert_eq!(
        status.other_devices[3],
        TailscaleDevice {
            node_id: "nBUILD".to_string(),
            dns_name: Some("build.example-tailnet.ts.net".to_string()),
            ip_addresses: vec![IpAddr::V4(Ipv4Addr::new(100, 101, 102, 107))],
            // The status has no `User` for this `UserID`.
            owner_login_name: None,
            owner_user_id: TAGGED_USER_ID,
            is_tagged: true,
        }
    );
}

#[test]
fn a_tailscale_in_userspace_mode_has_no_network_interface() {
    let mut status_json = build_status_json();
    status_json["TUN"] = json!(false);

    let status = parse_status_json(&status_json).expect("the status is readable");

    assert!(!status.has_network_interface);
}

#[test]
fn a_tailnet_with_one_device_has_null_for_its_empty_fields() {
    let mut status_json = build_status_json();
    status_json["Peer"] = Value::Null;
    status_json["User"] = Value::Null;
    status_json["Self"]["TailscaleIPs"] = Value::Null;
    status_json["Self"]["Tags"] = Value::Null;

    let status = parse_status_json(&status_json).expect("the status is readable");

    assert_eq!(status.other_devices, vec![]);
    assert_eq!(status.this_device.ip_addresses, Vec::<IpAddr>::new());
    assert_eq!(status.this_device.owner_login_name, None);
    assert!(!status.this_device.is_tagged);
}

#[test]
fn a_backend_state_other_than_running_is_not_running() {
    for backend_state in [
        "NoState",
        "InUseOtherUser",
        "NeedsLogin",
        "NeedsMachineAuth",
        "Stopped",
        "Starting",
        "running",
        "",
    ] {
        // What Tailscale writes before it knows its tailnet.
        let status_json = json!({
            "Version": "1.90.1-tabc",
            "TUN": true,
            "BackendState": backend_state,
            "Self": { "ID": "", "DNSName": "", "TailscaleIPs": null, "UserID": 0 },
            "Peer": null,
            "User": null,
        });

        assert_eq!(
            parse_status_json(&status_json),
            Err(TailscaleStatusError::NotRunning),
            "{backend_state}"
        );
    }
}

#[test]
fn a_status_without_a_needed_field_names_the_version_of_tailscale() {
    for field_name in ["TUN", "BackendState", "Self", "Peer", "User"] {
        let mut status_json = build_status_json();
        status_json
            .as_object_mut()
            .expect("the status is an object")
            .remove(field_name);

        assert_eq!(
            parse_status_json(&status_json),
            Err(build_unreadable_error()),
            "{field_name}"
        );
    }
    for device_pointer in ["/Self", "/Peer/nodekey:01"] {
        for field_name in ["ID", "DNSName", "TailscaleIPs", "UserID"] {
            let mut status_json = build_status_json();
            status_json
                .pointer_mut(device_pointer)
                .and_then(Value::as_object_mut)
                .expect("the device is an object")
                .remove(field_name);

            assert_eq!(
                parse_status_json(&status_json),
                Err(build_unreadable_error()),
                "{device_pointer} {field_name}"
            );
        }
    }
    let mut status_json = build_status_json();
    status_json["User"]["11"] = json!({ "ID": BOB_USER_ID });
    assert_eq!(
        parse_status_json(&status_json),
        Err(build_unreadable_error())
    );
}

#[test]
fn a_field_with_another_type_is_not_readable() {
    for (field_pointer, field_json) in [
        ("/TUN", json!("true")),
        ("/Self", Value::Null),
        ("/Self/UserID", json!("11")),
        ("/Self/Tags", json!("tag:server")),
        ("/Peer/nodekey:01/TailscaleIPs", json!(["laptop"])),
    ] {
        let mut status_json = build_status_json();
        if field_pointer == "/Self/Tags" {
            status_json["Self"]["Tags"] = Value::Null;
        }
        *status_json
            .pointer_mut(field_pointer)
            .expect("the field is there") = field_json;

        assert_eq!(
            parse_status_json(&status_json),
            Err(build_unreadable_error()),
            "{field_pointer}"
        );
    }
}

#[test]
fn an_output_that_is_cut_or_empty_names_no_version() {
    let status_text = build_status_json().to_string();
    let unreadable_error = TailscaleStatusError::Unreadable {
        tailscale_version: None,
    };

    for status_bytes in [
        &status_text.as_bytes()[..status_text.len() - 1],
        b"",
        b"null",
        b"Logged out.",
    ] {
        assert_eq!(
            parse_tailscale_status(status_bytes),
            Err(unreadable_error.clone())
        );
    }
}

#[test]
fn a_version_and_a_login_lose_their_control_characters() {
    let mut status_json = build_status_json();
    status_json["User"]["11"]["LoginName"] = json!("bob\u{1b}[2J@example.com\u{202e}");
    let status = parse_status_json(&status_json).expect("the status is readable");
    assert_eq!(
        status.this_device.owner_login_name.as_deref(),
        Some("bob[2J@example.com")
    );

    status_json["Version"] = json!("1.90\u{1b}.1");
    status_json["Self"] = Value::Null;
    assert_eq!(
        parse_status_json(&status_json),
        Err(TailscaleStatusError::Unreadable {
            tailscale_version: Some("1.90.1".to_string())
        })
    );
}

#[test]
fn a_device_with_no_id_is_left_out() {
    let mut status_json = build_status_json();
    status_json["Peer"]["nodekey:01"]["ID"] = json!("");

    let status = parse_status_json(&status_json).expect("the status is readable");

    assert_eq!(status.other_devices.len(), 4);
    assert_eq!(
        status.find_device_by_address(IpAddr::V4(Ipv4Addr::new(100, 101, 102, 104))),
        None
    );
}

#[test]
fn a_device_word_is_a_machine_name_a_whole_name_or_an_address() {
    let status = build_status();

    for device_word in [
        "laptop",
        "LapTop",
        "laptop.example-tailnet.ts.net",
        "laptop.example-tailnet.ts.net.",
        "Laptop.Example-Tailnet.ts.net",
        "100.101.102.104",
        "::ffff:100.101.102.104",
    ] {
        assert_eq!(
            find_node_id(&status, device_word),
            Ok("nLAPTOP"),
            "{device_word}"
        );
    }
    for device_word in [
        "",
        ".",
        "phone",
        "lap",
        "laptop.example-tailnet",
        "laptop:41234",
        "100.101.102.200",
        "127.0.0.1",
    ] {
        assert_eq!(
            status.find_device_by_word(device_word),
            Err(TailscaleDeviceLookupError::NotFound),
            "{device_word}"
        );
    }
}

#[test]
fn a_name_or_an_address_of_this_machine_is_this_machine() {
    // Every other device has the `HostName` `desk`, and none of them is found.
    let status = build_status();

    for device_word in [
        "desk",
        "DESK.example-tailnet.ts.net.",
        "100.101.102.103",
        "::ffff:100.101.102.103",
    ] {
        assert_eq!(
            status.find_device_by_word(device_word),
            Err(TailscaleDeviceLookupError::ThisMachine),
            "{device_word}"
        );
    }
}

#[test]
fn a_device_of_another_owner_needs_its_whole_name() {
    let status = build_status();

    for device_word in ["tablet", "100.101.102.106"] {
        assert_eq!(
            find_node_id(&status, device_word),
            Err(vec!["nTABLET"]),
            "{device_word}"
        );
    }
    assert_eq!(
        find_node_id(&status, "tablet.other-tailnet.ts.net"),
        Ok("nTABLET")
    );
    assert_eq!(
        find_node_id(&status, "laptop.other-tailnet.ts.net"),
        Ok("nEVELAPTOP")
    );
}

#[test]
fn a_name_with_one_label_never_counts_as_a_whole_name() {
    let mut status_json = build_status_json();
    status_json["Peer"]["nodekey:03"]["DNSName"] = json!("tablet");

    let status = parse_status_json(&status_json).expect("the status is readable");

    assert_eq!(find_node_id(&status, "tablet"), Err(vec!["nTABLET"]));
}

#[test]
fn two_devices_of_one_owner_with_one_machine_name_need_their_whole_names() {
    let mut status_json = build_status_json();
    status_json["Peer"]["nodekey:06"] = build_device_json(
        "nSECONDLAPTOP",
        "laptop.third-tailnet.ts.net.",
        "100.101.102.109",
        BOB_USER_ID,
        &[],
    );

    let status = parse_status_json(&status_json).expect("the status is readable");

    assert_eq!(
        find_node_id(&status, "laptop"),
        Err(vec!["nLAPTOP", "nSECONDLAPTOP"])
    );
}

#[test]
fn two_tagged_devices_with_one_user_id_have_different_owners() {
    let status = build_status();
    let build_device = &status.other_devices[3];
    let backup_device = &status.other_devices[4];

    assert_eq!(build_device.owner_user_id, backup_device.owner_user_id);
    assert!(!build_device.has_same_owner_as(backup_device));

    let mut status_json = build_status_json();
    status_json["Self"]["UserID"] = json!(TAGGED_USER_ID);
    status_json["Self"]["Tags"] = json!(["tag:server"]);
    let tagged_status = parse_status_json(&status_json).expect("the status is readable");
    assert_eq!(find_node_id(&tagged_status, "build"), Err(vec!["nBUILD"]));
    assert_eq!(
        find_node_id(&tagged_status, "build.example-tailnet.ts.net"),
        Ok("nBUILD")
    );
}

#[test]
fn a_tag_on_one_device_alone_makes_the_owners_different() {
    let mut status_json = build_status_json();
    status_json["Peer"]["nodekey:01"]["Tags"] = json!(["tag:server"]);
    let status = parse_status_json(&status_json).expect("the status is readable");
    let laptop = &status.other_devices[0];

    assert!(!laptop.has_same_owner_as(&status.this_device));
    assert!(!status.this_device.has_same_owner_as(laptop));

    status_json["Peer"]["nodekey:01"]["Tags"] = json!([]);
    let status = parse_status_json(&status_json).expect("the status is readable");
    assert!(status.other_devices[0].has_same_owner_as(&status.this_device));
}

#[test]
fn two_devices_with_no_owner_have_different_owners() {
    let mut status_json = build_status_json();
    status_json["Self"]["UserID"] = json!(0);
    status_json["Peer"]["nodekey:01"]["UserID"] = json!(0);

    let status = parse_status_json(&status_json).expect("the status is readable");

    assert!(!status.other_devices[0].has_same_owner_as(&status.this_device));
}

#[test]
fn a_device_with_a_refused_name_is_found_by_its_address_alone() {
    for refused_name in [
        "",
        ".",
        "phone\u{202e}.example-tailnet.ts.net.",
        "my phone.",
    ] {
        let mut status_json = build_status_json();
        status_json["Peer"]["nodekey:01"]["DNSName"] = json!(refused_name);

        let status = parse_status_json(&status_json).expect("the status is readable");

        assert_eq!(status.other_devices[0].dns_name, None, "{refused_name:?}");
        assert_eq!(status.other_devices[0].get_machine_name(), None);
        assert_eq!(find_node_id(&status, "100.101.102.104"), Ok("nLAPTOP"));
        assert_eq!(
            status.find_device_by_word("phone"),
            Err(TailscaleDeviceLookupError::NotFound)
        );
    }
}

#[test]
fn an_address_finds_the_other_device_that_holds_it() {
    let mut status_json = build_status_json();
    status_json["Peer"]["nodekey:01"]["TailscaleIPs"] =
        json!(["100.101.102.104", "fd7a:115c:a1e0::104"]);
    let status = parse_status_json(&status_json).expect("the status is readable");

    for (address_text, node_id) in [
        ("100.101.102.104", Some("nLAPTOP")),
        ("fd7a:115c:a1e0::104", Some("nLAPTOP")),
        ("::ffff:100.101.102.105", Some("nEVELAPTOP")),
        ("100.101.102.103", None),
        ("127.0.0.1", None),
        ("fd7a:115c:a1e0::105", None),
    ] {
        let ip_address = address_text.parse().expect("the text is an address");
        assert_eq!(
            status
                .find_device_by_address(ip_address)
                .map(|device| device.node_id.as_str()),
            node_id,
            "{address_text}"
        );
    }
}

#[test]
fn a_saved_host_finds_a_device_of_any_owner_by_address_and_of_the_same_owner_by_machine_name() {
    let status = build_status();
    let find_node_id_by_host = |host_text: &str| {
        status
            .find_device_by_host(host_text)
            .map(|device| device.node_id.as_str())
    };

    for (host_text, expected_node_id) in [
        ("100.101.102.104", Some("nLAPTOP")),
        ("100.101.102.106", Some("nTABLET")),
        ("tablet.other-tailnet.ts.net", Some("nTABLET")),
        ("laptop", Some("nLAPTOP")),
        ("tablet", None),
        ("desk", None),
        ("100.101.102.103", None),
        ("192.0.2.20", None),
        ("laptop.local", None),
    ] {
        assert_eq!(
            find_node_id_by_host(host_text),
            expected_node_id,
            "{host_text}"
        );
    }
}

#[test]
fn a_device_has_its_short_name_on_a_device_of_its_owner_and_its_whole_name_elsewhere() {
    let status = build_status();
    let find_device = |device_word: &str| {
        status
            .find_device_by_word(device_word)
            .expect("the device is there")
    };

    assert_eq!(
        status
            .this_device
            .find_name_on_device(find_device("laptop")),
        Some("desk")
    );
    for device_word in [
        "tablet.other-tailnet.ts.net",
        "build.example-tailnet.ts.net",
    ] {
        assert_eq!(
            status
                .this_device
                .find_name_on_device(find_device(device_word)),
            Some("desk.example-tailnet.ts.net"),
            "{device_word}"
        );
    }
}

#[test]
fn the_status_command_asks_for_json_and_opens_no_window() {
    let status_command = build_status_command("tailscale");

    assert_eq!(status_command.get_program(), "tailscale");
    assert_eq!(
        status_command.get_args().collect::<Vec<_>>(),
        ["status", "--json"]
    );
    assert_eq!(
        status_command.get_envs().collect::<Vec<_>>(),
        [("TAILSCALE_BE_CLI".as_ref(), Some("1".as_ref()))]
    );
}

#[test]
fn a_program_that_prints_a_status_gives_that_status() {
    let test_directory = tempfile::tempdir().expect("a test directory");
    let status_path = test_directory.path().join("status.json");
    std::fs::write(&status_path, build_status_json().to_string()).expect("the status is written");

    assert_eq!(
        read_status_of_command(
            build_print_command(&status_path),
            Instant::now() + Duration::from_secs(20)
        ),
        Ok(build_status())
    );
}

#[test]
fn a_machine_with_no_tailscale_program_is_not_installed() {
    assert_eq!(
        read_status_in_turn(
            &Mutex::new(()),
            &["koshi-no-such-tailscale", "koshi-no-second-tailscale"],
            Instant::now() + Duration::from_secs(20),
        ),
        Err(TailscaleStatusError::NotInstalled)
    );
}

#[test]
fn a_read_that_waited_until_its_deadline_for_another_read_runs_no_program() {
    let status_read_turn = Mutex::new(());
    let other_read_guard = status_read_turn.lock().expect("a free turn");
    let deadline = Instant::now() + Duration::from_millis(200);
    std::thread::scope(|scope| {
        // A read that reaches the program gives `NotInstalled`.
        let waiting_read = scope.spawn(|| {
            read_status_in_turn(&status_read_turn, &["koshi-no-such-tailscale"], deadline)
        });
        std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
        drop(other_read_guard);

        assert_eq!(
            waiting_read.join().expect("the read ends"),
            Err(TailscaleStatusError::TimedOut)
        );
    });
}

#[cfg(unix)]
#[test]
fn a_program_that_exists_is_tried_after_one_that_does_not() {
    // `false` exits with 1 for every argument.
    assert_eq!(
        read_status_in_turn(
            &Mutex::new(()),
            &["koshi-no-such-tailscale", "false"],
            Instant::now() + Duration::from_secs(20),
        ),
        Err(TailscaleStatusError::Failed {
            error_detail: "tailscale ended with exit status: 1".to_string()
        })
    );
}

#[cfg(unix)]
#[test]
fn a_program_that_fails_is_slow_or_prints_too_much_has_its_own_error() {
    let read_status_of_script = |script_text: &str, timeout: Duration| {
        let mut script_command = Command::new("/bin/sh");
        script_command.args(["-c", script_text]);
        read_status_of_command(script_command, Instant::now() + timeout)
    };

    // Neither what the program printed nor its standard error is in the error.
    assert_eq!(
        read_status_of_script(
            "echo bob@example.com; echo bob@example.com >&2; exit 1",
            Duration::from_secs(20)
        ),
        Err(TailscaleStatusError::Failed {
            error_detail: "tailscale ended with exit status: 1".to_string()
        })
    );
    assert_eq!(
        read_status_of_script("exec sleep 30", Duration::from_millis(300)),
        Err(TailscaleStatusError::TimedOut)
    );
    assert_eq!(
        read_status_of_script("exec yes", Duration::from_secs(60)),
        Err(TailscaleStatusError::OutputTooLarge)
    );
}

#[test]
fn each_status_error_says_what_is_wrong() {
    for (status_error, error_text) in [
        (
            TailscaleStatusError::NotInstalled,
            "Tailscale is not installed",
        ),
        (TailscaleStatusError::NotRunning, "Tailscale is not running"),
        (
            TailscaleStatusError::TimedOut,
            "Tailscale did not give its status within 5 seconds",
        ),
        (
            TailscaleStatusError::OutputTooLarge,
            "the status of Tailscale is larger than 64 MiB",
        ),
        (
            TailscaleStatusError::Failed {
                error_detail: "tailscale ended with exit status: 1".to_string(),
            },
            "Tailscale gave no status (tailscale ended with exit status: 1); check that it is \
             running",
        ),
        (
            build_unreadable_error(),
            "koshi cannot read the status of Tailscale 1.90.1-tabc",
        ),
        (
            TailscaleStatusError::Unreadable {
                tailscale_version: None,
            },
            "koshi cannot read the status of Tailscale",
        ),
    ] {
        assert_eq!(status_error.to_string(), error_text);
    }
}
