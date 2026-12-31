//! A process that ends while threads of it make random bytes.

use std::process::Command;
use std::time::Duration;

use rustls::crypto::aws_lc_rs::default_provider;

/// Set for the process that ends itself.
const IS_ENDING_PROCESS_VARIABLE: &str = "KOSHI_TEST_IS_ENDING_PROCESS";

const RANDOM_THREAD_COUNT: usize = 4;

/// A new thread makes its own random generator on its first random bytes, as the
/// thread of a TLS handshake does.
#[test]
fn a_process_keeps_its_exit_code_while_threads_make_random_generators() {
    if std::env::var_os(IS_ENDING_PROCESS_VARIABLE).is_some() {
        let secure_random = default_provider().secure_random;
        for _ in 0..RANDOM_THREAD_COUNT {
            std::thread::spawn(move || loop {
                let _ = std::thread::spawn(move || secure_random.fill(&mut [0; 32])).join();
            });
        }
        std::thread::sleep(Duration::from_millis(50));
        koshi_host::process_end::end_process(3);
    }

    for _ in 0..20 {
        let ended_process =
            Command::new(std::env::current_exe().expect("the test binary has a path"))
                .args([
                    "--exact",
                    "a_process_keeps_its_exit_code_while_threads_make_random_generators",
                ])
                .env(IS_ENDING_PROCESS_VARIABLE, "1")
                .output()
                .expect("the process starts");
        assert_eq!(ended_process.status.code(), Some(3), "{ended_process:?}");
    }
}
