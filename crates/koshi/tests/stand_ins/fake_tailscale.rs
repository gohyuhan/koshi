//! A stand-in for the `tailscale` program: prints the status that a test wrote.
//!
//! `KOSHI_TEST_TAILSCALE_DIRECTORY` names the directory of the test. Each run adds
//! the line `run` to `tailscale-runs.txt` there, waits while `tailscale-hold`
//! exists, then prints `tailscale-status.json`.

use std::io::Write;
use std::path::PathBuf;

fn main() {
    let test_directory = PathBuf::from(
        std::env::var_os("KOSHI_TEST_TAILSCALE_DIRECTORY").expect("the test names its directory"),
    );
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(test_directory.join("tailscale-runs.txt"))
        .and_then(|mut run_log| run_log.write_all(b"run\n"))
        .expect("the run is logged");
    while test_directory.join("tailscale-hold").exists() {
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let status_bytes =
        std::fs::read(test_directory.join("tailscale-status.json")).expect("the status reads");
    std::io::stdout()
        .write_all(&status_bytes)
        .expect("the status is printed");
}
