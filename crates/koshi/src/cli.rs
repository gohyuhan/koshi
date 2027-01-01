//! Command-line grammar for the `koshi` binary: the root parser and the
//! subcommand tree.
//!
//! A bare `koshi` launches the interactive app: it spawns a new session and
//! attaches this terminal to it. The root `--headless` flag spawns the session
//! and attaches nothing. Every verb is a subcommand, `join` and `detach`
//! included. The root `--remote` flag reaches every subcommand and names the
//! machine that invocation runs against. Parsing yields typed values only; no
//! command here talks to a runtime.
//!
//! Action subcommands carry typed arguments and map to the core command vocabulary through
//! [`CliCommand::build_action_command`](crate::cli::CliCommand::build_action_command), which pairs
//! each with its `core:` action reference. Entity ids are parsed at this boundary: a flag accepts
//! the id exactly as koshi prints it (`pane-<uuid>`) or as a bare UUID. A session or tab argument
//! accepts the display name too: a value that reads as an id (`session-<uuid>`, `tab-<uuid>`, or a
//! bare UUID) is that id, anything else is a name.

use std::collections::BTreeMap;
use std::num::NonZeroU16;
use std::path::PathBuf;
use std::time::Duration;

use clap::builder::PossibleValuesParser;
use clap::{Parser, Subcommand, ValueEnum};
use koshi_core::action::ActionReference;
use koshi_core::client::sanitize_client_label;
use koshi_core::command::{
    CloseFloatingPaneArgs, ClosePaneArgs, CloseTabArgs, Command, DetachArgs, DockDestination,
    DockFloatingPaneArgs, FocusPaneArgs, FocusTabArgs, FocusTarget, LockModeArgs,
    MoveFloatingPaneArgs, MovePaneArgs, MoveTabArgs, NewPaneArgs, NewPanePlacement, NewTabArgs,
    PanePlacementTarget, PlacePaneArgs, QuitArgs, ResizePaneArgs, ScrollPaneArgs,
    SetAllFloatingPanesMinimizedArgs, SetFloatingPaneMinimizedArgs, SetFloatingPanePinnedArgs,
    SwitchSessionArgs, TabTarget, TiledPlacementTarget, ToggleLockModeArgs,
    TogglePaneFullscreenArgs, WriteToPaneArgs,
};
use koshi_core::command_target::{SessionReference, SessionRequest, SessionTarget, TabReference};
use koshi_core::event::{RejectReason, SEVERAL_CLIENTS_ATTACHED_HELP};
use koshi_core::geometry::{
    AxisPercent, Direction, FloatingPaneDimension, FloatingPaneSize, Point,
};
use koshi_core::ids::{
    parse_owned_session_id, parse_prefixed_uuid, ClientId, OwnedSessionId, PaneId, SessionId, TabId,
};
use koshi_core::lock::LockMode;
use koshi_core::process::{ShellKind, SpawnSpec};
use koshi_core::registry::ActionRegistry;
use koshi_core::resolve::{resolve_action_with_scroll_line_count, DispatchPlan, ResolveError};
use koshi_ipc::protocol::ConnectionToken;
use koshi_ipc::remote_tokens::{MAX_TOKEN_LIFETIME_DURATION, TOKEN_LIFETIME_TOO_LONG_MESSAGE};
use koshi_link::error::CliError;

/// A parsed `koshi` invocation.
#[derive(Debug, PartialEq, Eq, Parser)]
#[command(
    name = "koshi",
    version,
    about = "A tiling terminal multiplexer",
    args_conflicts_with_subcommands = true
)]
pub struct Cli {
    /// Create a session, print its id, and return to the shell with nothing
    /// attached. With `--remote`, create it on that machine.
    #[arg(long = "headless")]
    pub is_headless: bool,

    /// Let the other users of this machine reach the session this command
    /// creates, whatever `koshi.kdl` says. Only with `--headless`. macOS and
    /// Linux only: refused on Windows.
    #[arg(long = "allow-other-users", requires = "is_headless")]
    pub should_allow_other_users: bool,

    /// Launch with a named profile: read `profile/<name>.kdl` from the config
    /// directory and open its tabs and panes instead of a single shell. With
    /// `--remote`, the profile is read on that machine.
    #[arg(long = "profile", value_name = "NAME")]
    pub profile_name: Option<String>,

    /// Run this invocation against the machine SERVER names — the name it was
    /// saved under, or the `host:port` it listens on — instead of this one. With
    /// no command, start a session there.
    #[arg(
        long = "remote",
        global = true,
        value_name = "SERVER",
        display_order = 997
    )]
    pub remote_server_reference: Option<String>,

    /// The verb to run; absent on the bare interactive launch.
    #[command(subcommand)]
    pub command: Option<CliCommand>,
}

impl Cli {
    /// True for the bare `koshi` invocation — no subcommand, no `--headless`
    /// and no `--remote` — which launches the interactive app.
    #[must_use]
    pub fn is_interactive_launch(&self) -> bool {
        !self.is_headless && self.command.is_none() && self.remote_server_reference.is_none()
    }
}

/// A split or resize direction as typed on the command line. Converts to the
/// core [`Direction`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum DirectionArgument {
    /// Rightward.
    Right,
    /// Downward.
    Down,
    /// Leftward.
    Left,
    /// Upward.
    Up,
}

impl From<DirectionArgument> for Direction {
    fn from(direction_argument: DirectionArgument) -> Direction {
        match direction_argument {
            DirectionArgument::Right => Direction::Right,
            DirectionArgument::Down => Direction::Down,
            DirectionArgument::Left => Direction::Left,
            DirectionArgument::Up => Direction::Up,
        }
    }
}

/// Parse a session argument: `<user id>/<session id>` for a value with a `/`,
/// read by [`parse_owned_session_id`], an id when the value reads as one, else
/// a display name. An empty value is `Err("expected a session id or name")`,
/// and a value with a `/` that is not that form is the error
/// [`parse_owned_session_id`] gives.
pub fn parse_session_reference(session_argument: &str) -> Result<SessionReference, String> {
    if session_argument.is_empty() {
        return Err("expected a session id or name".to_string());
    }
    if let Some(owned_session_id) = parse_owned_session_id(session_argument)? {
        return Ok(SessionReference::OwnedSessionId(owned_session_id));
    }
    Ok(match parse_prefixed_uuid(session_argument, "session") {
        Ok(uuid) => SessionReference::SessionId(SessionId::from_uuid(uuid)),
        Err(_) => SessionReference::SessionName(session_argument.to_string()),
    })
}

/// How long a device keeps access when `koshi invite` gets no `--expires`.
const DEFAULT_GRANT_EXPIRY_ARGUMENT: &str = "24h";

/// How long a granted token works, counted from the moment the grant is made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expiry {
    /// The token stops working this long after it is granted.
    After(Duration),
    /// The token never stops working on its own.
    Never,
}

/// Parse a duration argument: a decimal count followed by one unit character —
/// `s` seconds, `m` minutes, `h` hours, `d` days. `30s` is thirty seconds. The
/// count is ASCII digits, with one leading `+` allowed.
///
/// `expected_error_message` is reported for a value that is not a count and a
/// unit: an empty value, a unit character that is none of the four, and a
/// count that is not ASCII digits. `too_long_error_message` is reported for a
/// count and a unit longer than `maximum_duration`, and for a count, or a
/// count times its unit, past `u64::MAX` seconds.
///
/// Example — with `maximum_duration` 60 seconds, `60s` gives 60 seconds, `2m`
/// gives `too_long_error_message`, and `2w` gives `expected_error_message`.
fn parse_duration_argument(
    duration_argument: &str,
    maximum_duration: Duration,
    expected_error_message: &'static str,
    too_long_error_message: &'static str,
) -> Result<Duration, String> {
    let mut duration_characters = duration_argument.chars();
    let duration_unit = duration_characters
        .next_back()
        .ok_or(expected_error_message)?;
    let duration_unit_seconds: u64 = match duration_unit {
        's' => 1,
        'm' => 60,
        'h' => 3600,
        'd' => 86400,
        _ => return Err(expected_error_message.to_string()),
    };
    let duration_count_text = duration_characters.as_str();
    let duration_count_digits = duration_count_text
        .strip_prefix('+')
        .unwrap_or(duration_count_text);
    if duration_count_digits.is_empty()
        || !duration_count_digits
            .bytes()
            .all(|count_byte| count_byte.is_ascii_digit())
    {
        return Err(expected_error_message.to_string());
    }
    let duration_seconds = duration_count_digits
        .parse::<u64>()
        .ok()
        .and_then(|duration_unit_count| duration_unit_count.checked_mul(duration_unit_seconds));
    match duration_seconds.map(Duration::from_secs) {
        Some(duration) if duration <= maximum_duration => Ok(duration),
        _ => Err(too_long_error_message.to_string()),
    }
}

/// Parse an expiry argument: the word `never`, or a decimal count followed by
/// one unit character — `s` seconds, `m` minutes, `h` hours, `d` days.
///
/// A length longer than [`MAX_TOKEN_LIFETIME_DURATION`] is
/// `Err(TOKEN_LIFETIME_TOO_LONG_MESSAGE)`: `36500d` parses, and `36501d` is
/// refused.
pub fn parse_expiry(expiry_argument: &str) -> Result<Expiry, String> {
    const EXPECTED_EXPIRY_ERROR_MESSAGE: &str =
        "expected a length such as 30s, 15m, 24h or 7d, or the word never";

    if expiry_argument == "never" {
        return Ok(Expiry::Never);
    }
    Ok(Expiry::After(parse_duration_argument(
        expiry_argument,
        MAX_TOKEN_LIFETIME_DURATION,
        EXPECTED_EXPIRY_ERROR_MESSAGE,
        TOKEN_LIFETIME_TOO_LONG_MESSAGE,
    )?))
}

/// `duration` in the form [`parse_expiry`] reads, in the largest unit that
/// divides it: `7d`, `36h`, `90m` or `45s`. A part of a second is dropped.
pub(crate) fn format_duration_argument(duration: Duration) -> String {
    let duration_seconds = duration.as_secs();
    for (unit_seconds, unit_character) in [(86400, 'd'), (3600, 'h'), (60, 'm')] {
        if duration_seconds > 0 && duration_seconds.is_multiple_of(unit_seconds) {
            return format!("{}{unit_character}", duration_seconds / unit_seconds);
        }
    }
    format!("{duration_seconds}s")
}

/// Parse the name of an invited device. A name with no shown character, such as
/// `"  "`, is `Err("expected a name such as bob")`.
fn parse_invited_identity(identity_argument: &str) -> Result<String, String> {
    if sanitize_client_label(identity_argument).is_empty() {
        return Err("expected a name such as bob".to_string());
    }
    Ok(identity_argument.to_string())
}

/// Parse a `--since` flag value: a decimal count followed by one unit
/// character — `s` seconds, `m` minutes, `h` hours, `d` days. A value that is
/// not a count and a unit is
/// `Err("expected a length such as 30s, 15m, 24h or 7d")`, and a length past
/// `u64::MAX` seconds is `Err("a length is at most 18446744073709551615s")`.
fn parse_event_age(event_age_argument: &str) -> Result<Duration, String> {
    parse_duration_argument(
        event_age_argument,
        Duration::from_secs(u64::MAX),
        "expected a length such as 30s, 15m, 24h or 7d",
        "a length is at most 18446744073709551615s",
    )
}

/// Parse a `--filter` flag value: any text an event name may contain. An empty
/// value is `Err("expected part of an event name, such as pane or TabMoved")`.
fn parse_event_filter(filter_argument: &str) -> Result<String, String> {
    if filter_argument.is_empty() {
        return Err("expected part of an event name, such as pane or TabMoved".to_string());
    }
    Ok(filter_argument.to_string())
}

/// Parse a `--tab` flag value: an id when the value reads as one, else a
/// display name. An empty value is `Err("expected a tab id or name")`.
fn parse_tab_reference(tab_reference_argument: &str) -> Result<TabReference, String> {
    if tab_reference_argument.is_empty() {
        return Err("expected a tab id or name".to_string());
    }
    Ok(match parse_prefixed_uuid(tab_reference_argument, "tab") {
        Ok(uuid) => TabReference::TabId(TabId::from_uuid(uuid)),
        Err(_) => TabReference::TabName(tab_reference_argument.to_string()),
    })
}

/// The output format of a discovery query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    /// Human-readable aligned columns.
    Table,
    /// Machine-readable JSON.
    Json,
}

/// The flags `new-pane` and `run` share: where the new pane opens, and the
/// client that shows it.
#[derive(Debug, PartialEq, Eq, clap::Args)]
pub struct NewPaneFlags {
    /// Split direction; omitted follows your `layout.new-pane-direction`
    /// setting.
    #[arg(
        long = "direction",
        value_enum,
        value_name = "DIRECTION",
        conflicts_with = "should_stack"
    )]
    direction: Option<DirectionArgument>,
    /// Stack the new pane onto the source pane instead of splitting.
    #[arg(long = "stacked")]
    should_stack: bool,
    /// Open the pane floating above the tiled panes, in no tab. The client
    /// that `--client` names, else the issuing client, else the session's only
    /// attached client, shows and focuses it when that client can draw
    /// floating panes; every other client holds it minimized. Refused with
    /// `--direction`, `--stacked`, `--pane` and `--tab`.
    #[arg(
        long = "floating",
        conflicts_with_all = ["direction", "should_stack", "pane_id", "tab_reference"]
    )]
    should_float: bool,
    /// Pin the floating pane at its top-left cell on the client that shows it.
    #[arg(long = "pinned", requires = "should_float")]
    should_pin: bool,
    /// Column of the floating pane's top-left cell, counted from the left edge
    /// of the pane area; needs `--y`. Omitted takes the default placement.
    #[arg(long = "x", value_name = "COLUMN", requires_all = ["should_float", "top_left_row"])]
    top_left_column: Option<u16>,
    /// Row of the floating pane's top-left cell, counted from the top edge of
    /// the pane area; needs `--x`.
    #[arg(long = "y", value_name = "ROW", requires_all = ["should_float", "top_left_column"])]
    top_left_row: Option<u16>,
    /// Width of the floating pane: columns (`80`) or a percent of the pane area
    /// (`60%`); needs `--rows`. Omitted takes 60% of each axis.
    #[arg(
        long = "cols",
        value_parser = parse_floating_pane_dimension,
        value_name = "COLUMNS",
        requires_all = ["should_float", "floating_pane_height"]
    )]
    floating_pane_width: Option<FloatingPaneDimension>,
    /// Height of the floating pane: rows (`20`) or a percent of the pane area
    /// (`60%`); needs `--cols`.
    #[arg(
        long = "rows",
        value_parser = parse_floating_pane_dimension,
        value_name = "ROWS",
        requires_all = ["should_float", "floating_pane_width"]
    )]
    floating_pane_height: Option<FloatingPaneDimension>,
    /// Pane to split from; defaults to the focused pane.
    #[arg(long = "pane", value_parser = parse_pane_id, value_name = "PANE_ID")]
    pane_id: Option<PaneId>,
    /// Session receiving the pane, by id or name; defaults to the current
    /// session, else the only running one.
    #[arg(long = "session", value_parser = parse_session_reference, value_name = "SESSION")]
    session_reference: Option<SessionReference>,
    /// Tab receiving the pane, by id or name; the split anchors on that
    /// tab's most recently focused pane. Defaults to the source pane's tab.
    #[arg(
        long = "tab",
        value_parser = parse_tab_reference,
        value_name = "TAB",
        conflicts_with = "pane_id"
    )]
    tab_reference: Option<TabReference>,
    /// Client that shows and focuses the new pane. Outside koshi with no
    /// `--pane` or `--tab`, the new pane splits that client's focused pane.
    /// Without it, the issuing client shows and focuses the new pane. Outside
    /// koshi without it, the new pane moves no focus on a tab that a client
    /// already shows, and the session's only attached client shows and
    /// focuses it on a tab that no client shows.
    #[arg(long = "client", value_parser = parse_client_id, value_name = "CLIENT_ID")]
    client_id: Option<ClientId>,
}

/// The `koshi` subcommand tree.
///
/// Lifecycle commands (`list-sessions`, `kill-session`, `join`, `detach`,
/// `doctor`) run outside any session, except a bare `detach`, which names this
/// pane's own client. Action subcommands carry their typed arguments and map
/// to core commands via [`CliCommand::build_action_command`]. The discovery queries
/// (`inspect`, the `list-*` verbs) carry typed target and `--format`
/// arguments; their answers are rendered by [`crate::output`]. `actions`
/// introspects the action registry through its `list`/`explain` subcommands,
/// and `keys` introspects the keymap through its own subcommand tree.
/// `config` validates and migrates files locally. `invite` reaches the router over
/// the control plane; the router is the only writer of the remote access token
/// store. `remote` reads and writes the servers this machine has saved,
/// and reaches no network. `version` prints this program's own build, and
/// `server-version` asks each running koshi server for the build it runs; both
/// carry `--format` and render through [`crate::output`].
#[derive(Debug, PartialEq, Eq, Subcommand)]
pub enum CliCommand {
    /// List running sessions, here and on every saved server that answers.
    ListSessions {
        /// Output format.
        #[arg(
            long = "format",
            value_enum,
            value_name = "FORMAT",
            default_value = "table"
        )]
        output_format: OutputFormat,
    },
    /// Kill a session; without a name, targets the only running session.
    KillSession {
        /// Session to kill, by id or name.
        #[arg(value_parser = parse_session_reference, value_name = "SESSION")]
        session_reference: Option<SessionReference>,
    },
    /// Join a running session in this terminal, as a second window onto it. With
    /// `--invite`, first take the code that `koshi invite` printed on another
    /// machine and save that machine. `--remote DEVICE` does the same with the
    /// invite that `koshi invite --tailscale` left there for this machine.
    Join {
        /// Session to join, by id or name; without one, pick from the sessions
        /// running for this user and on the saved servers.
        #[arg(value_name = "SESSION")]
        session_argument: Option<String>,
        /// Take an invite code: ask for it, or read it from standard input.
        /// `--remote HOST:PORT` adds an address where the machine of the code
        /// answers.
        #[arg(long = "invite")]
        should_use_invite: bool,
    },
    /// The command that a terminal of koshi 0.6 or 0.7 runs, or prints, to come
    /// back to its session after an update: `attach session-<uuid>`, also with
    /// `--remote <SERVER>`. Every other use is refused and names `koshi join`.
    #[command(hide = true)]
    Attach {
        /// The words after `attach`.
        #[arg(
            trailing_var_arg = true,
            allow_hyphen_values = true,
            value_name = "ARGUMENTS"
        )]
        previous_arguments: Vec<String>,
    },
    /// Detach one client, or with `--all` every client of a session. The
    /// session keeps running and its panes are untouched.
    Detach {
        /// Without `--all`: the client to detach, by client id, session id, or
        /// session name. With `--all`: the session whose clients all detach,
        /// by id or name. Without a value, this pane's own client or session.
        #[arg(value_name = "CLIENT_OR_SESSION")]
        detach_target: Option<String>,
        /// Detach every client attached to the session instead of one client.
        #[arg(long = "all")]
        should_detach_all_clients: bool,
    },
    /// Check the local koshi installation and environment.
    Doctor {
        /// Output format.
        #[arg(
            long = "format",
            value_enum,
            value_name = "FORMAT",
            default_value = "table"
        )]
        output_format: OutputFormat,
    },
    /// Open a new pane running a shell; it starts in the current working
    /// directory of the pane it splits from, with the environment the session
    /// process started with plus koshi's own variables.
    NewPane {
        #[command(flatten)]
        new_pane_flags: NewPaneFlags,
    },
    /// Close a pane.
    ClosePane {
        /// Pane to close; defaults to the focused pane.
        #[arg(long = "pane", value_parser = parse_pane_id, value_name = "PANE_ID")]
        pane_id: Option<PaneId>,
        /// Kill the pane's child immediately instead of asking it to stop first.
        #[arg(long = "force")]
        should_force_close: bool,
        /// Close every pane of the floating pane that holds the pane; a tiled
        /// pane is refused.
        #[arg(long = "all")]
        should_close_floating_pane: bool,
    },
    /// Move one of a pane's borders: a positive size grows the pane toward
    /// the direction, a negative size shrinks it.
    ResizePane {
        /// Which of the pane's borders moves.
        #[arg(long, value_enum, value_name = "DIRECTION")]
        direction: DirectionArgument,
        /// Signed number of cells the border moves, up to where a pane reaches its
        /// minimum size; defaults to 1.
        #[arg(
            long = "size",
            value_name = "SIZE",
            default_value_t = 1,
            allow_negative_numbers = true
        )]
        resize_amount_cells: i16,
        /// Pane to resize; defaults to the focused pane.
        #[arg(long = "pane", value_parser = parse_pane_id, value_name = "PANE_ID")]
        pane_id: Option<PaneId>,
        /// Client whose view of a floating pane keeps the edge opposite the
        /// moved border in place; defaults to the issuing client, else the
        /// session's only attached one.
        #[arg(long = "client", value_parser = parse_client_id, value_name = "CLIENT_ID")]
        client_id: Option<ClientId>,
    },
    /// Swap a tiled pane with its visible neighbor in one step, with no
    /// preview and no confirm. With `--x` and `--y` instead, move a floating
    /// pane on one client's screen.
    MovePane {
        /// Direction in which to choose the visible neighbor.
        #[arg(
            long,
            value_enum,
            value_name = "DIRECTION",
            required_unless_present = "top_left_column",
            conflicts_with_all = ["top_left_column", "client_id"]
        )]
        direction: Option<DirectionArgument>,
        /// Pane to move; defaults to the focused pane. Required with `--x`.
        #[arg(long = "pane", value_parser = parse_pane_id, value_name = "PANE_ID")]
        pane_id: Option<PaneId>,
        /// Column of the floating pane's new top-left cell, counted from the
        /// left edge of the pane area; needs `--y` and `--pane`.
        #[arg(long = "x", value_name = "COLUMN", requires_all = ["top_left_row", "pane_id"])]
        top_left_column: Option<u16>,
        /// Row of the floating pane's new top-left cell, counted from the top
        /// edge of the pane area; needs `--x`.
        #[arg(long = "y", value_name = "ROW", requires = "top_left_column")]
        top_left_row: Option<u16>,
        /// Client whose view of the floating pane moves; defaults to the
        /// issuing client, else the session's only attached one. Only with
        /// `--x`.
        #[arg(long = "client", value_parser = parse_client_id, value_name = "CLIENT_ID")]
        client_id: Option<ClientId>,
    },
    /// Insert a pane into a tab's tiled layout: on one side of the whole tab,
    /// or into the stack of another pane. A floating pane docks.
    PlacePane {
        /// Pane to place; defaults to the pane this command runs in, else the
        /// focused pane.
        #[arg(long = "pane", value_parser = parse_pane_id, value_name = "PANE_ID")]
        pane_id: Option<PaneId>,
        /// Destination tab, by id or name.
        #[arg(
            long = "tab",
            value_parser = parse_tab_reference,
            value_name = "TAB",
            required_unless_present = "stack_onto_pane_id",
            conflicts_with = "stack_onto_pane_id"
        )]
        tab_reference: Option<TabReference>,
        /// Side of the destination tab where the pane lands.
        #[arg(
            long,
            value_enum,
            value_name = "DIRECTION",
            required_unless_present = "stack_onto_pane_id",
            conflicts_with = "stack_onto_pane_id"
        )]
        direction: Option<DirectionArgument>,
        /// Tiled pane whose stack the pane joins as the open member; a pane in
        /// no stack forms a new stack with it.
        #[arg(long = "stack-onto", value_parser = parse_pane_id, value_name = "PANE_ID")]
        stack_onto_pane_id: Option<PaneId>,
        /// Client whose committed view supplies the destination sizing.
        #[arg(long = "client", value_parser = parse_client_id, value_name = "CLIENT_ID")]
        client_id: Option<ClientId>,
    },
    /// Float a tiled or stacked pane above the tiled panes, or move a pane out
    /// of a floating pane of 2 or more panes into a floating pane of its own,
    /// at the top-left cell and the size where the client draws it, each axis
    /// cut to 90% of the smallest pane area that an attached client draws
    /// floating panes in; a client that can pan counts only while every
    /// attached client can. A pane of a floating pane takes the titlebar strip
    /// row above it too.
    UndockPane {
        /// Pane to float; defaults to the pane this command runs in, else the
        /// focused pane.
        #[arg(long = "pane", value_parser = parse_pane_id, value_name = "PANE_ID")]
        pane_id: Option<PaneId>,
        /// Column of the floating pane's top-left cell, counted from the left
        /// edge of the pane area; needs `--y`.
        #[arg(long = "x", value_name = "COLUMN", requires = "top_left_row")]
        top_left_column: Option<u16>,
        /// Row of the floating pane's top-left cell, counted from the top edge
        /// of the pane area; needs `--x`.
        #[arg(long = "y", value_name = "ROW", requires = "top_left_column")]
        top_left_row: Option<u16>,
        /// Client that shows and focuses the floating pane when it can draw
        /// floating panes; defaults to the issuing client, else the session's
        /// only attached one.
        #[arg(long = "client", value_parser = parse_client_id, value_name = "CLIENT_ID")]
        client_id: Option<ClientId>,
    },
    /// Dock a floating pane into a tab's tiled layout: on one side of the
    /// whole tab, or into the stack of a tiled pane. A tiled pane moves there.
    DockPane {
        /// Floating pane to dock; defaults to the pane this command runs in, else
        /// the focused pane.
        #[arg(long = "pane", value_parser = parse_pane_id, value_name = "PANE_ID")]
        pane_id: Option<PaneId>,
        /// Destination tab, by id or name; defaults to the tab the `--client`
        /// client views, else the tab of the tiled pane this command runs in,
        /// else the tab the issuing client or the session's only attached
        /// client views.
        #[arg(
            long = "tab",
            value_parser = parse_tab_reference,
            value_name = "TAB",
            conflicts_with = "stack_onto_pane_id"
        )]
        tab_reference: Option<TabReference>,
        /// Side of the destination tab where the pane lands; defaults to
        /// `right`.
        #[arg(
            long,
            value_enum,
            value_name = "DIRECTION",
            conflicts_with = "stack_onto_pane_id"
        )]
        direction: Option<DirectionArgument>,
        /// Tiled pane whose stack the pane joins as the open member; a pane in
        /// no stack forms a new stack with it.
        #[arg(long = "stack-onto", value_parser = parse_pane_id, value_name = "PANE_ID")]
        stack_onto_pane_id: Option<PaneId>,
        /// Dock every pane of the floating pane that holds the pane, as one
        /// subtree with its split weights; a tiled pane is refused.
        #[arg(long = "all")]
        should_dock_floating_pane: bool,
        /// Client that moves to the destination tab; defaults to the issuing
        /// client, else the session's only attached one.
        #[arg(long = "client", value_parser = parse_client_id, value_name = "CLIENT_ID")]
        client_id: Option<ClientId>,
    },
    /// Pin a floating pane on one client's screen: it stays at its top-left
    /// cell, and the moves and the left or top edge resizes of that client
    /// are refused.
    PinPane {
        /// Floating pane to pin; defaults to the pane this command runs in, else
        /// the focused floating pane.
        #[arg(long = "pane", value_parser = parse_pane_id, value_name = "PANE_ID")]
        pane_id: Option<PaneId>,
        /// Client whose view of the pane is pinned; defaults to the issuing
        /// client, else the session's only attached one.
        #[arg(long = "client", value_parser = parse_client_id, value_name = "CLIENT_ID")]
        client_id: Option<ClientId>,
    },
    /// Unpin a floating pane on one client's screen; it stays at its pinned
    /// cell.
    UnpinPane {
        /// Floating pane to unpin; defaults to the pane this command runs in,
        /// else the focused floating pane.
        #[arg(long = "pane", value_parser = parse_pane_id, value_name = "PANE_ID")]
        pane_id: Option<PaneId>,
        /// Client whose view of the pane is unpinned; defaults to the issuing
        /// client, else the session's only attached one.
        #[arg(long = "client", value_parser = parse_client_id, value_name = "CLIENT_ID")]
        client_id: Option<ClientId>,
    },
    /// Minimize a floating pane on one client's screen, or with `--all` every
    /// floating pane that client shows.
    MinimizePane {
        /// Floating pane to minimize; defaults to the pane this command runs in,
        /// else the focused floating pane.
        #[arg(
            long = "pane",
            value_parser = parse_pane_id,
            value_name = "PANE_ID",
            conflicts_with = "should_minimize_all_floating_panes"
        )]
        pane_id: Option<PaneId>,
        /// Minimize every floating pane the client shows.
        #[arg(long = "all")]
        should_minimize_all_floating_panes: bool,
        /// Client whose view changes; defaults to the issuing client, else the
        /// session's only attached one.
        #[arg(long = "client", value_parser = parse_client_id, value_name = "CLIENT_ID")]
        client_id: Option<ClientId>,
    },
    /// Restore a minimized floating pane on one client's screen, or with
    /// `--all` every floating pane that client minimized. The last pane
    /// restored is drawn on top and focused.
    RestorePane {
        /// Floating pane to restore; defaults to the pane this command runs in,
        /// else the focused floating pane.
        #[arg(
            long = "pane",
            value_parser = parse_pane_id,
            value_name = "PANE_ID",
            conflicts_with = "should_restore_all_floating_panes"
        )]
        pane_id: Option<PaneId>,
        /// Restore every floating pane the client minimized.
        #[arg(long = "all")]
        should_restore_all_floating_panes: bool,
        /// Client whose view changes; defaults to the issuing client, else the
        /// session's only attached one.
        #[arg(long = "client", value_parser = parse_client_id, value_name = "CLIENT_ID")]
        client_id: Option<ClientId>,
    },
    /// Scroll one client's view of a pane.
    ScrollPane {
        /// Signed scroll line count; positive moves toward history.
        #[arg(long = "lines", value_name = "LINES", allow_negative_numbers = true)]
        scroll_line_count: i32,
        /// Pane whose view scrolls; defaults to the target client's focused pane.
        #[arg(long = "pane", value_parser = parse_pane_id, value_name = "PANE_ID")]
        pane_id: Option<PaneId>,
        /// Client whose view scrolls; defaults to the issuing client.
        #[arg(long = "client", value_parser = parse_client_id, value_name = "CLIENT_ID")]
        client_id: Option<ClientId>,
    },
    /// Toggle fullscreen on the focused pane.
    TogglePaneFullscreen {
        /// Client whose own view goes fullscreen; defaults to the issuing
        /// client, else the session's only attached one.
        #[arg(long = "client", value_parser = parse_client_id, value_name = "CLIENT_ID")]
        client_id: Option<ClientId>,
    },
    /// Type text into a pane's shell, as if it had been typed there. The text
    /// is followed by Enter, so the shell runs it; `--no-enter` leaves it
    /// waiting at the prompt.
    Input {
        /// Text to type into the pane. Text that starts with `-`, such as `-la`,
        /// is typed as text, not read as a flag.
        #[arg(value_name = "TEXT", allow_hyphen_values = true)]
        input_text: String,
        /// Pane to type into; defaults to the focused pane.
        #[arg(long = "pane", value_parser = parse_pane_id, value_name = "PANE_ID")]
        pane_id: Option<PaneId>,
        /// Leave the text at the prompt instead of pressing Enter after it.
        #[arg(long = "no-enter")]
        should_leave_input_at_prompt: bool,
    },
    /// Open a new tab; its first pane starts in the current working directory
    /// of the focused pane of the terminal that switches onto the tab, with the
    /// environment the session process started with plus koshi's own
    /// variables.
    NewTab {
        /// Session the tab joins, by id or name; defaults to the current
        /// session, else the only running one.
        #[arg(long = "session", value_parser = parse_session_reference, value_name = "SESSION")]
        session_reference: Option<SessionReference>,
        /// Client that switches onto the new tab; defaults to the issuing
        /// client, else the session's only attached one.
        #[arg(long = "client", value_parser = parse_client_id, value_name = "CLIENT_ID")]
        client_id: Option<ClientId>,
    },
    /// Close a tab.
    CloseTab {
        /// Tab to close, by id or name; defaults to the focused tab.
        #[arg(long = "tab", value_parser = parse_tab_reference, value_name = "TAB")]
        tab_reference: Option<TabReference>,
        /// Session owning the tab, by id or name; defaults to the current
        /// session, else the only running one.
        #[arg(long = "session", value_parser = parse_session_reference, value_name = "SESSION")]
        session_reference: Option<SessionReference>,
        /// Kill every pane's child immediately instead of asking it to stop first.
        #[arg(long = "force")]
        should_force_close: bool,
    },
    /// Focus the next tab.
    NextTab {
        /// Client whose view switches; defaults to the issuing client.
        #[arg(long = "client", value_parser = parse_client_id, value_name = "CLIENT_ID")]
        client_id: Option<ClientId>,
    },
    /// Focus the previous tab.
    PreviousTab {
        /// Client whose view switches; defaults to the issuing client.
        #[arg(long = "client", value_parser = parse_client_id, value_name = "CLIENT_ID")]
        client_id: Option<ClientId>,
    },
    /// Move a tab to a new index.
    MoveTab {
        /// Destination zero-based index.
        #[arg(long = "index", value_name = "INDEX")]
        tab_index: usize,
        /// Tab to move, by id or name; defaults to the focused tab.
        #[arg(long = "tab", value_parser = parse_tab_reference, value_name = "TAB")]
        tab_reference: Option<TabReference>,
    },
    /// Focus a tab by index, id, or name.
    FocusTab {
        /// Zero-based index of the tab to focus.
        #[arg(
            long = "index",
            value_name = "INDEX",
            conflicts_with = "tab_reference",
            required_unless_present = "tab_reference"
        )]
        tab_index: Option<usize>,
        /// Tab to focus, by id or name.
        #[arg(long = "tab", value_parser = parse_tab_reference, value_name = "TAB")]
        tab_reference: Option<TabReference>,
        /// Client whose view switches; defaults to the issuing client.
        #[arg(long = "client", value_parser = parse_client_id, value_name = "CLIENT_ID")]
        client_id: Option<ClientId>,
    },
    /// Focus a pane by id, or the next or previous floating pane.
    FocusPane {
        /// Pane to focus.
        #[arg(
            long = "pane",
            value_parser = parse_pane_id,
            value_name = "PANE_ID",
            required_unless_present_any = [
                "should_focus_next_floating_pane",
                "should_focus_previous_floating_pane"
            ],
            conflicts_with_all = [
                "should_focus_next_floating_pane",
                "should_focus_previous_floating_pane"
            ]
        )]
        pane_id: Option<PaneId>,
        /// Show and focus the floating pane after the focused one, in the order
        /// the floating panes were created, wrapping past the last to the first.
        #[arg(
            long = "next-floating",
            conflicts_with = "should_focus_previous_floating_pane"
        )]
        should_focus_next_floating_pane: bool,
        /// Show and focus the floating pane before the focused one, in the
        /// order the floating panes were created, wrapping past the first to
        /// the last.
        #[arg(long = "previous-floating")]
        should_focus_previous_floating_pane: bool,
        /// Client whose focus moves; defaults to the issuing client.
        #[arg(long = "client", value_parser = parse_client_id, value_name = "CLIENT_ID")]
        client_id: Option<ClientId>,
    },
    /// Enter locked input mode.
    Lock {
        /// Client to lock; defaults to the issuing client, else the
        /// session's only attached one.
        #[arg(long = "client", value_parser = parse_client_id, value_name = "CLIENT_ID")]
        client_id: Option<ClientId>,
    },
    /// Leave locked input mode.
    Unlock {
        /// Client to unlock; defaults to the issuing client, else the
        /// session's only attached one.
        #[arg(long = "client", value_parser = parse_client_id, value_name = "CLIENT_ID")]
        client_id: Option<ClientId>,
    },
    /// Toggle locked input mode.
    ToggleLock {
        /// Client whose lock flips; defaults to the issuing client, else the
        /// session's only attached one.
        #[arg(long = "client", value_parser = parse_client_id, value_name = "CLIENT_ID")]
        client_id: Option<ClientId>,
    },
    /// Inspect, validate, and migrate configuration.
    Config {
        /// What to do with the config.
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// Start koshi with this machine: other machines can connect after a
    /// restart. On Linux with systemd, koshi starts before anyone logs in; on
    /// macOS and Windows, when you log in. Off until you turn it on.
    Autostart {
        /// What to do.
        #[command(subcommand)]
        command: AutostartCommand,
    },
    /// Let one device in: print one code that works once, for 10 minutes. On the
    /// other machine, `koshi join --invite` takes it. Opens the port remote clients
    /// connect to, on the address koshi.kdl names. With no address named and no
    /// port open, asks once, then saves the address in koshi.kdl. `--tailscale`
    /// makes no code and lets one device of your tailnet in. `--list` shows who
    /// has access, and `--revoke` stops it.
    Invite {
        /// The name `--list` shows for the device, and `--revoke` takes.
        /// Without it, the device is named after its host name.
        #[arg(value_name = "NAME", value_parser = parse_invited_identity)]
        invited_identity: Option<String>,
        /// The one session the device reaches, by id or name. Without this
        /// flag it reaches every session on this machine. A device that reaches
        /// one session cannot run `koshi download --remote` or `koshi upload
        /// --remote`. With `--list`, only the grants that reach this session.
        /// With `--revoke`, only the grant on this session.
        #[arg(long = "session", value_parser = parse_session_reference, value_name = "SESSION")]
        session_reference: Option<SessionReference>,
        /// How long the device keeps access after it joins: a length such as
        /// `30s`, `15m`, `24h` or `7d`, at most `36500d`, or the word `never`.
        #[arg(
            long = "expires",
            value_parser = parse_expiry,
            value_name = "DURATION",
            default_value = DEFAULT_GRANT_EXPIRY_ARGUMENT
        )]
        grant_expiry: Expiry,
        /// Let this device of your tailnet in, and make no code. The device then
        /// runs `koshi join --remote` with the name of this machine. Takes the
        /// machine name of a device of yours, such as `laptop`, or its Tailscale
        /// address. A device of another owner, or one with a tag, needs its whole
        /// name, such as `laptop.example-tailnet.ts.net`.
        #[arg(
            long = "tailscale",
            value_name = "DEVICE",
            value_parser = clap::builder::NonEmptyStringValueParser::new()
        )]
        tailscale_device_word: Option<String>,
        /// Also draw the code as a QR code on standard error, for the camera of
        /// a phone: a picture with the koshi logo on a terminal that shows
        /// pictures, and text on every other terminal. The terminal must be
        /// large enough to hold the whole drawing.
        #[arg(
            long = "qr",
            conflicts_with_all = [
                "tailscale_device_word",
                "should_cancel",
                "should_list",
                "revoked_identity"
            ]
        )]
        should_draw_qr: bool,
        /// Cancel every invite that no device has used, and make none.
        #[arg(
            long = "cancel",
            conflicts_with_all = [
                "invited_identity",
                "session_reference",
                "grant_expiry",
                "tailscale_device_word"
            ]
        )]
        should_cancel: bool,
        /// List every grant this machine has made, and make no code.
        #[arg(
            long = "list",
            conflicts_with_all = [
                "invited_identity",
                "grant_expiry",
                "tailscale_device_word",
                "should_cancel"
            ]
        )]
        should_list: bool,
        /// Stop the access that NAME has, and make no code.
        #[arg(
            long = "revoke",
            value_name = "NAME",
            conflicts_with_all = [
                "invited_identity",
                "grant_expiry",
                "tailscale_device_word",
                "should_cancel",
                "should_list"
            ]
        )]
        revoked_identity: Option<String>,
        /// Output format of `--list`.
        #[arg(
            long = "format",
            value_enum,
            value_name = "FORMAT",
            default_value = "table",
            requires = "should_list",
            conflicts_with_all = [
                "invited_identity",
                "grant_expiry",
                "tailscale_device_word",
                "should_cancel",
                "revoked_identity"
            ]
        )]
        output_format: OutputFormat,
    },
    /// Change, list and forget the servers this machine has saved.
    Remote {
        /// What to do with the saved servers.
        #[command(subcommand)]
        command: RemoteCommand,
    },
    /// Forward ports between this machine and a server: `-L` listens here
    /// and connects from the server, `-R` listens on the server and
    /// connects from here. In a pane the attached terminal that last typed
    /// in the pane carries the forward and the command returns at once; in a
    /// shell it runs until Ctrl+C.
    Forward {
        /// Local listen specs (`[bind_address:]port[:host:port]`).
        #[arg(short = 'L', value_name = "SPEC")]
        local_specs: Vec<String>,
        /// Remote listen specs, same grammar.
        #[arg(short = 'R', value_name = "SPEC")]
        remote_specs: Vec<String>,
        /// The one session of the server to ask, for `open <pane>`.
        #[arg(long = "session", value_parser = parse_session_reference, value_name = "SESSION")]
        session_reference: Option<SessionReference>,
        /// What to do with the forwards.
        #[command(subcommand)]
        command: Option<ForwardCommand>,
    },
    /// Mount or unmount the session folder of a saved server.
    Folder {
        /// The saved server, by name or address.
        server_reference: String,
        /// Unmount the folder instead of mounting it.
        #[arg(long = "close")]
        should_close: bool,
        /// Save a copy of each file that waits for the server into FOLDER,
        /// while the folder is not mounted. The files keep waiting.
        #[arg(long = "keep", value_name = "FOLDER", conflicts_with = "should_close")]
        keep_directory: Option<PathBuf>,
    },
    /// Open files, folders, and URLs on the receiving terminal of the pane's
    /// session.
    Open {
        /// Files, folders, and URLs to open, in order.
        #[arg(required = true, value_name = "TARGET")]
        targets: Vec<String>,
        /// Terminal that receives, by client id; defaults to the terminal that
        /// last typed in the pane, else the only terminal that can receive.
        #[arg(long = "client", value_parser = parse_client_id, value_name = "CLIENT_ID")]
        client_id: Option<ClientId>,
    },
    /// Ask the receiving terminal to read its clipboard, then print the text.
    Paste,
    /// Copy files and folders. In a pane: offer files of this machine to a
    /// terminal attached to the pane's session, which saves them to its
    /// download folder. With `--remote`: copy files of that server into this
    /// machine's download folder.
    Download {
        /// Files and folders to copy: paths of this machine in a pane, paths
        /// of the server with `--remote`. A relative server path starts at the
        /// home folder of the account that runs the server's sessions.
        #[arg(required = true, value_name = "PATH")]
        paths: Vec<String>,
        /// Terminal that receives, by client id; defaults to the terminal
        /// that last typed in the pane (keys, pasted text, or a key binding
        /// that writes to it; a mouse report or a scroll does not count),
        /// else the only terminal that can receive. In a pane only.
        #[arg(
            long = "client",
            value_parser = parse_client_id,
            value_name = "CLIENT_ID",
            conflicts_with = "remote_server_reference"
        )]
        client_id: Option<ClientId>,
        /// Folder the copies go into, in place of the download folder. With
        /// `--remote` only.
        #[arg(
            long = "to",
            value_name = "FOLDER",
            requires = "remote_server_reference"
        )]
        destination_directory: Option<PathBuf>,
        /// Replace an entry of the same name in the folder the copies go into.
        /// With `--remote` only.
        #[arg(long = "replace", requires = "remote_server_reference")]
        should_replace: bool,
    },
    /// Copy files and folders of this machine into the uploads folder of the
    /// server `--remote` names, and print the path of each copy there.
    Upload {
        /// Files and folders to copy.
        #[arg(required = true, value_name = "PATH")]
        local_paths: Vec<PathBuf>,
    },
    /// Print diagnostics for a bug report.
    Debug {
        /// Which dump to print.
        #[command(subcommand)]
        command: DebugCommand,
    },
    /// Install a newer koshi release the way this koshi was installed, then
    /// restart the running servers into the koshi program on disk. A Homebrew
    /// install runs `brew upgrade`; a build from source downloads nothing.
    Update,
    /// Restart the router and every running session into the koshi program on
    /// disk; every pane keeps running.
    RestartServers,
    /// Print the version of the koshi program running this command.
    Version {
        /// Output format.
        #[arg(
            long = "format",
            value_enum,
            value_name = "FORMAT",
            default_value = "table"
        )]
        output_format: OutputFormat,
    },
    /// Print the version of every running koshi server: this machine's
    /// router, and each running session.
    ServerVersion {
        /// Report this session alone, by id or name, and leave out the
        /// router.
        #[arg(long = "session", value_parser = parse_session_reference, value_name = "SESSION")]
        session_reference: Option<SessionReference>,
        /// Output format.
        #[arg(
            long = "format",
            value_enum,
            value_name = "FORMAT",
            default_value = "table"
        )]
        output_format: OutputFormat,
    },
    /// Introspect the action registry.
    Actions {
        /// What to introspect.
        #[command(subcommand)]
        command: ActionsCommand,
    },
    /// Inspect a session, tab, pane, or client.
    Inspect {
        /// What to inspect.
        #[command(subcommand)]
        inspect_target: InspectTarget,
    },
    /// List tabs across every running session.
    ListTabs {
        /// Narrow the listing to one session, by id or name.
        #[arg(long = "session", value_parser = parse_session_reference, value_name = "SESSION")]
        session_reference: Option<SessionReference>,
        /// Output format.
        #[arg(
            long = "format",
            value_enum,
            value_name = "FORMAT",
            default_value = "table"
        )]
        output_format: OutputFormat,
    },
    /// List panes across every running session.
    ListPanes {
        /// Narrow the listing to one session, by id or name.
        #[arg(long = "session", value_parser = parse_session_reference, value_name = "SESSION")]
        session_reference: Option<SessionReference>,
        /// Output format.
        #[arg(
            long = "format",
            value_enum,
            value_name = "FORMAT",
            default_value = "table"
        )]
        output_format: OutputFormat,
    },
    /// List clients attached across every running session.
    ListClients {
        /// Narrow the listing to one session, by id or name.
        #[arg(long = "session", value_parser = parse_session_reference, value_name = "SESSION")]
        session_reference: Option<SessionReference>,
        /// Output format.
        #[arg(
            long = "format",
            value_enum,
            value_name = "FORMAT",
            default_value = "table"
        )]
        output_format: OutputFormat,
    },
    /// Open a new pane running the command given after `--`; it starts in the
    /// current working directory of the pane it splits from, with the
    /// environment the session process started with plus koshi's own
    /// variables.
    Run {
        #[command(flatten)]
        new_pane_flags: NewPaneFlags,
        /// The command and its arguments, given after `--`.
        #[arg(last = true, required = true, value_name = "COMMAND")]
        command_arguments: Vec<String>,
    },
    /// Inspect keybindings.
    Keys {
        /// What to do.
        #[command(subcommand)]
        command: KeysCommand,
    },
    /// Run the router process.
    #[command(hide = true)]
    ServeRouter {
        /// Runtime directory to serve; defaults to this user's own.
        #[arg(long = "runtime-dir", value_name = "DIRECTORY")]
        runtime_directory: Option<PathBuf>,
        /// Wait for the router lock instead of yielding to the router that
        /// holds it. A router restarting into a newly installed binary passes
        /// this, and so does a command that starts a second router once the
        /// first one it started ended with no router answering.
        #[arg(long = "wait-for-lock")]
        should_wait_for_lock: bool,
        /// Run as the program that `koshi autostart on` registers: wait while
        /// another router runs, and count the ends of the router.
        #[arg(long = "autostart")]
        is_autostarted: bool,
        /// The file that registers this program. With the file gone, the
        /// program ends at the next end of the router.
        #[arg(
            long = "registration-file",
            value_name = "FILE",
            requires = "is_autostarted"
        )]
        registration_file: Option<PathBuf>,
        /// The soft open-file limit the router held before it raised
        /// its own, handed over by an exec restart.
        #[arg(long = "original-soft-nofile", value_name = "LIMIT")]
        original_soft_open_file_limit: Option<u64>,
    },
    /// Start the router when none runs, and end once it answers.
    #[command(hide = true)]
    StartRouter {
        /// Runtime directory the router serves.
        #[arg(long = "runtime-dir", value_name = "DIRECTORY")]
        runtime_directory: PathBuf,
    },
    /// Run one session's server process.
    #[command(hide = true)]
    ServeSession {
        /// The session's id, which the router picked.
        #[arg(value_parser = parse_session_id, value_name = "SESSION_ID")]
        session_id: SessionId,
        /// The session's display name, which the router generated.
        #[arg(value_name = "SESSION_NAME")]
        session_name: String,
        /// Runtime directory to serve; defaults to this user's own.
        #[arg(long = "runtime-dir", value_name = "DIRECTORY")]
        runtime_directory: Option<PathBuf>,
        /// Open this profile's tabs and panes instead of one shell.
        #[arg(long = "profile", value_name = "NAME")]
        profile_name: Option<String>,
        /// Let the other users of this machine reach this session, whatever
        /// `koshi.kdl` says. No effect on Windows.
        #[arg(long = "allow-other-users")]
        should_allow_other_users: bool,
        /// Come up from the state at this path instead of seeding a new
        /// session. The image being replaced wrote it; this one reads it once
        /// and removes it.
        #[arg(long = "resume", value_name = "PATH")]
        resume_state_path: Option<PathBuf>,
        /// The secret the link to the process holding this session's panes
        /// presents. Windows only, and only on a resume run.
        #[arg(long, value_name = "TOKEN", value_parser = parse_supervisor_token)]
        supervisor_token: Option<ConnectionToken>,
        /// The process id of the process holding this session's panes, which
        /// its link address is derived from. Windows only, and only on a
        /// resume run.
        #[arg(long, value_name = "PID")]
        supervisor_pid: Option<u32>,
        /// Read one line of start details from standard input before the
        /// session starts.
        #[arg(long = "start-details-stdin")]
        should_read_start_details: bool,
    },
    /// Run the process holding one session's panes.
    #[command(hide = true)]
    ServePtySupervisor {
        /// The session whose panes this process holds.
        #[arg(value_parser = parse_session_id, value_name = "SESSION_ID")]
        session_id: SessionId,
        /// The secret a link presents at Hello, which the session server
        /// generated.
        #[arg(value_name = "TOKEN", value_parser = parse_supervisor_token)]
        supervisor_token: ConnectionToken,
        /// Runtime directory to serve; defaults to this user's own.
        #[arg(long = "runtime-dir", value_name = "DIRECTORY")]
        runtime_directory: Option<PathBuf>,
    },
    /// Print which resume-file formats this build takes back, as one JSON line.
    #[command(hide = true)]
    ResumeSupport,
    /// Write this process's environment to standard output between two marker
    /// entries. A login shell runs it for a session that another machine
    /// starts.
    #[command(hide = true)]
    PrintEnvironment,
}

/// What `koshi autostart` does.
#[derive(Debug, Clone, PartialEq, Eq, Subcommand)]
pub enum AutostartCommand {
    /// Say what is registered and when koshi starts, ask once, then register.
    On {
        /// Register with no question.
        #[arg(long = "yes")]
        is_confirmed: bool,
    },
    /// Remove the registration. Running sessions and the router keep running.
    Off,
    /// Ask the system whether koshi is registered.
    Status,
}

/// Local config operations.
#[derive(Debug, PartialEq, Eq, Subcommand)]
pub enum ConfigCommand {
    /// Print the platform config directory.
    Path,
    /// Explain one file-qualified config key.
    Explain {
        /// Key to explain, such as `koshi.pane.min-cols`.
        config_key: String,
    },
    /// Validate every known config file without changing it.
    Check,
    /// Validate then migrate every known config file.
    Migrate,
}

/// The `koshi remote` subcommands: the servers this machine has saved. Every
/// verb reads or writes that store; none of them prints a saved secret.
#[derive(Debug, PartialEq, Eq, Subcommand)]
pub enum RemoteCommand {
    /// Change the name and the addresses of one saved server, asking for each
    /// in turn, with the current value kept on an empty answer.
    Edit {
        /// Server to change, by the name it was saved under or its address.
        #[arg(value_name = "SERVER")]
        server_reference: String,
    },
    /// List the servers this machine has saved.
    List {
        /// Output format.
        #[arg(
            long = "format",
            value_enum,
            value_name = "FORMAT",
            default_value = "table"
        )]
        output_format: OutputFormat,
    },
    /// Drop one saved server, so nothing on this machine holds its secret.
    Forget {
        /// Server to drop, by the name it was saved under or its address.
        #[arg(value_name = "SERVER")]
        server_reference: String,
    },
}

/// The `koshi forward` subcommands.
#[derive(Debug, PartialEq, Eq, Subcommand)]
pub enum ForwardCommand {
    /// List the forwards of the router.
    List,
    /// End one forward, or every forward with `--all`.
    Close {
        /// End every forward this caller may end.
        #[arg(long = "all")]
        should_close_all: bool,
        /// The forward to end, by the id `list` printed.
        #[arg(value_name = "FORWARD_ID")]
        forward_id: Option<u64>,
    },
    /// Share this viewer's ssh agent with panes on one saved server while
    /// this command runs.
    #[command(name = "ssh-agent")]
    SshAgent,
    /// Forward a named port, the port of a loopback URL, or the one port
    /// a pane listens on.
    Open {
        /// A port number, a loopback URL, or a pane id.
        #[arg(value_name = "TARGET")]
        target: String,
    },
}

/// The `koshi debug` subcommands: read-only dumps for a bug report.
#[derive(Debug, PartialEq, Eq, Subcommand)]
pub enum DebugCommand {
    /// Print every running session's full record — its tabs, panes and
    /// clients — with each pane's command arguments hidden.
    DumpState {
        /// Output format.
        #[arg(
            long = "format",
            value_enum,
            value_name = "FORMAT",
            default_value = "table"
        )]
        output_format: OutputFormat,
    },
    /// Print each tab's split tree, the rectangles it solves to, the panes
    /// with no room, the stacks, each floating pane with what each client
    /// draws for it, and each client's focus.
    DumpLayout {
        /// Narrow the tabs to one tab, by id or name; every floating pane still
        /// prints.
        #[arg(long = "tab", value_parser = parse_tab_reference, value_name = "TAB")]
        tab_reference: Option<TabReference>,
        /// Output format.
        #[arg(
            long = "format",
            value_enum,
            value_name = "FORMAT",
            default_value = "table"
        )]
        output_format: OutputFormat,
    },
    /// Print the events each running session published most recently, oldest
    /// first. Each line names the event and the ids it named, never any
    /// content it carried.
    Events {
        /// Keep only the events recorded within this much of now, e.g. `30s`,
        /// `5m`, `2h`, `7d`, at most `18446744073709551615s`.
        #[arg(long = "since", value_parser = parse_event_age, value_name = "LENGTH")]
        event_age_limit: Option<Duration>,
        /// Keep only the events whose name contains this text, matched
        /// ignoring case, e.g. `pane` or `TabMoved`.
        #[arg(long = "filter", value_parser = parse_event_filter, value_name = "NAME")]
        event_name_filter: Option<String>,
        /// Output format.
        #[arg(
            long = "format",
            value_enum,
            value_name = "FORMAT",
            default_value = "table"
        )]
        output_format: OutputFormat,
    },
}

/// Which keymap layer authored a binding, as typed on the command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum KeymapScope {
    /// The built-in default binding table.
    Default,
    /// The user's keybinding file.
    User,
}

/// The `koshi keys` subcommands: read-only keymap introspection. Every verb
/// renders locally from the built-in defaults plus the user's keybinding file.
#[derive(Debug, PartialEq, Eq, Subcommand)]
pub enum KeysCommand {
    /// List effective keybindings per mode.
    List {
        /// Limit the listing to one built-in input mode.
        #[arg(
            long = "mode",
            value_name = "MODE",
            value_parser = PossibleValuesParser::new(LockMode::ALL.map(LockMode::get_keymap_name))
        )]
        input_mode_name: Option<String>,
        /// Limit the listing to bindings authored by one layer.
        #[arg(long, value_enum, value_name = "SCOPE")]
        scope: Option<KeymapScope>,
        /// Output format.
        #[arg(
            long = "format",
            value_enum,
            value_name = "FORMAT",
            default_value = "table"
        )]
        output_format: OutputFormat,
    },
    /// Describe the binding on a key sequence and every longer binding that
    /// starts with it: action, source layer, and metadata.
    Describe {
        /// The key sequence, in the angle grammar (`"<C-p> n"`).
        #[arg(value_name = "KEY_SEQUENCE")]
        key_sequence_text: String,
        /// Output format.
        #[arg(
            long = "format",
            value_enum,
            value_name = "FORMAT",
            default_value = "table"
        )]
        output_format: OutputFormat,
    },
    /// Report keybinding conflicts, dead bindings, and warnings.
    Conflicts {
        /// Output format.
        #[arg(
            long = "format",
            value_enum,
            value_name = "FORMAT",
            default_value = "table"
        )]
        output_format: OutputFormat,
    },
    /// Dry-run a keybinding file: parse and conflict-check it without
    /// applying anything.
    Validate {
        /// Path of the keybinding KDL file to check.
        #[arg(value_name = "PATH")]
        keybinding_file_path: PathBuf,
        /// Output format.
        #[arg(
            long = "format",
            value_enum,
            value_name = "FORMAT",
            default_value = "table"
        )]
        output_format: OutputFormat,
    },
}

/// The entity kinds `koshi inspect` reports on. Each takes the id exactly as
/// koshi prints it (`<kind>-<uuid>`) or as a bare UUID; a session or a tab
/// takes its display name too.
#[derive(Debug, PartialEq, Eq, Subcommand)]
pub enum InspectTarget {
    /// Report a session: name, creation time, clients, and pane count.
    Session {
        /// Session to inspect, by id or name.
        #[arg(value_parser = parse_session_reference, value_name = "SESSION")]
        session_reference: SessionReference,
        /// Output format.
        #[arg(
            long = "format",
            value_enum,
            value_name = "FORMAT",
            default_value = "table"
        )]
        output_format: OutputFormat,
    },
    /// Report a tab: name, position, active pane, and pane count.
    Tab {
        /// Tab to inspect, by id or name.
        #[arg(value_parser = parse_tab_reference, value_name = "TAB")]
        tab_reference: TabReference,
        /// Output format.
        #[arg(
            long = "format",
            value_enum,
            value_name = "FORMAT",
            default_value = "table"
        )]
        output_format: OutputFormat,
    },
    /// Report a pane: location, title, cwd, command, state, and rectangle.
    Pane {
        /// Pane to inspect.
        #[arg(value_parser = parse_pane_id, value_name = "PANE_ID")]
        pane_id: PaneId,
        /// Output format.
        #[arg(
            long = "format",
            value_enum,
            value_name = "FORMAT",
            default_value = "table"
        )]
        output_format: OutputFormat,
    },
    /// Report a client: session, attach time, viewport, focus, and lock state.
    Client {
        /// Client to inspect.
        #[arg(value_parser = parse_client_id, value_name = "CLIENT_ID")]
        client_id: ClientId,
        /// Output format.
        #[arg(
            long = "format",
            value_enum,
            value_name = "FORMAT",
            default_value = "table"
        )]
        output_format: OutputFormat,
    },
}

/// The `koshi actions` subcommands: list the supported actions, explain one,
/// or run one. `list` and `explain` read the static action table and render
/// through [`crate::output`], and need no running session. `run` sends the
/// action to a running session ([`build_actions_run_request`]).
#[derive(Debug, PartialEq, Eq, Subcommand)]
pub enum ActionsCommand {
    /// List every supported action with its internal command and scope.
    List {
        /// Output format.
        #[arg(
            long = "format",
            value_enum,
            value_name = "FORMAT",
            default_value = "table"
        )]
        output_format: OutputFormat,
    },
    /// Explain one action: its scope, target compatibility, internal command,
    /// and usage examples.
    Explain {
        /// Action to explain, as a bare name (`new-pane`) or full ref
        /// (`core:new-pane`).
        action_reference_text: String,
        /// Output format.
        #[arg(
            long = "format",
            value_enum,
            value_name = "FORMAT",
            default_value = "table"
        )]
        output_format: OutputFormat,
    },
    /// Run one action in a running session, as a key bound to it runs it in
    /// the client's viewer.
    Run {
        /// Action to run, as a bare name (`next-tab`) or full ref
        /// (`core:next-tab`).
        action_reference_text: String,
        /// Client the action runs for; defaults to the issuing client, else
        /// the session's only attached one.
        #[arg(long = "client", value_parser = parse_client_id, value_name = "CLIENT_ID")]
        client_id: Option<ClientId>,
    },
}

/// The flag that names a session, as a refusal's help names it.
const SESSION_CHOICE_FLAG: &str = "--session <name-or-id>";

/// The flag that names a tab, as a refusal's help names it.
const TAB_CHOICE_FLAG: &str = "--tab <name-or-id>";

/// The flag that names a pane, as a refusal's help names it.
const PANE_CHOICE_FLAG: &str = "--pane <pane-id>";

/// The flag that names a client, as a refusal's help names it.
const CLIENT_CHOICE_FLAG: &str = "--client <client-id>";

impl CliCommand {
    /// Whether this subcommand travels through the session control socket.
    #[must_use]
    pub fn is_action_verb(&self) -> bool {
        match self {
            CliCommand::NewPane { .. }
            | CliCommand::ClosePane { .. }
            | CliCommand::ResizePane { .. }
            | CliCommand::MovePane { .. }
            | CliCommand::PlacePane { .. }
            | CliCommand::UndockPane { .. }
            | CliCommand::DockPane { .. }
            | CliCommand::PinPane { .. }
            | CliCommand::UnpinPane { .. }
            | CliCommand::MinimizePane { .. }
            | CliCommand::RestorePane { .. }
            | CliCommand::ScrollPane { .. }
            | CliCommand::TogglePaneFullscreen { .. }
            | CliCommand::Input { .. }
            | CliCommand::NewTab { .. }
            | CliCommand::CloseTab { .. }
            | CliCommand::NextTab { .. }
            | CliCommand::PreviousTab { .. }
            | CliCommand::MoveTab { .. }
            | CliCommand::FocusTab { .. }
            | CliCommand::FocusPane { .. }
            | CliCommand::Lock { .. }
            | CliCommand::Unlock { .. }
            | CliCommand::ToggleLock { .. }
            | CliCommand::Run { .. }
            | CliCommand::Actions {
                command: ActionsCommand::Run { .. },
            } => true,
            CliCommand::Actions {
                command: ActionsCommand::List { .. } | ActionsCommand::Explain { .. },
            }
            | CliCommand::ListSessions { .. }
            | CliCommand::KillSession { .. }
            | CliCommand::Attach { .. }
            | CliCommand::Detach { .. }
            | CliCommand::Doctor { .. }
            | CliCommand::Config { .. }
            | CliCommand::Invite { .. }
            | CliCommand::Autostart { .. }
            | CliCommand::Join { .. }
            | CliCommand::Remote { .. }
            | CliCommand::Forward { .. }
            | CliCommand::Folder { .. }
            | CliCommand::Open { .. }
            | CliCommand::Download { .. }
            | CliCommand::Upload { .. }
            | CliCommand::Debug { .. }
            | CliCommand::Update
            | CliCommand::RestartServers
            | CliCommand::Version { .. }
            | CliCommand::ServerVersion { .. }
            | CliCommand::Inspect { .. }
            | CliCommand::ListTabs { .. }
            | CliCommand::ListPanes { .. }
            | CliCommand::ListClients { .. }
            | CliCommand::Keys { .. }
            | CliCommand::ServeRouter { .. }
            | CliCommand::StartRouter { .. }
            | CliCommand::ServeSession { .. }
            | CliCommand::ServePtySupervisor { .. }
            | CliCommand::Paste
            | CliCommand::ResumeSupport
            | CliCommand::PrintEnvironment => false,
        }
    }

    /// The typed action this subcommand requests: its `core:` action
    /// reference paired with the fully-built core [`Command`].
    ///
    /// `issuing_pane_id` is the pane this CLI runs in, when the routing layer
    /// sends the command to that pane's own session as an external command
    /// because it names `--client`, and `None` on every other route. A
    /// `--pane` flag wins over it: `resize-pane`, `scroll-pane`,
    /// `move-pane --direction`, `place-pane`, `undock-pane`, `dock-pane`,
    /// `pin-pane`, `unpin-pane`, `minimize-pane` and `restore-pane` given no
    /// `--pane` act on that pane. `minimize-pane --all` and
    /// `restore-pane --all` name no pane.
    ///
    /// `new_pane_direction` is this CLI's own `layout.new-pane-direction`
    /// setting, read from `koshi.kdl` by
    /// [`config::resolve_client_config`](koshi_link::config::resolve_client_config). A
    /// pane-opening verb given no `--direction` splits toward it.
    ///
    /// `None` for `actions run`, which [`build_actions_run_request`] builds,
    /// and for the verbs that are not actions — the lifecycle commands
    /// (`list-sessions`, `kill-session`, `join`, `detach`, `doctor`), the
    /// read-only discovery and local queries (`inspect`, the `list-*` verbs,
    /// `actions list`, `actions explain`, `keys`, `config`, and the `debug`
    /// dumps), `update`,
    /// `restart-servers`, `version`, `server-version`, `invite`, `autostart`, `remote`, and the
    /// hidden `serve-router`, `start-router`, `serve-session`,
    /// `serve-pty-supervisor`, `resume-support` and `print-environment`.
    #[must_use]
    pub fn build_action_command(
        &self,
        issuing_pane_id: Option<PaneId>,
        new_pane_direction: Direction,
    ) -> Option<(ActionReference, Command)> {
        let (action_name, command) = match self {
            CliCommand::NewPane { new_pane_flags } => (
                "new-pane",
                Command::NewPane(new_pane_flags.build_new_pane_args(new_pane_direction, None)),
            ),
            CliCommand::ClosePane {
                pane_id,
                should_force_close,
                should_close_floating_pane: false,
            } => (
                "close-pane",
                Command::ClosePane(ClosePaneArgs {
                    pane_id: *pane_id,
                    should_force_close: *should_force_close,
                    should_kill_process_tree: false,
                }),
            ),
            CliCommand::ClosePane {
                pane_id,
                should_force_close,
                should_close_floating_pane: true,
            } => (
                "close-pane",
                Command::CloseFloatingPane(CloseFloatingPaneArgs {
                    pane_id: *pane_id,
                    should_force_close: *should_force_close,
                    should_kill_process_tree: false,
                }),
            ),
            CliCommand::ResizePane {
                direction,
                resize_amount_cells,
                pane_id,
                client_id: _,
            } => (
                "resize-pane",
                Command::ResizePane(ResizePaneArgs {
                    pane_id: pane_id.or(issuing_pane_id),
                    direction: Direction::from(*direction),
                    resize_amount_cells: *resize_amount_cells,
                }),
            ),
            CliCommand::MovePane {
                direction,
                pane_id,
                top_left_column,
                top_left_row,
                client_id: _,
            } => {
                // The parser takes either `--direction`, or `--x`, `--y` and
                // `--pane` together.
                match (direction, top_left_column, top_left_row, pane_id) {
                    (Some(direction), _, _, _) => (
                        "move-pane",
                        Command::MovePane(MovePaneArgs {
                            pane_id: pane_id.or(issuing_pane_id),
                            direction: Direction::from(*direction),
                        }),
                    ),
                    (None, Some(column), Some(row), Some(pane_id)) => (
                        "move-floating-pane",
                        Command::MoveFloatingPane(MoveFloatingPaneArgs {
                            pane_id: *pane_id,
                            top_left_cell: Point {
                                column: *column,
                                row: *row,
                            },
                        }),
                    ),
                    _ => unreachable!("clap requires --direction, or --x, --y and --pane"),
                }
            }
            CliCommand::PlacePane {
                pane_id,
                tab_reference,
                direction,
                stack_onto_pane_id,
                client_id: _,
            } => (
                "place-pane",
                Command::PlacePane(PlacePaneArgs {
                    source_pane_id: pane_id.or(issuing_pane_id),
                    placement_target: match stack_onto_pane_id {
                        Some(target_pane_id) => {
                            PanePlacementTarget::Tiled(TiledPlacementTarget::Stack {
                                target_pane_id: *target_pane_id,
                            })
                        }
                        None => PanePlacementTarget::TabSide {
                            tab_reference: tab_reference.clone(),
                            direction: direction
                                .map(Direction::from)
                                .expect("clap requires --direction without --stack-onto"),
                        },
                    },
                }),
            ),
            CliCommand::UndockPane {
                pane_id,
                top_left_column,
                top_left_row,
                client_id: _,
            } => {
                let top_left_cell = top_left_column
                    .zip(*top_left_row)
                    .map(|(column, row)| Point { column, row });
                (
                    "undock-pane",
                    Command::PlacePane(PlacePaneArgs {
                        source_pane_id: pane_id.or(issuing_pane_id),
                        placement_target: PanePlacementTarget::Floating { top_left_cell },
                    }),
                )
            }
            CliCommand::DockPane {
                pane_id,
                tab_reference,
                direction,
                stack_onto_pane_id,
                should_dock_floating_pane,
                client_id: _,
            } => {
                let direction = direction.map_or(Direction::Right, Direction::from);
                let source_pane_id = pane_id.or(issuing_pane_id);
                let stack_target = stack_onto_pane_id
                    .map(|target_pane_id| TiledPlacementTarget::Stack { target_pane_id });
                let tab_reference = tab_reference.clone();
                let command = if *should_dock_floating_pane {
                    Command::DockFloatingPane(DockFloatingPaneArgs {
                        pane_id: source_pane_id,
                        dock_destination: stack_target.map_or(
                            DockDestination::TabSide {
                                tab_reference,
                                direction,
                            },
                            DockDestination::Tiled,
                        ),
                    })
                } else {
                    Command::PlacePane(PlacePaneArgs {
                        source_pane_id,
                        placement_target: stack_target.map_or(
                            PanePlacementTarget::TabSide {
                                tab_reference,
                                direction,
                            },
                            PanePlacementTarget::Tiled,
                        ),
                    })
                };
                ("dock-pane", command)
            }
            CliCommand::PinPane {
                pane_id,
                client_id: _,
            } => (
                "pin-pane",
                Command::SetFloatingPanePinned(SetFloatingPanePinnedArgs {
                    pane_id: pane_id.or(issuing_pane_id),
                    is_pinned: true,
                }),
            ),
            CliCommand::UnpinPane {
                pane_id,
                client_id: _,
            } => (
                "unpin-pane",
                Command::SetFloatingPanePinned(SetFloatingPanePinnedArgs {
                    pane_id: pane_id.or(issuing_pane_id),
                    is_pinned: false,
                }),
            ),
            CliCommand::MinimizePane {
                pane_id,
                should_minimize_all_floating_panes,
                client_id: _,
            } => build_floating_pane_minimize_action(
                pane_id.or(issuing_pane_id),
                *should_minimize_all_floating_panes,
                true,
            ),
            CliCommand::RestorePane {
                pane_id,
                should_restore_all_floating_panes,
                client_id: _,
            } => build_floating_pane_minimize_action(
                pane_id.or(issuing_pane_id),
                *should_restore_all_floating_panes,
                false,
            ),
            CliCommand::ScrollPane {
                scroll_line_count,
                pane_id,
                client_id: _,
            } => (
                "scroll-pane",
                Command::ScrollPane(ScrollPaneArgs {
                    pane_id: pane_id.or(issuing_pane_id),
                    scroll_line_count: *scroll_line_count,
                }),
            ),
            CliCommand::TogglePaneFullscreen { client_id: _ } => (
                "toggle-pane-fullscreen",
                Command::TogglePaneFullscreen(TogglePaneFullscreenArgs::default()),
            ),
            CliCommand::Input {
                input_text,
                pane_id,
                should_leave_input_at_prompt,
            } => {
                // The text alone sits at the shell prompt; the text plus `\r`,
                // the byte the Enter key sends, runs as a line.
                let mut pane_input_bytes = input_text.clone().into_bytes();
                if !should_leave_input_at_prompt {
                    pane_input_bytes.push(b'\r');
                }
                (
                    "write-to-pane",
                    Command::WriteToPane(WriteToPaneArgs {
                        pane_id: *pane_id,
                        pane_input_bytes,
                    }),
                )
            }
            CliCommand::NewTab {
                session_reference: _,
                client_id,
            } => (
                "new-tab",
                Command::NewTab(NewTabArgs {
                    working_directory: None,
                    client_id: *client_id,
                }),
            ),
            CliCommand::CloseTab {
                tab_reference,
                session_reference: _,
                should_force_close,
            } => (
                "close-tab",
                Command::CloseTab(CloseTabArgs {
                    tab_reference: tab_reference.clone(),
                    should_force_close: *should_force_close,
                    should_kill_process_tree: false,
                }),
            ),
            CliCommand::NextTab { client_id } => (
                "next-tab",
                Command::FocusTab(FocusTabArgs {
                    focus_target: TabTarget::Next,
                    client_id: *client_id,
                }),
            ),
            CliCommand::PreviousTab { client_id } => (
                "previous-tab",
                Command::FocusTab(FocusTabArgs {
                    focus_target: TabTarget::Previous,
                    client_id: *client_id,
                }),
            ),
            CliCommand::MoveTab {
                tab_index,
                tab_reference,
            } => (
                "move-tab",
                Command::MoveTab(MoveTabArgs {
                    tab_reference: tab_reference.clone(),
                    target_tab_index: *tab_index,
                }),
            ),
            CliCommand::FocusTab {
                tab_index,
                tab_reference,
                client_id,
            } => {
                // The parser enforces exactly one of the two flags.
                let focus_target = match (tab_index, tab_reference) {
                    (Some(tab_index), None) => TabTarget::Index(*tab_index),
                    (None, Some(tab_reference)) => TabTarget::Tab(tab_reference.clone()),
                    _ => unreachable!("clap enforces exactly one of --index and --tab"),
                };
                (
                    "focus-tab",
                    Command::FocusTab(FocusTabArgs {
                        focus_target,
                        client_id: *client_id,
                    }),
                )
            }
            CliCommand::FocusPane {
                pane_id,
                should_focus_next_floating_pane,
                should_focus_previous_floating_pane,
                client_id,
            } => {
                // The parser takes exactly one of `--pane`, `--next-floating`
                // and `--previous-floating`.
                let (action_name, focus_target) = match (
                    pane_id,
                    should_focus_next_floating_pane,
                    should_focus_previous_floating_pane,
                ) {
                    (Some(pane_id), false, false) => ("focus-pane", FocusTarget::Pane(*pane_id)),
                    (None, true, false) => {
                        ("focus-next-floating-pane", FocusTarget::NextFloatingPane)
                    }
                    (None, false, true) => (
                        "focus-previous-floating-pane",
                        FocusTarget::PreviousFloatingPane,
                    ),
                    _ => unreachable!(
                        "clap takes exactly one of --pane, --next-floating and --previous-floating"
                    ),
                };
                (
                    action_name,
                    Command::FocusPane(FocusPaneArgs {
                        focus_target,
                        client_id: *client_id,
                    }),
                )
            }
            CliCommand::Lock { client_id } => (
                "lock",
                Command::SetLockMode(LockModeArgs {
                    is_locked: true,
                    client_id: *client_id,
                }),
            ),
            CliCommand::Unlock { client_id } => (
                "unlock",
                Command::SetLockMode(LockModeArgs {
                    is_locked: false,
                    client_id: *client_id,
                }),
            ),
            CliCommand::ToggleLock { client_id } => (
                "toggle-lock",
                Command::ToggleLockMode(ToggleLockModeArgs {
                    client_id: *client_id,
                }),
            ),
            CliCommand::Run {
                new_pane_flags,
                command_arguments,
            } => (
                "run",
                Command::NewPane(new_pane_flags.build_new_pane_args(
                    new_pane_direction,
                    Some(build_spawn_spec_from_arguments(command_arguments)),
                )),
            ),
            CliCommand::ListSessions { .. }
            | CliCommand::KillSession { .. }
            | CliCommand::Attach { .. }
            | CliCommand::Detach { .. }
            | CliCommand::Doctor { .. }
            | CliCommand::Config { .. }
            | CliCommand::Invite { .. }
            | CliCommand::Autostart { .. }
            | CliCommand::Join { .. }
            | CliCommand::Remote { .. }
            | CliCommand::Forward { .. }
            | CliCommand::Folder { .. }
            | CliCommand::Open { .. }
            | CliCommand::Download { .. }
            | CliCommand::Upload { .. }
            | CliCommand::Debug { .. }
            | CliCommand::Update
            | CliCommand::RestartServers
            | CliCommand::Version { .. }
            | CliCommand::ServerVersion { .. }
            | CliCommand::Actions { .. }
            | CliCommand::Inspect { .. }
            | CliCommand::ListTabs { .. }
            | CliCommand::ListPanes { .. }
            | CliCommand::ListClients { .. }
            | CliCommand::Keys { .. }
            | CliCommand::ServeRouter { .. }
            | CliCommand::StartRouter { .. }
            | CliCommand::ServeSession { .. }
            | CliCommand::ServePtySupervisor { .. }
            | CliCommand::Paste
            | CliCommand::ResumeSupport
            | CliCommand::PrintEnvironment => return None,
        };
        let action_reference = ActionReference::from_core_action_name(action_name)
            .expect("CLI action names are constants satisfying the action-name grammar");
        Some((action_reference, command))
    }

    /// What this action verb sends its session: `actions_run_request`, which
    /// [`build_actions_run_request`] built for `actions run`, else the
    /// command [`Self::build_action_command`] builds for `issuing_pane_id`
    /// and `new_pane_direction`.
    ///
    /// # Panics
    /// When this verb is not an action ([`Self::is_action_verb`]) and
    /// `actions_run_request` is `None`.
    #[must_use]
    pub fn build_session_request(
        &self,
        issuing_pane_id: Option<PaneId>,
        new_pane_direction: Direction,
        actions_run_request: Option<SessionRequest>,
    ) -> SessionRequest {
        if let Some(actions_run_request) = actions_run_request {
            return actions_run_request;
        }
        let (_, action_command) = self
            .build_action_command(issuing_pane_id, new_pane_direction)
            .expect("only an action verb is sent to a session");
        SessionRequest::Command(Box::new(action_command))
    }

    /// Every flag of this invocation that chooses the session it goes to.
    #[must_use]
    pub fn build_session_target(&self) -> SessionTarget {
        SessionTarget {
            session_reference: self.get_target_session_reference().cloned(),
            pane_id: self.get_target_pane_id(),
            tab_reference: self.get_target_tab_reference().cloned(),
            client_id: self.get_target_client_id(),
            session_choice_flags: self
                .list_session_choice_flags()
                .iter()
                .map(|session_choice_flag| session_choice_flag.to_string())
                .collect(),
        }
    }

    /// The `--session` flag of this invocation, for the verbs that take one.
    /// The routing layer reads it to pick which running session the command
    /// is sent to.
    #[must_use]
    pub fn get_target_session_reference(&self) -> Option<&SessionReference> {
        match self {
            CliCommand::NewPane { new_pane_flags } | CliCommand::Run { new_pane_flags, .. } => {
                new_pane_flags.session_reference.as_ref()
            }
            CliCommand::NewTab {
                session_reference, ..
            }
            | CliCommand::CloseTab {
                session_reference, ..
            } => session_reference.as_ref(),
            _ => None,
        }
    }

    /// The `--tab` flag of this invocation, for the verbs that take one. It
    /// picks the session that holds the tab, and that session resolves a name.
    #[must_use]
    pub fn get_target_tab_reference(&self) -> Option<&TabReference> {
        match self {
            CliCommand::NewPane { new_pane_flags } | CliCommand::Run { new_pane_flags, .. } => {
                new_pane_flags.tab_reference.as_ref()
            }
            CliCommand::CloseTab { tab_reference, .. }
            | CliCommand::MoveTab { tab_reference, .. }
            | CliCommand::FocusTab { tab_reference, .. }
            | CliCommand::PlacePane { tab_reference, .. }
            | CliCommand::DockPane { tab_reference, .. } => tab_reference.as_ref(),
            _ => None,
        }
    }

    /// The explicit pane this invocation names, for the verbs that take one.
    /// The routing layer reads it to find the session owning that pane.
    #[must_use]
    pub fn get_target_pane_id(&self) -> Option<PaneId> {
        match self {
            CliCommand::NewPane { new_pane_flags } | CliCommand::Run { new_pane_flags, .. } => {
                new_pane_flags.pane_id
            }
            CliCommand::ClosePane { pane_id, .. }
            | CliCommand::ResizePane { pane_id, .. }
            | CliCommand::ScrollPane { pane_id, .. }
            | CliCommand::Input { pane_id, .. }
            | CliCommand::MovePane { pane_id, .. }
            | CliCommand::UndockPane { pane_id, .. }
            | CliCommand::PinPane { pane_id, .. }
            | CliCommand::UnpinPane { pane_id, .. }
            | CliCommand::MinimizePane { pane_id, .. }
            | CliCommand::RestorePane { pane_id, .. }
            | CliCommand::FocusPane { pane_id, .. } => *pane_id,
            CliCommand::PlacePane {
                pane_id,
                stack_onto_pane_id,
                ..
            }
            | CliCommand::DockPane {
                pane_id,
                stack_onto_pane_id,
                ..
            } => pane_id.or(*stack_onto_pane_id),
            _ => None,
        }
    }

    /// The explicit client this invocation names, for the verbs that take
    /// one. The routing layer reads it to find the session that client is
    /// attached to.
    #[must_use]
    pub fn get_target_client_id(&self) -> Option<ClientId> {
        match self {
            CliCommand::NewPane { new_pane_flags } | CliCommand::Run { new_pane_flags, .. } => {
                new_pane_flags.client_id
            }
            CliCommand::NewTab { client_id, .. }
            | CliCommand::NextTab { client_id }
            | CliCommand::PreviousTab { client_id }
            | CliCommand::FocusTab { client_id, .. }
            | CliCommand::FocusPane { client_id, .. }
            | CliCommand::Lock { client_id }
            | CliCommand::Unlock { client_id }
            | CliCommand::ToggleLock { client_id }
            | CliCommand::TogglePaneFullscreen { client_id }
            | CliCommand::ScrollPane { client_id, .. }
            | CliCommand::ResizePane { client_id, .. }
            | CliCommand::MovePane { client_id, .. }
            | CliCommand::PlacePane { client_id, .. }
            | CliCommand::UndockPane { client_id, .. }
            | CliCommand::DockPane { client_id, .. }
            | CliCommand::PinPane { client_id, .. }
            | CliCommand::UnpinPane { client_id, .. }
            | CliCommand::MinimizePane { client_id, .. }
            | CliCommand::RestorePane { client_id, .. }
            | CliCommand::Actions {
                command: ActionsCommand::Run { client_id, .. },
            } => *client_id,
            _ => None,
        }
    }

    /// The client that rides on this invocation's source
    /// ([`CommandSource::ExternalCli`](koshi_core::command::CommandSource::ExternalCli)).
    /// `toggle-pane-fullscreen`, `scroll-pane`, `resize-pane`, `move-pane`,
    /// `place-pane`, `undock-pane`, `dock-pane`, `pin-pane`, `unpin-pane`,
    /// `minimize-pane` and `restore-pane`, whose commands carry no client,
    /// answer their `--client` value. `actions run` answers its `--client`
    /// value too, which [`build_actions_run_request`] also puts in a
    /// command's own client argument. Every other verb answers `None`, and a
    /// client-taking one puts its client in the command's own arguments,
    /// which travel on both routes.
    /// [`CommandSource::InSessionCli`](koshi_core::command::CommandSource::InSessionCli)
    /// carries no client, and a command with one here never takes the
    /// in-session route ([`crate::targeting::resolve_command_route`]).
    #[must_use]
    pub fn get_source_client_id(&self) -> Option<ClientId> {
        match self {
            CliCommand::TogglePaneFullscreen { client_id }
            | CliCommand::ScrollPane { client_id, .. }
            | CliCommand::ResizePane { client_id, .. }
            | CliCommand::MovePane { client_id, .. }
            | CliCommand::PlacePane { client_id, .. }
            | CliCommand::UndockPane { client_id, .. }
            | CliCommand::DockPane { client_id, .. }
            | CliCommand::PinPane { client_id, .. }
            | CliCommand::UnpinPane { client_id, .. }
            | CliCommand::MinimizePane { client_id, .. }
            | CliCommand::RestorePane { client_id, .. }
            | CliCommand::Actions {
                command: ActionsCommand::Run { client_id, .. },
            } => *client_id,
            _ => None,
        }
    }

    /// The flags of this action verb that pick the session it goes to, as
    /// the routing layer's refusal names them when several sessions run and
    /// none is picked: `koshi lock` gives `["--client <client-id>"]`. Every
    /// verb that is not an action gives no flag.
    #[must_use]
    pub fn list_session_choice_flags(&self) -> &'static [&'static str] {
        match self {
            CliCommand::NewPane { .. } | CliCommand::Run { .. } => &[
                SESSION_CHOICE_FLAG,
                TAB_CHOICE_FLAG,
                PANE_CHOICE_FLAG,
                CLIENT_CHOICE_FLAG,
            ],
            CliCommand::NewTab { .. } => &[SESSION_CHOICE_FLAG, CLIENT_CHOICE_FLAG],
            CliCommand::CloseTab { .. } => &[SESSION_CHOICE_FLAG, TAB_CHOICE_FLAG],
            CliCommand::PlacePane { .. } | CliCommand::DockPane { .. } => {
                &[TAB_CHOICE_FLAG, PANE_CHOICE_FLAG, CLIENT_CHOICE_FLAG]
            }
            CliCommand::FocusTab { .. } => &[TAB_CHOICE_FLAG, CLIENT_CHOICE_FLAG],
            CliCommand::MoveTab { .. } => &[TAB_CHOICE_FLAG],
            CliCommand::ResizePane { .. }
            | CliCommand::MovePane { .. }
            | CliCommand::UndockPane { .. }
            | CliCommand::PinPane { .. }
            | CliCommand::UnpinPane { .. }
            | CliCommand::MinimizePane { .. }
            | CliCommand::RestorePane { .. }
            | CliCommand::ScrollPane { .. }
            | CliCommand::FocusPane { .. } => &[PANE_CHOICE_FLAG, CLIENT_CHOICE_FLAG],
            CliCommand::ClosePane { .. } | CliCommand::Input { .. } => &[PANE_CHOICE_FLAG],
            CliCommand::TogglePaneFullscreen { .. }
            | CliCommand::NextTab { .. }
            | CliCommand::PreviousTab { .. }
            | CliCommand::Lock { .. }
            | CliCommand::Unlock { .. }
            | CliCommand::ToggleLock { .. }
            | CliCommand::Actions {
                command: ActionsCommand::Run { .. },
            } => &[CLIENT_CHOICE_FLAG],
            CliCommand::Actions {
                command: ActionsCommand::List { .. } | ActionsCommand::Explain { .. },
            }
            | CliCommand::ListSessions { .. }
            | CliCommand::KillSession { .. }
            | CliCommand::Attach { .. }
            | CliCommand::Detach { .. }
            | CliCommand::Doctor { .. }
            | CliCommand::Config { .. }
            | CliCommand::Invite { .. }
            | CliCommand::Autostart { .. }
            | CliCommand::Join { .. }
            | CliCommand::Remote { .. }
            | CliCommand::Forward { .. }
            | CliCommand::Folder { .. }
            | CliCommand::Open { .. }
            | CliCommand::Download { .. }
            | CliCommand::Upload { .. }
            | CliCommand::Debug { .. }
            | CliCommand::Update
            | CliCommand::RestartServers
            | CliCommand::Version { .. }
            | CliCommand::ServerVersion { .. }
            | CliCommand::Inspect { .. }
            | CliCommand::ListTabs { .. }
            | CliCommand::ListPanes { .. }
            | CliCommand::ListClients { .. }
            | CliCommand::Keys { .. }
            | CliCommand::ServeRouter { .. }
            | CliCommand::StartRouter { .. }
            | CliCommand::ServeSession { .. }
            | CliCommand::ServePtySupervisor { .. }
            | CliCommand::Paste
            | CliCommand::ResumeSupport
            | CliCommand::PrintEnvironment => &[],
        }
    }

    /// The flags of this action verb that name the client it acts for, as a
    /// rejection's help names them when several clients are attached and the
    /// command named none. A verb that takes `--client` gives that flag
    /// alone. `koshi move-tab` and `koshi close-tab` give `--tab`, and
    /// `koshi close-pane` and `koshi input` give `--pane`. `koshi new-pane`
    /// and `koshi run` give `--pane`, `--tab` and `--client`, and give
    /// `--client` alone with `--floating`, `--pane` or `--tab`.
    /// Every other verb gives no flag.
    ///
    /// Example: `koshi new-tab --session work` gives
    /// `["--client <client-id>"]`.
    #[must_use]
    pub fn list_client_choice_flags(&self) -> &'static [&'static str] {
        match self {
            CliCommand::MoveTab { .. } | CliCommand::CloseTab { .. } => &[TAB_CHOICE_FLAG],
            CliCommand::ClosePane { .. } | CliCommand::Input { .. } => &[PANE_CHOICE_FLAG],
            CliCommand::NewPane { new_pane_flags } | CliCommand::Run { new_pane_flags, .. }
                if !new_pane_flags.should_float
                    && new_pane_flags.pane_id.is_none()
                    && new_pane_flags.tab_reference.is_none() =>
            {
                &[PANE_CHOICE_FLAG, TAB_CHOICE_FLAG, CLIENT_CHOICE_FLAG]
            }
            _ if self
                .list_session_choice_flags()
                .contains(&CLIENT_CHOICE_FLAG) =>
            {
                &[CLIENT_CHOICE_FLAG]
            }
            _ => &[],
        }
    }

    /// The help a rejected command prints, naming the flags that pick its
    /// target when several clients or none are attached and the command named
    /// none.
    ///
    /// `koshi move-tab --index 2` with two clients gives `several clients are
    /// attached. Pass --tab <name-or-id>`, and `koshi lock` gives `several
    /// clients are attached. Pass --client <client-id>`. With no client, the
    /// first gives `pass --tab <name-or-id>`, and the second gives `the command
    /// acts on an attached terminal. Attach one first`.
    #[must_use]
    pub fn format_command_rejection_help(
        command: &CliCommand,
        reason: RejectReason,
        help: Option<String>,
    ) -> Option<String> {
        let choice_flags = command.list_client_choice_flags();
        if reason == RejectReason::TargetAmbiguous
            && help.as_deref() == Some(SEVERAL_CLIENTS_ATTACHED_HELP)
            && !choice_flags.is_empty()
        {
            return Some(format!(
                "{SEVERAL_CLIENTS_ATTACHED_HELP}. Pass {}",
                choice_flags.join(" or ")
            ));
        }
        if reason == RejectReason::NoClientAttached && help.is_none() {
            let target_flags: Vec<&str> = choice_flags
                .iter()
                .copied()
                .filter(|choice_flag| *choice_flag != CLIENT_CHOICE_FLAG)
                .collect();
            return Some(if target_flags.is_empty() {
                "the command acts on an attached terminal. Attach one first".to_string()
            } else {
                format!("pass {}", target_flags.join(" or "))
            });
        }
        help
    }

    /// Whether this is a discovery query: a `list-*` verb or an `inspect`
    /// form.
    #[must_use]
    pub fn is_discovery_query(&self) -> bool {
        matches!(
            self,
            CliCommand::ListSessions { .. }
                | CliCommand::ListTabs { .. }
                | CliCommand::ListPanes { .. }
                | CliCommand::ListClients { .. }
                | CliCommand::Inspect { .. }
        )
    }

    /// Whether this command runs with `--remote`: an action verb, a discovery
    /// query, `join`, `attach`, `detach`, `kill-session`, `server-version`,
    /// `download`, `upload` and `forward`.
    #[must_use]
    pub fn can_run_on_server(&self) -> bool {
        self.is_action_verb()
            || self.is_discovery_query()
            || matches!(
                self,
                CliCommand::Join { .. }
                    | CliCommand::Attach { .. }
                    | CliCommand::Detach { .. }
                    | CliCommand::KillSession { .. }
                    | CliCommand::ServerVersion { .. }
                    | CliCommand::Download { .. }
                    | CliCommand::Upload { .. }
                    | CliCommand::Forward { .. }
            )
    }

    /// The `<user id>/<session id>` this command names its session with, or
    /// `None`.
    ///
    /// # Errors
    /// The parse failure of a `join` or `detach` argument with any other `/`.
    pub fn find_owned_session_argument(&self) -> Result<Option<OwnedSessionId>, String> {
        let session_reference = match self {
            CliCommand::Join {
                session_argument: Some(session_text),
                ..
            }
            | CliCommand::Detach {
                detach_target: Some(session_text),
                ..
            } => return parse_owned_session_id(session_text),
            CliCommand::KillSession { session_reference }
            | CliCommand::ServerVersion {
                session_reference, ..
            }
            | CliCommand::Forward {
                session_reference, ..
            } => session_reference.as_ref(),
            _ => self
                .get_target_session_reference()
                .or_else(|| self.get_discovery_session_reference()),
        };
        match session_reference {
            Some(SessionReference::OwnedSessionId(owned_session_id)) => Ok(Some(*owned_session_id)),
            _ => Ok(None),
        }
    }

    /// The one session a discovery query is scoped to, by id or name: a
    /// listing's `--session` flag, or the session an `inspect session` names.
    /// Every other query spans all running sessions.
    #[must_use]
    pub fn get_discovery_session_reference(&self) -> Option<&SessionReference> {
        match self {
            CliCommand::ListTabs {
                session_reference, ..
            }
            | CliCommand::ListPanes {
                session_reference, ..
            }
            | CliCommand::ListClients {
                session_reference, ..
            } => session_reference.as_ref(),
            CliCommand::Inspect {
                inspect_target:
                    InspectTarget::Session {
                        session_reference, ..
                    },
            } => Some(session_reference),
            _ => None,
        }
    }
}

/// The action name and command of `minimize-pane` (`is_minimized: true`) and
/// `restore-pane` (`false`). With `should_apply_to_all_floating_panes`:
/// `minimize-all-floating-panes` or `restore-all-floating-panes` with
/// [`Command::SetAllFloatingPanesMinimized`]. Else `minimize-pane` or
/// `restore-pane` with [`Command::SetFloatingPaneMinimized`] for `pane_id`.
fn build_floating_pane_minimize_action(
    pane_id: Option<PaneId>,
    should_apply_to_all_floating_panes: bool,
    is_minimized: bool,
) -> (&'static str, Command) {
    if should_apply_to_all_floating_panes {
        let action_name = if is_minimized {
            "minimize-all-floating-panes"
        } else {
            "restore-all-floating-panes"
        };
        return (
            action_name,
            Command::SetAllFloatingPanesMinimized(SetAllFloatingPanesMinimizedArgs {
                is_minimized,
            }),
        );
    }
    let action_name = if is_minimized {
        "minimize-pane"
    } else {
        "restore-pane"
    };
    (
        action_name,
        Command::SetFloatingPaneMinimized(SetFloatingPaneMinimizedArgs {
            pane_id,
            is_minimized,
        }),
    )
}

/// The action `action_reference_text` names, as a bare name (`next-tab`) or a
/// full ref (`core:next-tab`). `None` for text that is neither, such as
/// `plugin:next-tab` or `Next Tab`.
#[must_use]
pub fn parse_action_reference_text(action_reference_text: &str) -> Option<ActionReference> {
    if action_reference_text.contains(':') {
        return action_reference_text.parse().ok();
    }
    ActionReference::from_core_action_name(action_reference_text).ok()
}

/// What `koshi actions run <action_reference_text>` sends its session: the
/// command a key bound to the action builds, or the viewer-local action
/// itself. With `client_id`, a command that has its own client argument
/// carries `client_id` there: `core:lock` builds
/// `SetLockMode { is_locked: true, client_id: Some(client_id) }`.
///
/// `new_pane_direction` and `scroll_line_count` are this CLI's own
/// `layout.new-pane-direction` and `mouse.scroll-line-count`: `core:new-pane`
/// splits toward the direction, and `core:scroll-pane-up` scrolls that many
/// lines.
///
/// # Errors
/// [`CliError::UnknownAction`] for text that names no action, as
/// `koshi actions explain` gives it. [`CliError::InvalidArgs`] for an action
/// whose command takes arguments, naming the verb that supplies them:
/// `core:focus-tab takes arguments; run koshi focus-tab`.
pub fn build_actions_run_request(
    action_reference_text: &str,
    client_id: Option<ClientId>,
    new_pane_direction: Direction,
    scroll_line_count: u16,
) -> Result<SessionRequest, CliError> {
    let build_unknown_action_error = || CliError::UnknownAction {
        action_name: action_reference_text.to_string(),
    };
    let action_reference = parse_action_reference_text(action_reference_text)
        .ok_or_else(build_unknown_action_error)?;
    let dispatch_plan = match resolve_action_with_scroll_line_count(
        &action_reference,
        &ActionRegistry::new(),
        new_pane_direction,
        scroll_line_count,
    ) {
        Ok(dispatch_plan) => dispatch_plan,
        Err(ResolveError::Unregistered { .. }) => return Err(build_unknown_action_error()),
        Err(ResolveError::ArgumentsRequired { action_reference }) => {
            return Err(CliError::InvalidArgs {
                detail: format!(
                    "{action_reference} takes arguments. Run {}",
                    format_argument_verb_invocation(&action_reference)
                ),
            })
        }
    };
    let mut action_command = match dispatch_plan {
        DispatchPlan::Command(action_command) => *action_command,
        DispatchPlan::ClientAction(_) => {
            return Ok(SessionRequest::ClientAction(action_reference));
        }
    };
    let Some(target_client_id) = client_id else {
        return Ok(SessionRequest::Command(Box::new(action_command)));
    };
    let command_client_id = match &mut action_command {
        Command::NewPane(NewPaneArgs { client_id, .. })
        | Command::FocusPane(FocusPaneArgs { client_id, .. })
        | Command::NewTab(NewTabArgs { client_id, .. })
        | Command::FocusTab(FocusTabArgs { client_id, .. })
        | Command::ToggleLockMode(ToggleLockModeArgs { client_id })
        | Command::SetLockMode(LockModeArgs { client_id, .. })
        | Command::Quit(QuitArgs { client_id })
        | Command::Detach(DetachArgs { client_id })
        | Command::SwitchSession(SwitchSessionArgs { client_id, .. }) => client_id,
        Command::ClosePane(_)
        | Command::CloseFloatingPane(_)
        | Command::ResizePane(_)
        | Command::CloseTab(_)
        | Command::WriteToPane(_)
        | Command::ToggleMouseSelect
        | Command::Visual(_)
        | Command::TogglePaneFullscreen(_)
        | Command::TogglePaneFloating
        | Command::DockFloatingPane(_)
        | Command::MoveTab(_)
        | Command::MovePane(_)
        | Command::PlacePane(_)
        | Command::ScrollPane(_)
        | Command::MoveFloatingPane(_)
        | Command::SetFloatingPanePinned(_)
        | Command::ToggleFloatingPanePinned(_)
        | Command::SetFloatingPaneMinimized(_)
        | Command::ToggleFloatingPaneMinimized(_)
        | Command::SetAllFloatingPanesMinimized(_)
        | Command::ToggleAllFloatingPanesMinimized
        | Command::KillSession
        | Command::DetachAll => return Ok(SessionRequest::Command(Box::new(action_command))),
    };
    *command_client_id = Some(target_client_id);
    Ok(SessionRequest::Command(Box::new(action_command)))
}

/// The `koshi` verb that supplies the arguments `action_reference` takes:
/// `koshi focus-tab` for `core:focus-tab`, `koshi input` for
/// `core:write-to-pane`, and `koshi move-pane --x --y` for
/// `core:move-floating-pane`. Every other action gives the verb of its own
/// name.
#[must_use]
pub fn format_argument_verb_invocation(action_reference: &ActionReference) -> String {
    let cli_verb_text = match action_reference.action_name.get_name() {
        "write-to-pane" => "input",
        "move-floating-pane" => "move-pane --x --y",
        action_name => action_name,
    };
    format!("koshi {cli_verb_text}")
}

impl NewPaneFlags {
    /// The `NewPane` arguments these flags ask for, running `spawn_spec`, or
    /// the shell when it is `None`.
    ///
    /// With `--floating`, the new pane floats: at `--x`/`--y` when given, at
    /// `--cols` by `--rows` when given, pinned with `--pinned`. Else it joins
    /// the stack of `--pane` with `--stacked`, else `--pane` splits toward
    /// `--direction`, or toward `new_pane_direction` when `--direction` is
    /// absent. The tab is the one `--tab` names. The working directory stays
    /// empty.
    fn build_new_pane_args(
        &self,
        new_pane_direction: Direction,
        spawn_spec: Option<SpawnSpec>,
    ) -> NewPaneArgs {
        let source_pane_id = self.pane_id;
        let tab_reference = self.tab_reference.clone();
        let placement = if self.should_float {
            let size = self
                .floating_pane_width
                .zip(self.floating_pane_height)
                .map(|(width, height)| FloatingPaneSize { width, height });
            let top_left_cell = self
                .top_left_column
                .zip(self.top_left_row)
                .map(|(column, row)| Point { column, row });
            NewPanePlacement::Floating {
                size,
                top_left_cell,
                is_pinned: self.should_pin,
            }
        } else if self.should_stack {
            NewPanePlacement::Stacked {
                source_pane_id,
                tab_reference,
            }
        } else {
            NewPanePlacement::Split {
                source_pane_id,
                tab_reference,
                direction: self
                    .direction
                    .map(Direction::from)
                    .unwrap_or(new_pane_direction),
            }
        };
        NewPaneArgs {
            placement,
            working_directory: None,
            spawn_spec,
            client_id: self.client_id,
        }
    }
}

/// Build the [`SpawnSpec`] for a `run` invocation's trailing argv: the first
/// token is the program, the rest its arguments. The working directory and
/// environment stay empty: the session starts the program in the current
/// working directory of the pane it splits from, with the environment the
/// session process started with plus koshi's own variables.
///
/// Panics when `command_arguments` is empty.
fn build_spawn_spec_from_arguments(command_arguments: &[String]) -> SpawnSpec {
    let program = PathBuf::from(&command_arguments[0]);
    let shell_kind = ShellKind::from_program(&program);
    SpawnSpec {
        environment_variable_removals: Default::default(),
        program,
        arguments: command_arguments[1..].to_vec(),
        working_directory: None,
        environment_variables: BTreeMap::new(),
        shell_kind,
    }
}

/// Wrap a supervisor secret argument in a [`ConnectionToken`], whose `Debug`
/// writes `ConnectionToken(***)`. Every argument is taken.
fn parse_supervisor_token(
    supervisor_token_argument: &str,
) -> Result<ConnectionToken, std::convert::Infallible> {
    Ok(ConnectionToken::from_secret(supervisor_token_argument))
}

// Each id parser takes the id exactly as koshi prints it (`<prefix>-<uuid>`)
// or as a bare UUID. A value carrying another kind's prefix is rejected:
// `parse_pane_id("tab-<uuid>")` is an error, not a pane id.

/// Parse a session id argument into a [`SessionId`].
fn parse_session_id(session_argument: &str) -> Result<SessionId, String> {
    parse_prefixed_uuid(session_argument, "session").map(SessionId::from_uuid)
}

/// Parse a `--pane` flag value into a [`PaneId`].
pub(crate) fn parse_pane_id(pane_argument: &str) -> Result<PaneId, String> {
    parse_prefixed_uuid(pane_argument, "pane").map(PaneId::from_uuid)
}

/// Parse a `--client` flag value into a [`ClientId`].
fn parse_client_id(client_argument: &str) -> Result<ClientId, String> {
    parse_prefixed_uuid(client_argument, "client").map(ClientId::from_uuid)
}

/// Parse a `--cols` or `--rows` value: a cell count from `1` to `65535`
/// (`80` → `Cells(80)`), or a percent from `1` to `100` followed by `%`
/// (`60%` → `Percent(60)`).
fn parse_floating_pane_dimension(
    dimension_argument: &str,
) -> Result<FloatingPaneDimension, String> {
    if let Some(percent_digits) = dimension_argument.strip_suffix('%') {
        return match percent_digits.parse::<u8>().map(AxisPercent::try_from) {
            Ok(Ok(axis_percent)) => Ok(FloatingPaneDimension::Percent(axis_percent)),
            _ => Err(format!(
                "`{dimension_argument}` is not a percent from 1% to 100%"
            )),
        };
    }
    dimension_argument
        .parse::<NonZeroU16>()
        .map(FloatingPaneDimension::Cells)
        .map_err(|_| {
            format!(
                "`{dimension_argument}` is not a size. Give cells from 1 to 65535, like `80`, or a percent, like `60%`"
            )
        })
}

#[cfg(test)]
mod tests;
