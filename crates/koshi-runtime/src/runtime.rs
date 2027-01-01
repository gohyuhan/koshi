//! The server's internal machinery: local-session bootstrap (genesis), the
//! `KOSHI_*` environment a spawned pane's child gets, the loop-facing driver
//! surface, command dispatch, the event inbox, the event fan-out bus, each
//! attached client's delivery queue, outer-input routing, mouse handling,
//! highlight upkeep, clipboard writes, PTY (pseudo-terminal, a child process's
//! terminal connection) forwarding and output handling, pane attention, config reload
//! transactions, render scheduling, the saved views a detached client can take
//! back, the join and leave notices, the panes other clients' input reached
//! that a subscriber's frames must show, per-client scrollback scrolling, staged
//! shutdown, the render-snapshot builder, the wire-frame builder, the painted-update sender and receiver, the
//! discovery-overview builder, the layout-dump builder, and event transactions.
//! The [`Server`](crate::server::Server) type these modules extend lives in
//! [`crate::server`].

pub(crate) mod attention;
pub mod bootstrap;
pub mod bus;
pub mod clipboard;
pub mod command;
pub mod delivery_queue;
pub mod discovery;
pub mod driver;
pub mod event;
pub mod frame;
pub mod input;
pub(crate) mod input_sequence;
pub mod layout;
pub mod mouse;
pub(crate) mod notification_relay;
pub mod painted_update;
pub(crate) mod pane_label;
pub mod peer_input;
pub(crate) mod placement_preview;
pub(crate) mod presence_notice;
pub(crate) mod program_status;
pub mod pty_inbox;
pub mod pty_output;
pub mod reload;
pub(crate) mod render_schedule;
pub mod saved_view;
pub mod scroll;
pub mod selection;
pub mod shutdown;
pub mod snapshot;
pub(crate) mod spawn_env;
pub(crate) mod transaction;

#[cfg(test)]
mod tests;
