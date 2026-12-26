//! The `tailscale` that koshi runs in a test: a stand-in, compiled once for each
//! test binary, which prints the status that the test wrote under a test home.

use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use koshi_test_support::fixtures::count_program_runs;
use serde_json::{json, Value};

use super::{build_koshi_command_under_home, KoshiRunOutput};

/// The `UserID` of `bob@example.com`.
pub const BOB_USER_ID: i64 = 11;

/// The `UserID` of `eve@example.com`.
pub const EVE_USER_ID: i64 = 22;

/// The folder that holds the stand-in `tailscale`, compiled once for all tests of
/// one test binary.
fn get_tailscale_program_directory() -> &'static Path {
    static PROGRAM_DIRECTORY: OnceLock<PathBuf> = OnceLock::new();
    PROGRAM_DIRECTORY.get_or_init(|| {
        let program_directory = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(concat!("fake-tailscale-", env!("CARGO_CRATE_NAME")));
        std::fs::create_dir_all(&program_directory).expect("the program folder is made");
        let compile_status = Command::new("rustc")
            .args(["--edition", "2021", "-o"])
            .arg(program_directory.join(format!("tailscale{}", std::env::consts::EXE_SUFFIX)))
            .arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/stand_ins/fake_tailscale.rs"))
            .status()
            .expect("rustc runs");
        assert!(compile_status.success(), "the stand-in compiles");
        program_directory
    })
}

/// The `PATH` of this test with the stand-in `tailscale` first on it.
#[must_use]
pub fn build_tailscale_search_path() -> std::ffi::OsString {
    let test_search_path = std::env::var_os("PATH").expect("the test has a PATH");
    let program_directories = std::iter::once(get_tailscale_program_directory().to_path_buf())
        .chain(std::env::split_paths(&test_search_path));
    std::env::join_paths(program_directories).expect("no folder holds the separator")
}

/// The environment variable that names the test home to the stand-in.
pub const TAILSCALE_DIRECTORY_VARIABLE_NAME: &str = "KOSHI_TEST_TAILSCALE_DIRECTORY";

/// Run `koshi <arguments>` under `home_directory`, with the stand-in `tailscale`
/// first on `PATH`. A router that this run starts keeps that `PATH`.
pub fn run_koshi_with_tailscale(home_directory: &Path, arguments: &[&str]) -> KoshiRunOutput {
    let process_output = build_koshi_command_under_home(home_directory)
        .env("PATH", build_tailscale_search_path())
        .env(TAILSCALE_DIRECTORY_VARIABLE_NAME, home_directory)
        .args(arguments)
        .output()
        .expect("run koshi");
    KoshiRunOutput {
        standard_output: String::from_utf8(process_output.stdout).expect("UTF-8 stdout"),
        standard_error: String::from_utf8(process_output.stderr).expect("UTF-8 stderr"),
        exit_code: process_output.status.code(),
    }
}

/// One device as Tailscale writes it.
#[must_use]
pub fn build_device_json(
    node_id: &str,
    dns_name: &str,
    ip_address: Ipv4Addr,
    owner_user_id: i64,
) -> Value {
    json!({
        "ID": node_id,
        "DNSName": dns_name,
        "TailscaleIPs": [ip_address],
        "UserID": owner_user_id,
    })
}

/// Write the status that the stand-in prints for koshi under `home_directory`:
/// Tailscale is in `backend_state`, on `this_device`, with `other_device` in the
/// tailnet.
pub fn write_tailscale_status(
    home_directory: &Path,
    backend_state: &str,
    this_device: &Value,
    other_device: &Value,
) {
    let status_json = json!({
        "Version": "1.90.1",
        "TUN": true,
        "BackendState": backend_state,
        "Self": this_device,
        "Peer": { "nodekey:01": other_device },
        "User": {
            "11": { "ID": BOB_USER_ID, "LoginName": "bob@example.com" },
            "22": { "ID": EVE_USER_ID, "LoginName": "eve@example.com" },
        },
    });
    std::fs::write(
        home_directory.join("tailscale-status.json"),
        status_json.to_string(),
    )
    .expect("the status is written");
}

/// How many times koshi under `home_directory` ran the stand-in `tailscale`.
#[must_use]
pub fn count_tailscale_runs(home_directory: &Path) -> usize {
    count_program_runs(&home_directory.join("tailscale-runs.txt"))
}
