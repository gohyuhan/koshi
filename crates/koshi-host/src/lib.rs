//! What koshi reads from the machine it runs on, the processes it starts there,
//! and the signals it sends to the processes running there.
//!
//! [`address_watch`] follows one network address and tells when it changes.
//! [`process_tree`] reads the running processes and stops them.
//! [`host_addresses`] reads the network addresses another machine can connect
//! to. [`process_end`] ends this process. [`program_path`] reads the path of the koshi program this process runs.
//! [`detached_process`] sets a command to start a process that outlives this
//! one. [`viewer_tools`] names the viewer tools that koshi stands in for
//! inside a pane. [`clipboard_reader`] reads the clipboard; on macOS,
//! `clipboard_writer` writes it. [`tailscale_status`] reads which devices the
//! Tailscale of this machine knows. [`open_file_limit`] raises the number of files
//! this process may hold open. On Unix, `execute_permission` asks the kernel whether this
//! user may run a file. On Windows, `standard_handles` keeps the standard
//! handles of this process from passing to a child process by inheritance.

pub mod address_watch;
pub mod clipboard_reader;
#[cfg(unix)]
pub mod clipboard_tool;
#[cfg(target_os = "macos")]
pub mod clipboard_writer;
pub mod detached_process;
#[cfg(unix)]
pub mod execute_permission;
pub mod host_addresses;
pub mod open_file_limit;
pub mod process_end;
pub mod process_tree;
pub mod program_path;
pub mod socket_table;
#[cfg(windows)]
pub mod standard_handles;
pub mod tailscale_status;
mod tool_run;
pub mod viewer_opener;
pub mod viewer_tools;
