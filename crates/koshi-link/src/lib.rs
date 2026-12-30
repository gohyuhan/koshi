//! `koshi-link` — what every koshi program needs before and around its real
//! job: read the config files, learn whether it is running inside a session,
//! reach a running koshi, and name what went wrong.
//!
//! Both kinds of koshi program sit on this crate. The command-line program
//! reads a config, finds the session a verb is aimed at, and submits it. A
//! server process reads the same config at startup and asks the router where
//! its neighbors are.
//!
//! Two halves:
//!
//! - **The files.** [`config`] reads `koshi.kdl`, the theme, the keybindings
//!   and the profiles off disk into the override layers and the admission
//!   policy `koshi-runtime` takes. Parsing them is [`koshi_config`]'s job;
//!   this half is the reading. [`config_watch`] reads the files again each
//!   time one changes.
//! - **The sockets.** [`ipc_client`] talks to one session on its own control
//!   socket, [`router_client`] talks to the router on the router's, and
//!   [`talk`] holds the parts of an exchange that are the same for either
//!   peer. [`remote_client`] talks to another machine over TLS, on the
//!   address that machine listens on. [`discovery`] asks every session this
//!   machine advertises to describe itself and turns the answers into listing
//!   rows. [`in_session`] answers whether this program is running inside a
//!   pane, from the `KOSHI_*` variables the pane's shell was given.
//!   [`rejoin_claim`] reads the client a `koshi join` started by another
//!   koshi build asks its session to hand back.
//!   [`server_build`] reads which koshi a server runs from the program file
//!   it wrote, and names what to do when that server refuses this build.
//!   [`router_ends`] counts the ends of the router, and holds the lock under
//!   which one process starts a router in its place.
//!   [`targeting`] picks the session a command goes to over the census
//!   [`discovery`] gives, [`session_end`] ends one session with every process
//!   under it, and [`server_versions`] asks each koshi server for its build.
//!   [`progress_line`] draws one line on stderr that names what a command
//!   waits for.
//!
//! [`error`] is the failure both halves report, and the one a koshi program
//! turns into an exit code. On Unix, `process` replaces the running koshi
//! program with another program. On macOS, `folder_watcher` reports the changes
//! of single folders, and `stored_name` reads the name that a folder stores.

pub mod config;
pub mod config_watch;
pub mod discovery;
pub mod download_offer_client;
pub mod download_receiver;
mod environment_variable;
pub mod error;
/// The viewer side of a file service connection: dial it, make calls
/// on it, open its watch stream, and close it.
pub mod file_service_client;
#[cfg(target_os = "macos")]
pub mod folder_watcher;
/// The viewer side of a forward connection: dial it, open streams on it,
/// and return on it after a dropped link.
pub mod forward_client;
pub mod in_session;
pub mod ipc_client;
mod link_address_watch;
#[cfg(unix)]
pub mod process;
pub mod progress_line;
pub mod rejoin_claim;
pub mod remote_client;
pub mod router_client;
pub mod router_ends;
pub mod server_build;
pub mod server_versions;
pub mod session_end;
#[cfg(target_os = "macos")]
pub mod stored_name;
pub mod talk;
pub mod targeting;
pub mod upload_sender;
