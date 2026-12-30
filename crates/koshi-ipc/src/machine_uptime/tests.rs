//! Tests for the machine uptime: its wire form, and that it counts on.

use super::*;

use std::time::Duration;

#[test]
fn a_machine_uptime_travels_as_its_milliseconds() {
    assert_eq!(
        serde_json::to_string(&MachineUptime::from_millis(3_605_000)).expect("a number encodes"),
        "3605000"
    );
    assert_eq!(
        serde_json::from_str::<MachineUptime>("3605000").expect("a number decodes"),
        MachineUptime::from_millis(3_605_000)
    );
}

#[test]
fn a_later_read_counts_the_time_between() {
    let first_uptime = MachineUptime::read().expect("the system gives the uptime");
    std::thread::sleep(Duration::from_millis(60));
    let second_uptime = MachineUptime::read().expect("the system gives the uptime");

    let counted_ms = second_uptime.get_millis() - first_uptime.get_millis();
    assert!(
        (40..10_000).contains(&counted_ms),
        "60 ms of sleep counted as {counted_ms} ms"
    );
}
