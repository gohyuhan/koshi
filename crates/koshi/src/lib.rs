//! `koshi` — the command-line program: the grammar a person types, the
//! startup mode it picks, and the answers it prints.
//!
//! What it owns is the surface a person touches. Everything behind that
//! surface belongs to a crate below it, and this one calls into them:
//!
//! - [`koshi_link`] reads the config files, finds a running koshi, and talks
//!   to it. Shared with every other koshi program.
//! - [`koshi_daemon`] holds the three processes that run with no terminal —
//!   the router, a session server, and a pane supervisor. The binary starts one
//!   of them when it is given that subcommand, and never otherwise.
//! - [`koshi_client`] holds the viewer: one attached terminal's own state, the
//!   loop that drives it, and the terminal I/O under it.
//!
//! So a verb typed at a shell is parsed here, resolved to a target here, sent
//! through `koshi-link`, and printed here. Nothing in this crate serves a
//! socket or owns a pane.

/// Command-line grammar: root parser, root flags, subcommand tree.
pub mod cli;

/// The stand-in viewer and clipboard tools: koshi run as `xdg-open`, `open`,
/// `pbcopy`, `xclip`, `xsel` or `wl-copy` inside a pane.
#[cfg(unix)]
pub mod viewer_tool;

/// `koshi open`: check the targets and ask the pane's session to open them on
/// the pane's receiving terminal.
pub mod viewer_open;

/// `koshi paste`: ask the pane's receiving terminal to read its clipboard, then
/// print the text.
pub mod paste;

/// Local config path, explanation, validation, and migration commands.
pub mod config_command;

/// The `koshi doctor` checks: this machine's config, shell, terminal,
/// directories, and what its sessions are reachable through.
pub mod doctor;

/// Reading a yes-or-no answer from the terminal koshi was typed in.
mod prompt;

/// The offline keymap view served by the `koshi keys` queries: the user's
/// keybinding file folded onto the built-in defaults, conflict-checked and
/// merged.
pub mod keymap;

/// Table and JSON rendering for discovery query answers, action-registry
/// introspection, keymap introspection, the `debug` dumps, and the version
/// answers.
pub mod output;

/// Process-level session commands that work without an attached pane.
pub mod session_control;

/// Ending one session for `kill-session`: `Quit` first, then the operating
/// system for a session process that keeps running.
pub mod session_end;

/// The `koshi download` and `koshi upload` commands: copy files between
/// this machine and a session's machine.
pub mod file_transfer;

/// The `koshi folder` command: mount or unmount a saved server's session
/// folder.
pub mod folder_cmd;

/// The `koshi forward` commands: specs, `list`, `close` and `open`, in a
/// pane through the terminal that last typed there or in a shell through this
/// process.
pub mod forward_cmd;

/// The `koshi invite` command: print one code that lets one device in, cancel
/// the codes that no device has used, and list and stop the grants.
pub mod invite;

/// The `koshi join --invite` command: take the code of `koshi invite` on another
/// machine, save that machine, and open its sessions.
pub mod join;

/// The `koshi remote` commands: change, list and forget the servers this
/// machine has saved.
pub mod remote_cmd;

/// The remote access of this machine: the port other machines connect to, and
/// the grants that let them in.
mod remote_access;

/// Which running session a command goes to: in-session fast path, explicit
/// `--session`/`--tab`/`--pane`/`--client` targets, and the count rule.
pub mod targeting;

/// `koshi update` and `koshi restart-servers`: install a newer koshi release
/// the way this koshi was installed, and restart the running servers into the
/// koshi program on disk.
pub mod updater;

/// Which koshi build is running: this program, and each koshi server.
pub mod version;
