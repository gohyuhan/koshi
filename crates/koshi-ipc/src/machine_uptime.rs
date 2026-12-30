//! The time since this machine started, the time that it sleeps included.

use serde::{Deserialize, Serialize};

/// The milliseconds since a machine started. The count goes on while the
/// machine sleeps, and a change of the wall clock does not move it. Two reads
/// in two processes of one machine count from the same start.
///
/// Example: a laptop reads `5000`, sleeps for one hour, and reads `3605000`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MachineUptime(u64);

impl MachineUptime {
    /// The uptime of `uptime_ms` milliseconds.
    #[must_use]
    pub const fn from_millis(uptime_ms: u64) -> Self {
        MachineUptime(uptime_ms)
    }

    /// The uptime in milliseconds.
    #[must_use]
    pub const fn get_millis(self) -> u64 {
        self.0
    }

    /// The uptime of this machine now, or `None` when the system does not give
    /// it. Reads `CLOCK_BOOTTIME` on Linux and `CLOCK_MONOTONIC` on macOS.
    #[cfg(unix)]
    #[must_use]
    pub fn read() -> Option<Self> {
        #[cfg(target_os = "macos")]
        const SLEEP_COUNTING_CLOCK: libc::clockid_t = libc::CLOCK_MONOTONIC;
        #[cfg(not(target_os = "macos"))]
        const SLEEP_COUNTING_CLOCK: libc::clockid_t = libc::CLOCK_BOOTTIME;
        let mut clock_time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `clock_time` is a valid `timespec` that the call writes.
        if unsafe { libc::clock_gettime(SLEEP_COUNTING_CLOCK, &mut clock_time) } != 0 {
            return None;
        }
        let whole_seconds = u64::try_from(clock_time.tv_sec).ok()?;
        let nanoseconds = u64::try_from(clock_time.tv_nsec).ok()?;
        Some(MachineUptime(
            whole_seconds * 1000 + nanoseconds / 1_000_000,
        ))
    }

    /// The uptime of this machine now, as `GetTickCount64` gives it. The system
    /// gives it in steps of 10 to 16 milliseconds. Never `None`.
    #[cfg(windows)]
    #[must_use]
    pub fn read() -> Option<Self> {
        // SAFETY: the call takes no argument and only reads a counter.
        Some(MachineUptime(unsafe {
            windows_sys::Win32::System::SystemInformation::GetTickCount64()
        }))
    }
}

#[cfg(test)]
mod tests;
