//! `koshi-daemon` — the koshi processes that run with no terminal of their
//! own.
//!
//! Three of them, each owning one thing and nothing else:
//!
//! - [`router`] — one per user. It owns the list of running sessions, starts
//!   and reaps one session server per session, and tells a caller where to
//!   reach one. No pane traffic passes through it.
//! - [`session_server`] — one per session. It owns that session's panes and
//!   their child processes, and answers that session's control socket.
//! - [`pty_supervisor`] — the process holding a session's panes on Windows,
//!   where a pseudoconsole cannot be handed to another process. It outlives a
//!   session server that replaces its own image.
//!
//! Every one of them is a subcommand of the `koshi` binary, started by the
//! process above it: a caller starts the router, the router starts a session
//! server, and a session server starts its supervisor. None of them is ever
//! typed by a person.
//!
//! What they share with the command-line program — reading the config files,
//! finding a running koshi, talking to it — is [`koshi_link`], below this
//! crate. What they serve on their sockets is [`koshi_ipc`].

/// The environment of a login on this machine, and the program that writes its
/// own environment for it.
pub mod login_environment;

/// The router that starts with the machine: what `koshi serve-router
/// --autostart` runs.
pub mod autostart;

/// The signal mask a serving thread runs under, and listing and reaping the
/// children of this process, on Unix.
#[cfg(unix)]
pub(crate) mod process;

/// The process holding one session's panes: it opens and closes every pane's
/// terminal, and outlives a session server that replaces its own image.
pub mod pty_supervisor;

/// The router side of a forward connection: the away registry and the
/// end a stream connects to.
pub(crate) mod forward_service;

/// The call server of a file service connection: the read calls this
/// machine's router serves on call streams.
pub(crate) mod file_service;

/// The TLS port this machine serves remote clients on: the router opens it,
/// admits a caller by the secret it presents, and carries that caller's bytes
/// to and from one session server.
pub(crate) mod remote_listener;

/// Running one request of a command typed with `--remote` on another machine:
/// pick the session among the ones the caller's grant reaches, and answer.
mod remote_request;

/// The router process: it owns the list of running sessions, starts and
/// reaps one session server per session, and tells callers where to reach
/// them.
pub mod router;
/// Starting the router again when it ends while a session runs.
mod router_watch;

/// The thread that holds the runtime files of the router and of a session
/// server: a shared lock on their folders, and an access time 30 days ahead
/// of the clock on each file.
#[cfg(unix)]
pub(crate) mod runtime_file_keeper;

/// The viewer-side state of one session folder: its state
/// folder, shared connection, kept entries and range cache.
pub mod session_folder;
/// The Linux FUSE file system over one session folder.
#[cfg(target_os = "linux")]
pub mod session_folder_fuse;

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod session_folder_change_replay;
/// The threads that run the changes of a mounted session folder.
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
mod session_folder_change_threads;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub mod session_folder_mount;
/// The koshi session folder mounts in the text of the macOS mount table.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod session_folder_mount_table;
/// The macOS NFSv3 file system over one session folder.
#[cfg(target_os = "macos")]
pub mod session_folder_nfs;
/// The NFSv3 protocol over one session folder.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
mod session_folder_nfs_rpc;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) mod session_folder_service;

/// The per-session server process: one session's panes and PTYs, served
/// headlessly over that session's control socket.
pub mod session_server;

/// The invite that Tailscale carries: which device a person named, which device
/// a connection comes from, and the code that the device collects.
pub(crate) mod tailscale_invite;

/// The router's deletion of old uploads from the uploads folder of this
/// machine.
pub(crate) mod upload_cleanup;
