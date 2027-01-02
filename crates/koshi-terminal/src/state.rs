//! Per-pane terminal state: screen buffers, cursor, pen style (the
//! foreground/background color and attributes applied to newly written
//! text), modes, per-screen Kitty keyboard flag stacks, horizontal tab stops,
//! title, reported working directory, shell integration state and facts,
//! image placements, prompt-row marks, scrollback, and the device-reply
//! queue.
//!
//! One [`TerminalState`] backs a single terminal pane; panes never share
//! buffers. The state travels inside a per-pane
//! [`TerminalEngine`](crate::engine::TerminalEngine) — the runtime owns the
//! `PaneId → TerminalEngine` map — and carries no identity of its own.
//! The VTE performer (see the `perform` submodule) mutates this model as PTY
//! output arrives; device queries in that output (DA/DSR/DECRQM — Device
//! Attributes, Device Status Report, and Request Mode queries) queue their
//! answer bytes on the state, which the runtime drains back into the PTY.
//!
//! The state's component types live in sibling submodules — the active
//! [`Screen`], the per-screen render state and its charset slots, the cursor
//! and its saved snapshot, the mode flags with their
//! [`MouseTracking`]/[`MouseEncoding`] levels, and the [`ReportedWorkingDirectory`]. The
//! ones a caller outside this crate can name are re-exported here, reachable
//! as `koshi_terminal::state::*`.

use std::cmp::min;
use std::collections::{HashMap, VecDeque};
use std::fmt::{Display, Formatter};
use std::sync::Arc;

use koshi_core::process::PtySize;
use koshi_core::program_status::{BlockedKind, ProgramStatusState};

use koshi_sixel::{SixelGraphic, SixelPalette};

use serde::de::Visitor;
use serde::{Deserialize, Serialize};

use crate::grid::row_snapshot::RowSnapshot;
use crate::grid::state::{Cell, CellRowGrid, Grid, RowMetadata};
use crate::scrollback::{CellRowScrollback, Scrollback, ScrollbackLimit};
use crate::selection::TextView;
use crate::style::{HyperlinkId, Style};

mod cursor;
pub(crate) mod hyperlink;
pub(crate) mod images;
mod keyboard;
mod modes;
mod perform;

pub use perform::notification::names_conemu_osc9_subcommand;
mod reflow;
mod render;
mod screen;
mod working_directory;

pub(crate) use cursor::{Cursor, SavedCursor};
pub(crate) use hyperlink::HyperlinkTable;
pub use hyperlink::{
    HyperlinkSnapshot, MAX_HYPERLINK_PROGRAM_ID_BYTE_COUNT, MAX_HYPERLINK_URI_BYTE_COUNT,
};
pub(crate) use images::SixelImageSource;
pub use images::{ImagePlacement, ImagePlacementError, ImagePlacementId};
pub(crate) use keyboard::KeyboardStack;
use modes::ResumeFormat4TerminalModes;
pub(crate) use modes::TerminalModes;
pub use modes::{CursorShape, MouseEncoding, MouseTracking};
use perform::notification::Osc99Notification;
pub(crate) use perform::osc::{OscText, OscTextCommand};
use perform::MAXIMUM_XTGETTCAP_REQUEST_BYTE_COUNT;
pub(crate) use render::{Charset, RenderState};
pub use screen::Screen;
pub use working_directory::ReportedWorkingDirectory;

/// The shell lifecycle point last reported through OSC 133.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
enum ShellIntegrationState {
    /// The shell is showing or returning to a prompt.
    #[default]
    Prompt,
    /// The shell has received command input.
    Input,
    /// The shell has started executing the command.
    Running,
}

/// The escape sequence a program's desktop notification arrived in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationSequence {
    /// `OSC 9`.
    Osc9,
    /// `OSC 777 ; notify`.
    Osc777,
    /// `OSC 99`.
    Osc99,
}

/// A fact a pane's program wrote in its output that koshi acts on outside the
/// screen: an OSC 133 command marker, a bell, a desktop notification, the
/// withdrawal of one, or a [`ProgramStatusFact`]. [`TerminalState`] keeps the
/// facts in the order the program wrote them until the engine caller takes
/// them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProgramFact {
    /// `OSC 133 ; B`: the shell entered its input prompt. The shell sends one
    /// for every prompt entry, including a repeated `B` while already in the
    /// prompt state.
    PromptInput,
    /// `OSC 133 ; C` while no command runs: the shell started a command.
    CommandStarted,
    /// `OSC 133 ; D` while a command runs: the shell finished it.
    /// `ESC ] 133 ; D ; 101 ST` gives `exit_code: Some(101)`, and
    /// `ESC ] 133 ; D ST` gives `exit_code: None`.
    CommandFinished {
        /// The exit code the shell reported, or `None` when it reported none.
        exit_code: Option<i32>,
    },
    /// A standalone BEL (`0x07`). A BEL that ends an OSC sequence is not a
    /// bell. A bell written while the newest fact not yet taken is a `Bell`
    /// adds no fact: 500 BEL bytes in one read give one `Bell`.
    Bell,
    /// A desktop notification: OSC 9, OSC 777 `notify`, or a finished OSC 99
    /// notification.
    Notify {
        /// The title, or `None` for OSC 9, which sends one string, and for a
        /// title that is empty after [`sanitize_reported_text`].
        ///
        /// [`sanitize_reported_text`]: koshi_core::text::sanitize_reported_text
        title: Option<String>,
        /// The text, at most [`MAX_REPORTED_TEXT_BYTE_COUNT`] bytes after
        /// [`sanitize_reported_text`]. Empty when the program sent none.
        ///
        /// [`MAX_REPORTED_TEXT_BYTE_COUNT`]: koshi_core::text::MAX_REPORTED_TEXT_BYTE_COUNT
        /// [`sanitize_reported_text`]: koshi_core::text::sanitize_reported_text
        body: String,
        /// The OSC 99 `i` key that names the notification, or `None` for OSC 9,
        /// OSC 777, and an OSC 99 notification with no `i`.
        notification_id: Option<String>,
        /// The escape sequence the notification arrived in.
        notification_sequence: NotificationSequence,
    },
    /// `OSC 99 ; i=<id> : p=close`: the program withdrew notification `<id>`.
    NotificationWithdrawn {
        /// The OSC 99 `i` key of the withdrawn notification.
        notification_id: String,
    },
    /// An OSC 7501 report or `clear`, an `OSC 133 ; A`, or a RIS.
    ProgramStatus(ProgramStatusFact),
}

/// What one OSC 7501 report or `clear`, one `OSC 133 ; A` or one RIS says
/// about the program status records of a pane. The terminal keeps no record.
///
/// `ESC ] 7501 ; state=working:id=deploy:progress=40:app=cargo ESC \` gives
/// `Reported { record_id: "deploy", program_status_state: Working,
/// blocked_kind: None, progress_percent: Some(40), app_name: Some("cargo"),
/// title: None, message: None }`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProgramStatusFact {
    /// A report that passed every limit of the Program Status Protocol.
    Reported {
        /// The record's path, such as `deploy/us-east`. Empty for the root
        /// record.
        record_id: String,
        /// The state the report names.
        program_status_state: ProgramStatusState,
        /// What the blocked program needs. `None` unless
        /// `program_status_state` is `Blocked`, and `None` when the report names no kind or an
        /// unknown one.
        blocked_kind: Option<BlockedKind>,
        /// 0 to 100. `None` unless `program_status_state` is `Working` or `Blocked`, and
        /// `None` when the report names no whole number from 0 to 100.
        progress_percent: Option<u8>,
        /// The `app` name, such as `cargo`: 1 to 32 bytes of
        /// `A-Z a-z 0-9 _ . + -`. `None` when the report names no `app`, or
        /// an `app` such as `a/b` that is not 1 to 32 of those bytes.
        app_name: Option<String>,
        /// The decoded `title` after [`sanitize_reported_text`]. `None` when
        /// the report names no title, or the text is empty after the filter.
        ///
        /// [`sanitize_reported_text`]: koshi_core::text::sanitize_reported_text
        title: Option<String>,
        /// The decoded `msg` after [`sanitize_reported_text`], at most
        /// [`MAX_REPORTED_TEXT_BYTE_COUNT`] bytes. `None` when the report
        /// names no message, or the text is empty after the filter.
        ///
        /// [`MAX_REPORTED_TEXT_BYTE_COUNT`]: koshi_core::text::MAX_REPORTED_TEXT_BYTE_COUNT
        /// [`sanitize_reported_text`]: koshi_core::text::sanitize_reported_text
        message: Option<String>,
    },
    /// `state=clear`: the program removed the record `record_id` and every
    /// record beneath it. An empty `record_id` names the root record, which
    /// every record is beneath.
    Cleared {
        /// The path of the removed record, such as `deploy`. Empty for the
        /// root record.
        record_id: String,
    },
    /// `OSC 133 ; A`: a shell prompt started.
    PromptStarted,
    /// RIS (`ESC c`): the terminal reset.
    TerminalReset,
}

/// The cells of the alternate screen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum AlternateScreen {
    /// No grid is held. Every cell is
    /// [`Cell::build_blank_with_style`]`(fill_style)`, every row has a hard
    /// end and no prompt mark, and the size is the primary screen's. The
    /// primary screen is active.
    Blank { fill_style: Style },
    /// The alternate screen's grid.
    Allocated(Grid),
}

impl AlternateScreen {
    /// The grid, or `None` at [`AlternateScreen::Blank`].
    fn get_allocated_grid(&self) -> Option<&Grid> {
        match self {
            AlternateScreen::Blank { .. } => None,
            AlternateScreen::Allocated(alternate_grid) => Some(alternate_grid),
        }
    }

    /// The grid of the active alternate screen.
    ///
    /// # Panics
    /// Panics at [`AlternateScreen::Blank`]. Every switch to the alternate
    /// screen allocates its grid first, and a stored state with an active
    /// alternate screen and no grid does not load.
    fn get_active_grid(&self) -> &Grid {
        match self {
            AlternateScreen::Blank { .. } => panic!("the active alternate screen holds no grid"),
            AlternateScreen::Allocated(alternate_grid) => alternate_grid,
        }
    }

    /// The grid of the active alternate screen, to change.
    ///
    /// # Panics
    /// Panics at [`AlternateScreen::Blank`], as
    /// [`get_active_grid`](Self::get_active_grid) does.
    fn get_active_grid_mut(&mut self) -> &mut Grid {
        match self {
            AlternateScreen::Blank { .. } => panic!("the active alternate screen holds no grid"),
            AlternateScreen::Allocated(alternate_grid) => alternate_grid,
        }
    }
}

/// The full emulation state of one terminal pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalState {
    /// The shared pixel-to-cell measurement retained while no viewer is attached.
    cell_size: Option<koshi_core::geometry::PixelCellSize>,
    /// The primary (normal, scrolling) screen buffer, including row metadata.
    /// A frame shares each row's snapshot, and a write to a row takes that
    /// row's snapshot away.
    primary: Grid,
    /// The alternate screen buffer used by full-screen apps, including row
    /// metadata; swapped in via DEC mode `?1049`/`?47` and never appended to the
    /// `scrollback`. [`AlternateScreen::Blank`] holds no grid; the screen is
    /// always [`AlternateScreen::Allocated`] while it is active.
    alternate: AlternateScreen,
    /// Which buffer — `primary` or `alternate` — output currently writes to and
    /// the renderer displays.
    active_screen: Screen,
    /// The cursor for the primary screen, holding its own position, origin
    /// mode, visibility, wrap latch, and saved snapshot.
    primary_cursor: Cursor,
    /// The cursor for the alternate screen, independent of the primary cursor:
    /// position, origin mode, and wrap state do not carry across screen switches.
    alternate_cursor: Cursor,
    /// The primary screen's [`RenderState`] (pen, charsets, GL slot).
    primary_render: RenderState,
    /// The alternate screen's [`RenderState`], cloned from `primary_render` on
    /// each alternate-screen entry.
    alternate_render: RenderState,
    /// Image placements whose anchors are currently on the primary live grid.
    primary_image_placements: Vec<ImagePlacement>,
    /// Primary placements whose anchors currently begin in retained history.
    primary_image_history: Vec<images::PrimaryHistoryImagePlacement>,
    /// Image placements anchored to the alternate screen's cell grid.
    alternate_image_placements: Vec<ImagePlacement>,
    /// Native image sources referenced by primary, history, or alternate cells.
    native_images: Vec<images::NativeImageSource>,
    /// Counts of native image fragments retained by source identity.
    native_fragment_count_by_image_source_id: HashMap<u64, usize>,
    /// Kitty uploads retained independently of their on-screen placements.
    kitty_images: Vec<images::KittyImage>,
    /// The next terminal-local identity assigned to a new image placement.
    next_image_placement_id: ImagePlacementId,
    /// The next terminal-local identity assigned to a canonical image source.
    next_image_content_id: images::ImageContentId,
    /// Active terminal modes (bracketed paste, mouse tracking, …).
    modes: TerminalModes,
    /// Whether the parser stands inside a synchronized update: after
    /// `CSI ? 2026 h`, and before `CSI ? 2026 l` or the first byte that the
    /// engine did not hold for the update. The resume file does not carry it: a
    /// state read back holds `false`.
    is_synchronized_update_open: bool,
    /// Shared Sixel color registers used by graphics whose private-register mode is off.
    sixel_palette: SixelPalette,
    /// Horizontal tab stops indexed by zero-based grid column.
    tab_stops: Vec<bool>,
    /// The window/tab title set via OSC 0/1/2; `None` until the app sets one.
    title: Option<String>,
    /// The working directory last reported by the shell via OSC 7 (host +
    /// decoded path), or `None` until the shell reports one. Read by working-directory
    /// inheritance when a new pane spawns.
    reported_working_directory: Option<ReportedWorkingDirectory>,
    /// Whether [`title`](Self::title) changed value since the last
    /// [`take_title_change`](Self::take_title_change). The resume file does
    /// not carry it: a state read back holds `false`.
    is_title_changed: bool,
    /// Whether
    /// [`reported_working_directory`](Self::reported_working_directory)
    /// changed value since the last
    /// [`take_working_directory_change`](Self::take_working_directory_change).
    /// The resume file does not carry it: a state read back holds `false`.
    is_working_directory_changed: bool,
    /// The shell lifecycle point last reported through OSC 133.
    shell_integration_state: ShellIntegrationState,
    /// The program facts not yet taken by the terminal engine caller, oldest
    /// first. The resume file does not carry them: a state read back holds
    /// none.
    program_facts: Vec<ProgramFact>,
    /// The OSC 99 notification whose parts are still arriving (`d=0`), or
    /// `None` when no notification is open. The resume file does not carry
    /// it: a state read back holds `None`.
    open_osc99_notification: Option<Osc99Notification>,
    /// The whole texts that the engine's OSC reader read ahead of the VTE
    /// parser, oldest first: one for each finished OSC whose command is an
    /// [`OscTextCommand`]. Each such OSC that the parser dispatches takes the
    /// oldest. The resume file does not carry them: a state read back holds
    /// none.
    osc_texts: VecDeque<OscText>,
    /// The pane's hyperlink entries, shared by both screens and the scrollback.
    /// A cell names its entry by the id in its style, and the pen holds the open
    /// link.
    hyperlink_table: HyperlinkTable,
    /// Lines that have scrolled off the top of the primary screen.
    scrollback: Scrollback,
    /// Primary screen's DECSTBM scroll-region margins, 0-based inclusive
    /// `(top, bottom)`; `None` scrolls the whole screen. Kept per screen: an
    /// alt-screen app's margins never reach the primary.
    primary_scroll_region: Option<(u16, u16)>,
    /// Alternate screen's scroll-region margins; see `primary_scroll_region`.
    alternate_scroll_region: Option<(u16, u16)>,
    /// Primary screen's DECSLRM left/right margins, 0-based inclusive
    /// `(left, right)`; `None` uses the full width.
    primary_horizontal_margins: Option<(u16, u16)>,
    /// Alternate screen's DECSLRM left/right margins; see
    /// `primary_horizontal_margins`.
    alternate_horizontal_margins: Option<(u16, u16)>,
    /// The primary screen's Kitty keyboard flag stack. Kept per screen (not
    /// shared): an alt-screen app's flags never reach the primary.
    primary_keyboard_stack: KeyboardStack,
    /// The alternate screen's Kitty keyboard flag stack; see
    /// `primary_keyboard_stack`. Starts empty on each actual alternate-buffer
    /// reset and inherits nothing from the primary.
    alternate_keyboard_stack: KeyboardStack,
    /// The grapheme cluster currently being built at the cursor — the run of
    /// printed code points that fold into one cell (a base plus its combining
    /// marks and any emoji continuation: ZWJ-joined parts, variation selectors,
    /// skin-tone modifiers, regional-indicator flags). Empty when no run is
    /// active; any non-printing event resets it.
    cluster: String,
    /// The `(row, column)` of the cell holding `cluster`'s base, or `None` when no
    /// run is active. Continuations attach here and width promotion widens it.
    cluster_base: Option<(u16, u16)>,
    /// The character the last `print` call received, before the charset map.
    /// REP (`CSI Ps b`) prints it again.
    last_printed_character: Option<char>,
    /// Bytes queued for the running app in answer to its device queries
    /// (DA/DSR/DECRQM). The performer appends replies here; the runtime drains
    /// them via `take_device_query_replies` and writes them back into the pane's PTY.
    /// Device-global: one queue regardless of the active screen. The resume
    /// file does not carry it: a state read back holds no reply.
    device_query_replies: Vec<u8>,
    /// Whether `pane-clipboard-writes` allows the pane to copy. A state read
    /// back holds `false`. The engine sets this when it starts or updates
    /// clipboard copy reads.
    is_clipboard_copy_allowed: bool,
    /// Whether the current device control string is an XTGETTCAP request.
    is_xtgettcap_request_open: bool,
    /// Bytes received in the body of the current XTGETTCAP request.
    xtgettcap_request_bytes: Vec<u8>,
    /// Whether the current XTGETTCAP request exceeded the byte limit.
    is_xtgettcap_request_overflowed: bool,
}

#[derive(Serialize)]
struct TerminalStateSerializeFields<'a> {
    cell_size: Option<koshi_core::geometry::PixelCellSize>,
    primary: &'a Grid,
    alternate: &'a AlternateScreen,
    active_screen: Screen,
    primary_cursor: &'a Cursor,
    alternate_cursor: &'a Cursor,
    primary_render: &'a RenderState,
    alternate_render: &'a RenderState,
    primary_image_placements: Vec<images::SerializedImagePlacement>,
    primary_image_history: Vec<images::SerializedImagePlacement>,
    alternate_image_placements: Vec<images::SerializedImagePlacement>,
    kitty_images: Vec<images::SerializedKittyImage>,
    image_contents: Vec<images::SerializedImageContent>,
    next_image_content_id: images::ImageContentId,
    next_image_placement_id: ImagePlacementId,
    modes: &'a TerminalModes,
    sixel_palette: &'a SixelPalette,
    tab_stops: &'a Vec<bool>,
    title: &'a Option<String>,
    reported_working_directory: &'a Option<ReportedWorkingDirectory>,
    shell_integration_state: ShellIntegrationState,
    hyperlink_table: &'a HyperlinkTable,
    scrollback: &'a Scrollback,
    primary_scroll_region: &'a Option<(u16, u16)>,
    alternate_scroll_region: &'a Option<(u16, u16)>,
    primary_horizontal_margins: &'a Option<(u16, u16)>,
    alternate_horizontal_margins: &'a Option<(u16, u16)>,
    primary_keyboard_stack: &'a KeyboardStack,
    alternate_keyboard_stack: &'a KeyboardStack,
    cluster: &'a String,
    cluster_base: &'a Option<(u16, u16)>,
    last_printed_character: Option<char>,
    is_xtgettcap_request_open: bool,
    xtgettcap_request_bytes: &'a Vec<u8>,
    is_xtgettcap_request_overflowed: bool,
}

impl Serialize for TerminalState {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        let primary_image_placements = self
            .primary_image_placements
            .iter()
            .chain(
                self.native_images
                    .iter()
                    .filter(|source| source.screen == Screen::Primary)
                    .map(|source| &source.placement),
            )
            .map(images::serialize_image_placement)
            .collect::<Result<Vec<_>, _>>()
            .map_err(serde::ser::Error::custom)?;
        let primary_image_history = self
            .primary_image_history
            .iter()
            .map(images::serialize_primary_history_image_placement)
            .collect::<Result<Vec<_>, _>>()
            .map_err(serde::ser::Error::custom)?;
        let alternate_image_placements = self
            .alternate_image_placements
            .iter()
            .chain(
                self.native_images
                    .iter()
                    .filter(|source| source.screen == Screen::Alternate)
                    .map(|source| &source.placement),
            )
            .map(images::serialize_image_placement)
            .collect::<Result<Vec<_>, _>>()
            .map_err(serde::ser::Error::custom)?;
        let kitty_images = self
            .kitty_images
            .iter()
            .map(images::serialize_kitty_image)
            .collect::<Result<Vec<_>, _>>()
            .map_err(serde::ser::Error::custom)?;
        let image_contents =
            images::serialize_image_content_table(self).map_err(serde::ser::Error::custom)?;
        TerminalStateSerializeFields {
            cell_size: self.cell_size,
            primary: &self.primary,
            alternate: &self.alternate,
            active_screen: self.active_screen,
            primary_cursor: &self.primary_cursor,
            alternate_cursor: &self.alternate_cursor,
            primary_render: &self.primary_render,
            alternate_render: &self.alternate_render,
            primary_image_placements,
            primary_image_history,
            alternate_image_placements,
            kitty_images,
            image_contents,
            next_image_content_id: self.next_image_content_id,
            next_image_placement_id: self.next_image_placement_id,
            modes: &self.modes,
            sixel_palette: &self.sixel_palette,
            tab_stops: &self.tab_stops,
            title: &self.title,
            reported_working_directory: &self.reported_working_directory,
            shell_integration_state: self.shell_integration_state,
            hyperlink_table: &self.hyperlink_table,
            scrollback: &self.scrollback,
            primary_scroll_region: &self.primary_scroll_region,
            alternate_scroll_region: &self.alternate_scroll_region,
            primary_horizontal_margins: &self.primary_horizontal_margins,
            alternate_horizontal_margins: &self.alternate_horizontal_margins,
            primary_keyboard_stack: &self.primary_keyboard_stack,
            alternate_keyboard_stack: &self.alternate_keyboard_stack,
            cluster: &self.cluster,
            cluster_base: &self.cluster_base,
            last_printed_character: self.last_printed_character,
            is_xtgettcap_request_open: self.is_xtgettcap_request_open,
            xtgettcap_request_bytes: &self.xtgettcap_request_bytes,
            is_xtgettcap_request_overflowed: self.is_xtgettcap_request_overflowed,
        }
        .serialize(serializer)
    }
}

struct TerminalStateFields {
    cell_size: Option<koshi_core::geometry::PixelCellSize>,
    primary: Grid,
    alternate: AlternateScreen,
    active_screen: Screen,
    primary_cursor: Cursor,
    alternate_cursor: Cursor,
    primary_render: RenderState,
    alternate_render: RenderState,
    primary_image_placements: Vec<ImagePlacement>,
    primary_image_history: Vec<images::PrimaryHistoryImagePlacement>,
    alternate_image_placements: Vec<ImagePlacement>,
    kitty_images: Vec<images::KittyImage>,
    next_image_placement_id: ImagePlacementId,
    next_image_content_id: images::ImageContentId,
    modes: TerminalModes,
    sixel_palette: SixelPalette,
    tab_stops: Vec<bool>,
    title: Option<String>,
    reported_working_directory: Option<ReportedWorkingDirectory>,
    shell_integration_state: ShellIntegrationState,
    hyperlink_table: HyperlinkTable,
    scrollback: Scrollback,
    primary_scroll_region: Option<(u16, u16)>,
    alternate_scroll_region: Option<(u16, u16)>,
    primary_horizontal_margins: Option<(u16, u16)>,
    alternate_horizontal_margins: Option<(u16, u16)>,
    primary_keyboard_stack: KeyboardStack,
    alternate_keyboard_stack: KeyboardStack,
    cluster: String,
    cluster_base: Option<(u16, u16)>,
    last_printed_character: Option<char>,
    is_xtgettcap_request_open: bool,
    xtgettcap_request_bytes: Vec<u8>,
    is_xtgettcap_request_overflowed: bool,
}

struct RawTerminalStateFields {
    cell_size: Option<koshi_core::geometry::PixelCellSize>,
    primary: Grid,
    alternate: AlternateScreen,
    active_screen: Screen,
    primary_cursor: Cursor,
    alternate_cursor: Cursor,
    primary_render: RenderState,
    alternate_render: RenderState,
    primary_image_placements: Vec<images::SerializedImagePlacement>,
    primary_image_history: Vec<images::SerializedImagePlacement>,
    alternate_image_placements: Vec<images::SerializedImagePlacement>,
    kitty_images: Vec<images::SerializedKittyImage>,
    image_contents: Vec<images::SerializedImageContent>,
    next_image_content_id: images::ImageContentId,
    next_image_placement_id: ImagePlacementId,
    modes: TerminalModes,
    sixel_palette: SixelPalette,
    tab_stops: Vec<bool>,
    title: Option<String>,
    reported_working_directory: Option<ReportedWorkingDirectory>,
    shell_integration_state: ShellIntegrationState,
    hyperlink_table: HyperlinkTable,
    scrollback: Scrollback,
    primary_scroll_region: Option<(u16, u16)>,
    alternate_scroll_region: Option<(u16, u16)>,
    primary_horizontal_margins: Option<(u16, u16)>,
    alternate_horizontal_margins: Option<(u16, u16)>,
    primary_keyboard_stack: KeyboardStack,
    alternate_keyboard_stack: KeyboardStack,
    cluster: String,
    cluster_base: Option<(u16, u16)>,
    last_printed_character: Option<char>,
    is_xtgettcap_request_open: bool,
    xtgettcap_request_bytes: Vec<u8>,
    is_xtgettcap_request_overflowed: bool,
}

#[derive(Debug)]
enum HorizontalMarginsRestoreError {
    EmptyGrid {
        screen_name: &'static str,
    },
    InvalidRange {
        screen_name: &'static str,
        left_column_index: u16,
        right_column_index: u16,
        last_column_index: u16,
    },
}

impl Display for HorizontalMarginsRestoreError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyGrid { screen_name } => {
                write!(formatter, "{screen_name} horizontal margins require a non-empty grid")
            }
            Self::InvalidRange {
                screen_name,
                left_column_index,
                right_column_index,
                last_column_index,
            } => write!(formatter, "{screen_name} horizontal margins ({left_column_index}, {right_column_index}) must satisfy 0 <= left < right <= {last_column_index}"),
        }
    }
}

impl std::error::Error for HorizontalMarginsRestoreError {}

fn normalize_restored_horizontal_margins(
    grid: &Grid,
    horizontal_margins: Option<(u16, u16)>,
    is_declrmm_enabled: bool,
    screen_name: &'static str,
) -> Result<Option<(u16, u16)>, HorizontalMarginsRestoreError> {
    let Some((left_column_index, right_column_index)) = horizontal_margins else {
        return Ok(None);
    };
    let column_count = grid.get_grid_dimensions().1;
    let Some(last_column_index) = column_count.checked_sub(1) else {
        return Err(HorizontalMarginsRestoreError::EmptyGrid { screen_name });
    };
    if left_column_index == 0 && right_column_index == last_column_index {
        return Ok(None);
    }
    if left_column_index >= right_column_index || right_column_index > last_column_index {
        return Err(HorizontalMarginsRestoreError::InvalidRange {
            screen_name,
            left_column_index,
            right_column_index,
            last_column_index,
        });
    }
    if !is_declrmm_enabled {
        return Ok(None);
    }
    Ok(Some((left_column_index, right_column_index)))
}

enum RawTerminalStateField {
    CellSize,
    Primary,
    Alternate,
    Active,
    PrimaryCursor,
    AlternateCursor,
    PrimaryRender,
    AlternateRender,
    PrimaryImagePlacements,
    PrimaryImageHistory,
    AlternateImagePlacements,
    KittyImages,
    ImageContents,
    NextImageContentId,
    NextImagePlacementId,
    Modes,
    SixelPalette,
    TabStops,
    Title,
    ReportedWorkingDirectory,
    ShellIntegrationState,
    HyperlinkTable,
    Scrollback,
    PrimaryScrollRegion,
    AlternateScrollRegion,
    PrimaryHorizontalMargins,
    AlternateHorizontalMargins,
    PrimaryKeyboardStack,
    AlternateKeyboardStack,
    Cluster,
    ClusterBase,
    LastPrintedCharacter,
    IsXtgettcapRequestOpen,
    XtgettcapRequestBytes,
    IsXtgettcapRequestOverflowed,
    Other,
}

impl<'de> Deserialize<'de> for RawTerminalStateField {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct RawTerminalStateFieldVisitor;

        impl Visitor<'_> for RawTerminalStateFieldVisitor {
            type Value = RawTerminalStateField;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a terminal state field name")
            }

            fn visit_str<E>(self, field_name: &str) -> Result<Self::Value, E>
            where
                E: serde::de::Error,
            {
                Ok(match field_name {
                    "cell_size" => RawTerminalStateField::CellSize,
                    "primary" => RawTerminalStateField::Primary,
                    "alternate" => RawTerminalStateField::Alternate,
                    "active_screen" => RawTerminalStateField::Active,
                    "primary_cursor" => RawTerminalStateField::PrimaryCursor,
                    "alternate_cursor" => RawTerminalStateField::AlternateCursor,
                    "primary_render" => RawTerminalStateField::PrimaryRender,
                    "alternate_render" => RawTerminalStateField::AlternateRender,
                    "primary_image_placements" => RawTerminalStateField::PrimaryImagePlacements,
                    "primary_image_history" => RawTerminalStateField::PrimaryImageHistory,
                    "alternate_image_placements" => RawTerminalStateField::AlternateImagePlacements,
                    "kitty_images" => RawTerminalStateField::KittyImages,
                    "image_contents" => RawTerminalStateField::ImageContents,
                    "next_image_content_id" => RawTerminalStateField::NextImageContentId,
                    "next_image_placement_id" => RawTerminalStateField::NextImagePlacementId,
                    "modes" => RawTerminalStateField::Modes,
                    "sixel_palette" => RawTerminalStateField::SixelPalette,
                    "tab_stops" => RawTerminalStateField::TabStops,
                    "title" => RawTerminalStateField::Title,
                    "reported_working_directory" => RawTerminalStateField::ReportedWorkingDirectory,
                    "shell_integration_state" => RawTerminalStateField::ShellIntegrationState,
                    "hyperlink_table" => RawTerminalStateField::HyperlinkTable,
                    "scrollback" => RawTerminalStateField::Scrollback,
                    "primary_scroll_region" => RawTerminalStateField::PrimaryScrollRegion,
                    "alternate_scroll_region" => RawTerminalStateField::AlternateScrollRegion,
                    "primary_horizontal_margins" => RawTerminalStateField::PrimaryHorizontalMargins,
                    "alternate_horizontal_margins" => {
                        RawTerminalStateField::AlternateHorizontalMargins
                    }
                    "primary_keyboard_stack" => RawTerminalStateField::PrimaryKeyboardStack,
                    "alternate_keyboard_stack" => RawTerminalStateField::AlternateKeyboardStack,
                    "cluster" => RawTerminalStateField::Cluster,
                    "cluster_base" => RawTerminalStateField::ClusterBase,
                    "last_printed_character" => RawTerminalStateField::LastPrintedCharacter,
                    "is_xtgettcap_request_open" => RawTerminalStateField::IsXtgettcapRequestOpen,
                    "xtgettcap_request_bytes" => RawTerminalStateField::XtgettcapRequestBytes,
                    "is_xtgettcap_request_overflowed" => {
                        RawTerminalStateField::IsXtgettcapRequestOverflowed
                    }
                    _ => RawTerminalStateField::Other,
                })
            }
        }

        deserializer.deserialize_identifier(RawTerminalStateFieldVisitor)
    }
}

/// How a stored terminal state holds its grid rows, history lines and modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StoredStateShape {
    /// Each row and line in the row encoding, and every mode, as [`Grid`],
    /// [`Scrollback`] and [`TerminalModes`] write them.
    Current,
    /// Each row and line as a list of JSON cells, and the modes without
    /// insert mode, as resume format 4 writes them.
    ResumeFormat4,
}

struct RawTerminalStateVisitor<'a> {
    budget: &'a mut images::ImageStateBudget,
    stored_state_shape: StoredStateShape,
}

impl<'de> Visitor<'de> for RawTerminalStateVisitor<'_> {
    type Value = RawTerminalStateFields;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a terminal state")
    }

    fn visit_map<MapAccess>(
        self,
        mut map_access: MapAccess,
    ) -> Result<Self::Value, MapAccess::Error>
    where
        MapAccess: serde::de::MapAccess<'de>,
    {
        let mut cell_size = None;
        let mut primary_grid = None;
        let mut alternate_screen = None;
        let mut active_screen = None;
        let mut primary_cursor = None;
        let mut alternate_cursor = None;
        let mut primary_render = None;
        let mut alternate_render = None;
        let mut primary_image_placements = None;
        let mut primary_image_history = None;
        let mut alternate_image_placements = None;
        let mut kitty_images = None;
        let mut image_contents = None;
        let mut next_image_content_id = None;
        let mut next_image_placement_id = None;
        let mut modes = None;
        let mut sixel_palette = None;
        let mut tab_stops = None;
        let mut title = None;
        let mut reported_working_directory = None;
        let mut shell_integration_state = None;
        let mut hyperlink_table = None;
        let mut scrollback = None;
        let mut primary_scroll_region = None;
        let mut alternate_scroll_region = None;
        let mut primary_horizontal_margins = None;
        let mut alternate_horizontal_margins = None;
        let mut primary_keyboard_stack = None;
        let mut alternate_keyboard_stack = None;
        let mut cluster = None;
        let mut cluster_base = None;
        let mut last_printed_character = None;
        let mut is_xtgettcap_request_open = None;
        let mut xtgettcap_request_bytes = None;
        let mut is_xtgettcap_request_overflowed = None;

        while let Some(terminal_state_field) = map_access.next_key::<RawTerminalStateField>()? {
            match terminal_state_field {
                RawTerminalStateField::CellSize => {
                    if cell_size.is_some() {
                        return Err(serde::de::Error::duplicate_field("cell_size"));
                    }
                    cell_size = Some(map_access.next_value()?);
                }
                RawTerminalStateField::Primary => {
                    if primary_grid.is_some() {
                        return Err(serde::de::Error::duplicate_field("primary"));
                    }
                    primary_grid = Some(match self.stored_state_shape {
                        StoredStateShape::Current => map_access.next_value()?,
                        StoredStateShape::ResumeFormat4 => {
                            map_access.next_value::<CellRowGrid>()?.0
                        }
                    });
                }
                RawTerminalStateField::Alternate => {
                    if alternate_screen.is_some() {
                        return Err(serde::de::Error::duplicate_field("alternate"));
                    }
                    alternate_screen = Some(match self.stored_state_shape {
                        StoredStateShape::Current => map_access.next_value()?,
                        StoredStateShape::ResumeFormat4 => {
                            AlternateScreen::Allocated(map_access.next_value::<CellRowGrid>()?.0)
                        }
                    });
                }
                RawTerminalStateField::Active => {
                    if active_screen.is_some() {
                        return Err(serde::de::Error::duplicate_field("active_screen"));
                    }
                    active_screen = Some(map_access.next_value()?);
                }
                RawTerminalStateField::PrimaryCursor => {
                    if primary_cursor.is_some() {
                        return Err(serde::de::Error::duplicate_field("primary_cursor"));
                    }
                    primary_cursor = Some(map_access.next_value()?);
                }
                RawTerminalStateField::AlternateCursor => {
                    if alternate_cursor.is_some() {
                        return Err(serde::de::Error::duplicate_field("alternate_cursor"));
                    }
                    alternate_cursor = Some(map_access.next_value()?);
                }
                RawTerminalStateField::PrimaryRender => {
                    if primary_render.is_some() {
                        return Err(serde::de::Error::duplicate_field("primary_render"));
                    }
                    primary_render = Some(map_access.next_value()?);
                }
                RawTerminalStateField::AlternateRender => {
                    if alternate_render.is_some() {
                        return Err(serde::de::Error::duplicate_field("alternate_render"));
                    }
                    alternate_render = Some(map_access.next_value()?);
                }
                RawTerminalStateField::PrimaryImagePlacements => {
                    if primary_image_placements.is_some() {
                        return Err(serde::de::Error::duplicate_field(
                            "primary_image_placements",
                        ));
                    }
                    primary_image_placements =
                        Some(map_access.next_value_seed(images::SerializedImagePlacementsSeed)?);
                }
                RawTerminalStateField::PrimaryImageHistory => {
                    if primary_image_history.is_some() {
                        return Err(serde::de::Error::duplicate_field("primary_image_history"));
                    }
                    primary_image_history =
                        Some(map_access.next_value_seed(images::SerializedImagePlacementsSeed)?);
                }
                RawTerminalStateField::AlternateImagePlacements => {
                    if alternate_image_placements.is_some() {
                        return Err(serde::de::Error::duplicate_field(
                            "alternate_image_placements",
                        ));
                    }
                    alternate_image_placements =
                        Some(map_access.next_value_seed(images::SerializedImagePlacementsSeed)?);
                }
                RawTerminalStateField::KittyImages => {
                    if kitty_images.is_some() {
                        return Err(serde::de::Error::duplicate_field("kitty_images"));
                    }
                    kitty_images =
                        Some(map_access.next_value_seed(images::SerializedKittyImagesSeed)?);
                }
                RawTerminalStateField::ImageContents => {
                    if image_contents.is_some() {
                        return Err(serde::de::Error::duplicate_field("image_contents"));
                    }
                    image_contents = Some(map_access.next_value_seed(
                        images::SerializedImageContentsSeed {
                            budget: self.budget,
                        },
                    )?);
                }
                RawTerminalStateField::NextImageContentId => {
                    if next_image_content_id.is_some() {
                        return Err(serde::de::Error::duplicate_field("next_image_content_id"));
                    }
                    next_image_content_id = Some(map_access.next_value()?);
                }
                RawTerminalStateField::NextImagePlacementId => {
                    if next_image_placement_id.is_some() {
                        return Err(serde::de::Error::duplicate_field("next_image_placement_id"));
                    }
                    next_image_placement_id = Some(map_access.next_value()?);
                }
                RawTerminalStateField::Modes => {
                    if modes.is_some() {
                        return Err(serde::de::Error::duplicate_field("modes"));
                    }
                    modes = Some(match self.stored_state_shape {
                        StoredStateShape::Current => map_access.next_value()?,
                        StoredStateShape::ResumeFormat4 => map_access
                            .next_value::<ResumeFormat4TerminalModes>()?
                            .into_terminal_modes(),
                    });
                }
                RawTerminalStateField::SixelPalette => {
                    if sixel_palette.is_some() {
                        return Err(serde::de::Error::duplicate_field("sixel_palette"));
                    }
                    sixel_palette = Some(map_access.next_value()?);
                }
                RawTerminalStateField::TabStops => {
                    if tab_stops.is_some() {
                        return Err(serde::de::Error::duplicate_field("tab_stops"));
                    }
                    tab_stops = Some(map_access.next_value()?);
                }
                RawTerminalStateField::Title => {
                    if title.is_some() {
                        return Err(serde::de::Error::duplicate_field("title"));
                    }
                    title = Some(map_access.next_value()?);
                }
                RawTerminalStateField::ReportedWorkingDirectory => {
                    if reported_working_directory.is_some() {
                        return Err(serde::de::Error::duplicate_field(
                            "reported_working_directory",
                        ));
                    }
                    reported_working_directory = Some(map_access.next_value()?);
                }
                RawTerminalStateField::ShellIntegrationState => {
                    if shell_integration_state.is_some() {
                        return Err(serde::de::Error::duplicate_field("shell_integration_state"));
                    }
                    shell_integration_state = Some(map_access.next_value()?);
                }
                RawTerminalStateField::HyperlinkTable => {
                    if hyperlink_table.is_some() {
                        return Err(serde::de::Error::duplicate_field("hyperlink_table"));
                    }
                    hyperlink_table = Some(map_access.next_value()?);
                }
                RawTerminalStateField::Scrollback => {
                    if scrollback.is_some() {
                        return Err(serde::de::Error::duplicate_field("scrollback"));
                    }
                    scrollback = Some(match self.stored_state_shape {
                        StoredStateShape::Current => map_access.next_value()?,
                        StoredStateShape::ResumeFormat4 => {
                            map_access.next_value::<CellRowScrollback>()?.0
                        }
                    });
                }
                RawTerminalStateField::PrimaryScrollRegion => {
                    if primary_scroll_region.is_some() {
                        return Err(serde::de::Error::duplicate_field("primary_scroll_region"));
                    }
                    primary_scroll_region = Some(map_access.next_value()?);
                }
                RawTerminalStateField::AlternateScrollRegion => {
                    if alternate_scroll_region.is_some() {
                        return Err(serde::de::Error::duplicate_field("alternate_scroll_region"));
                    }
                    alternate_scroll_region = Some(map_access.next_value()?);
                }
                RawTerminalStateField::PrimaryHorizontalMargins => {
                    if primary_horizontal_margins.is_some() {
                        return Err(serde::de::Error::duplicate_field(
                            "primary_horizontal_margins",
                        ));
                    }
                    primary_horizontal_margins = Some(map_access.next_value()?);
                }
                RawTerminalStateField::AlternateHorizontalMargins => {
                    if alternate_horizontal_margins.is_some() {
                        return Err(serde::de::Error::duplicate_field(
                            "alternate_horizontal_margins",
                        ));
                    }
                    alternate_horizontal_margins = Some(map_access.next_value()?);
                }
                RawTerminalStateField::PrimaryKeyboardStack => {
                    if primary_keyboard_stack.is_some() {
                        return Err(serde::de::Error::duplicate_field("primary_keyboard_stack"));
                    }
                    primary_keyboard_stack = Some(map_access.next_value()?);
                }
                RawTerminalStateField::AlternateKeyboardStack => {
                    if alternate_keyboard_stack.is_some() {
                        return Err(serde::de::Error::duplicate_field(
                            "alternate_keyboard_stack",
                        ));
                    }
                    alternate_keyboard_stack = Some(map_access.next_value()?);
                }
                RawTerminalStateField::Cluster => {
                    if cluster.is_some() {
                        return Err(serde::de::Error::duplicate_field("cluster"));
                    }
                    cluster = Some(map_access.next_value()?);
                }
                RawTerminalStateField::ClusterBase => {
                    if cluster_base.is_some() {
                        return Err(serde::de::Error::duplicate_field("cluster_base"));
                    }
                    cluster_base = Some(map_access.next_value()?);
                }
                RawTerminalStateField::LastPrintedCharacter => {
                    if last_printed_character.is_some() {
                        return Err(serde::de::Error::duplicate_field("last_printed_character"));
                    }
                    last_printed_character = Some(map_access.next_value()?);
                }
                RawTerminalStateField::IsXtgettcapRequestOpen => {
                    if is_xtgettcap_request_open.is_some() {
                        return Err(serde::de::Error::duplicate_field(
                            "is_xtgettcap_request_open",
                        ));
                    }
                    is_xtgettcap_request_open = Some(map_access.next_value()?);
                }
                RawTerminalStateField::XtgettcapRequestBytes => {
                    if xtgettcap_request_bytes.is_some() {
                        return Err(serde::de::Error::duplicate_field("xtgettcap_request_bytes"));
                    }
                    xtgettcap_request_bytes = Some(map_access.next_value()?);
                }
                RawTerminalStateField::IsXtgettcapRequestOverflowed => {
                    if is_xtgettcap_request_overflowed.is_some() {
                        return Err(serde::de::Error::duplicate_field(
                            "is_xtgettcap_request_overflowed",
                        ));
                    }
                    is_xtgettcap_request_overflowed = Some(map_access.next_value()?);
                }
                RawTerminalStateField::Other => {
                    let _: serde::de::IgnoredAny = map_access.next_value()?;
                }
            }
        }

        Ok(RawTerminalStateFields {
            cell_size: cell_size.ok_or_else(|| serde::de::Error::missing_field("cell_size"))?,
            primary: primary_grid.ok_or_else(|| serde::de::Error::missing_field("primary"))?,
            alternate: alternate_screen
                .ok_or_else(|| serde::de::Error::missing_field("alternate"))?,
            active_screen: active_screen
                .ok_or_else(|| serde::de::Error::missing_field("active_screen"))?,
            primary_cursor: primary_cursor
                .ok_or_else(|| serde::de::Error::missing_field("primary_cursor"))?,
            alternate_cursor: alternate_cursor
                .ok_or_else(|| serde::de::Error::missing_field("alternate_cursor"))?,
            primary_render: primary_render
                .ok_or_else(|| serde::de::Error::missing_field("primary_render"))?,
            alternate_render: alternate_render
                .ok_or_else(|| serde::de::Error::missing_field("alternate_render"))?,
            primary_image_placements: primary_image_placements
                .ok_or_else(|| serde::de::Error::missing_field("primary_image_placements"))?,
            primary_image_history: primary_image_history
                .ok_or_else(|| serde::de::Error::missing_field("primary_image_history"))?,
            alternate_image_placements: alternate_image_placements
                .ok_or_else(|| serde::de::Error::missing_field("alternate_image_placements"))?,
            kitty_images: kitty_images
                .ok_or_else(|| serde::de::Error::missing_field("kitty_images"))?,
            image_contents: image_contents
                .ok_or_else(|| serde::de::Error::missing_field("image_contents"))?,
            next_image_content_id: next_image_content_id
                .ok_or_else(|| serde::de::Error::missing_field("next_image_content_id"))?,
            next_image_placement_id: next_image_placement_id
                .ok_or_else(|| serde::de::Error::missing_field("next_image_placement_id"))?,
            modes: modes.ok_or_else(|| serde::de::Error::missing_field("modes"))?,
            sixel_palette: sixel_palette
                .ok_or_else(|| serde::de::Error::missing_field("sixel_palette"))?,
            tab_stops: tab_stops.ok_or_else(|| serde::de::Error::missing_field("tab_stops"))?,
            title: title.ok_or_else(|| serde::de::Error::missing_field("title"))?,
            reported_working_directory: reported_working_directory
                .ok_or_else(|| serde::de::Error::missing_field("reported_working_directory"))?,
            shell_integration_state: shell_integration_state
                .ok_or_else(|| serde::de::Error::missing_field("shell_integration_state"))?,
            hyperlink_table: hyperlink_table
                .ok_or_else(|| serde::de::Error::missing_field("hyperlink_table"))?,
            scrollback: scrollback.ok_or_else(|| serde::de::Error::missing_field("scrollback"))?,
            primary_scroll_region: primary_scroll_region
                .ok_or_else(|| serde::de::Error::missing_field("primary_scroll_region"))?,
            alternate_scroll_region: alternate_scroll_region
                .ok_or_else(|| serde::de::Error::missing_field("alternate_scroll_region"))?,
            primary_horizontal_margins: primary_horizontal_margins
                .ok_or_else(|| serde::de::Error::missing_field("primary_horizontal_margins"))?,
            alternate_horizontal_margins: alternate_horizontal_margins
                .ok_or_else(|| serde::de::Error::missing_field("alternate_horizontal_margins"))?,
            primary_keyboard_stack: primary_keyboard_stack
                .ok_or_else(|| serde::de::Error::missing_field("primary_keyboard_stack"))?,
            alternate_keyboard_stack: alternate_keyboard_stack
                .ok_or_else(|| serde::de::Error::missing_field("alternate_keyboard_stack"))?,
            cluster: cluster.ok_or_else(|| serde::de::Error::missing_field("cluster"))?,
            cluster_base: cluster_base
                .ok_or_else(|| serde::de::Error::missing_field("cluster_base"))?,
            last_printed_character: last_printed_character
                .ok_or_else(|| serde::de::Error::missing_field("last_printed_character"))?,
            is_xtgettcap_request_open: is_xtgettcap_request_open
                .ok_or_else(|| serde::de::Error::missing_field("is_xtgettcap_request_open"))?,
            xtgettcap_request_bytes: xtgettcap_request_bytes
                .ok_or_else(|| serde::de::Error::missing_field("xtgettcap_request_bytes"))?,
            is_xtgettcap_request_overflowed: is_xtgettcap_request_overflowed.ok_or_else(|| {
                serde::de::Error::missing_field("is_xtgettcap_request_overflowed")
            })?,
        })
    }
}

impl RawTerminalStateFields {
    fn deserialize_with_budget<'de, Deserializer>(
        deserializer: Deserializer,
        budget: &mut images::ImageStateBudget,
        stored_state_shape: StoredStateShape,
    ) -> Result<Self, Deserializer::Error>
    where
        Deserializer: serde::Deserializer<'de>,
    {
        deserializer.deserialize_map(RawTerminalStateVisitor {
            budget,
            stored_state_shape,
        })
    }
}

impl TerminalStateFields {
    fn deserialize_with_state_shape<'de, Deserializer>(
        deserializer: Deserializer,
        stored_state_shape: StoredStateShape,
    ) -> Result<Self, Deserializer::Error>
    where
        Deserializer: serde::Deserializer<'de>,
    {
        let mut budget = images::ImageStateBudget::new();
        let serialized_terminal_state = RawTerminalStateFields::deserialize_with_budget(
            deserializer,
            &mut budget,
            stored_state_shape,
        )?;
        let is_declrmm_enabled = serialized_terminal_state
            .modes
            .is_left_right_margin_mode_enabled;
        let primary_horizontal_margins = normalize_restored_horizontal_margins(
            &serialized_terminal_state.primary,
            serialized_terminal_state.primary_horizontal_margins,
            is_declrmm_enabled,
            "primary",
        )
        .map_err(serde::de::Error::custom)?;
        let alternate_horizontal_margins = normalize_restored_horizontal_margins(
            serialized_terminal_state
                .alternate
                .get_allocated_grid()
                .unwrap_or(&serialized_terminal_state.primary),
            serialized_terminal_state.alternate_horizontal_margins,
            is_declrmm_enabled,
            "alternate",
        )
        .map_err(serde::de::Error::custom)?;
        if serialized_terminal_state.xtgettcap_request_bytes.len()
            > MAXIMUM_XTGETTCAP_REQUEST_BYTE_COUNT
        {
            return Err(serde::de::Error::custom(
                "the XTGETTCAP request body is longer than the request limit",
            ));
        }
        if serialized_terminal_state.is_xtgettcap_request_overflowed
            && !serialized_terminal_state.xtgettcap_request_bytes.is_empty()
        {
            return Err(serde::de::Error::custom(
                "an overflowed XTGETTCAP request holds body bytes",
            ));
        }
        if !serialized_terminal_state.is_xtgettcap_request_open
            && (!serialized_terminal_state.xtgettcap_request_bytes.is_empty()
                || serialized_terminal_state.is_xtgettcap_request_overflowed)
        {
            return Err(serde::de::Error::custom(
                "a closed XTGETTCAP request holds body bytes or an overflow",
            ));
        }
        let images = images::restore_serialized_image_state(
            serialized_terminal_state.primary_image_placements,
            serialized_terminal_state.primary_image_history,
            serialized_terminal_state.alternate_image_placements,
            serialized_terminal_state.kitty_images,
            serialized_terminal_state.image_contents,
            serialized_terminal_state.next_image_content_id,
        )
        .map_err(serde::de::Error::custom)?;
        Ok(Self {
            cell_size: serialized_terminal_state.cell_size,
            primary: serialized_terminal_state.primary,
            alternate: serialized_terminal_state.alternate,
            active_screen: serialized_terminal_state.active_screen,
            primary_cursor: serialized_terminal_state.primary_cursor,
            alternate_cursor: serialized_terminal_state.alternate_cursor,
            primary_render: serialized_terminal_state.primary_render,
            alternate_render: serialized_terminal_state.alternate_render,
            primary_image_placements: images.primary_image_placements,
            primary_image_history: images.primary_image_history,
            alternate_image_placements: images.alternate_image_placements,
            kitty_images: images.kitty_images,
            next_image_placement_id: serialized_terminal_state.next_image_placement_id,
            next_image_content_id: images.next_image_content_id,
            modes: serialized_terminal_state.modes,
            sixel_palette: serialized_terminal_state.sixel_palette,
            tab_stops: serialized_terminal_state.tab_stops,
            title: serialized_terminal_state.title,
            reported_working_directory: serialized_terminal_state.reported_working_directory,
            shell_integration_state: serialized_terminal_state.shell_integration_state,
            hyperlink_table: serialized_terminal_state.hyperlink_table,
            scrollback: serialized_terminal_state.scrollback,
            primary_scroll_region: serialized_terminal_state.primary_scroll_region,
            alternate_scroll_region: serialized_terminal_state.alternate_scroll_region,
            primary_horizontal_margins,
            alternate_horizontal_margins,
            primary_keyboard_stack: serialized_terminal_state.primary_keyboard_stack,
            alternate_keyboard_stack: serialized_terminal_state.alternate_keyboard_stack,
            cluster: serialized_terminal_state.cluster,
            cluster_base: serialized_terminal_state.cluster_base,
            last_printed_character: serialized_terminal_state.last_printed_character,
            is_xtgettcap_request_open: serialized_terminal_state.is_xtgettcap_request_open,
            xtgettcap_request_bytes: serialized_terminal_state.xtgettcap_request_bytes,
            is_xtgettcap_request_overflowed: serialized_terminal_state
                .is_xtgettcap_request_overflowed,
        })
    }
}

impl<'de> Deserialize<'de> for TerminalState {
    /// Reads a stored state of the current format. A state whose history
    /// holds a line of another column count than the primary screen does not
    /// load, and names that rule.
    fn deserialize<Deserializer>(deserializer: Deserializer) -> Result<Self, Deserializer::Error>
    where
        Deserializer: serde::Deserializer<'de>,
    {
        let terminal_state =
            Self::deserialize_with_state_shape(deserializer, StoredStateShape::Current)?;
        let (_, primary_column_count) = terminal_state.primary.get_grid_dimensions();
        if !terminal_state
            .scrollback
            .has_only_lines_of_column_count(primary_column_count)
        {
            return Err(serde::de::Error::custom(
                "a history line holds another column count than the primary screen",
            ));
        }
        Ok(terminal_state)
    }
}

/// A terminal state stored as resume format 4 writes it: every grid row and
/// history line as a list of JSON cells, and the modes without insert mode.
/// Reading one encodes each row and line, then brings each history line to
/// the primary screen's column count: default blanks pad a shorter line, a
/// longer line loses its cells past that count, and a wide glyph whose right
/// half falls past that count becomes a default blank. Insert mode reads back
/// off. The alternate grid is freed when the primary screen is active, the
/// alternate screen holds no image, and the grid equals a blank grid at the
/// primary screen's size in the alternate pen's background fill. Any other
/// alternate grid stays. Its `shell_integration_facts` and
/// `device_query_replies` are not read.
#[derive(Debug)]
pub struct ResumeFormat4TerminalState(TerminalState);

impl ResumeFormat4TerminalState {
    /// The terminal state that was read.
    #[must_use]
    pub fn into_terminal_state(self) -> TerminalState {
        self.0
    }
}

impl<'de> Deserialize<'de> for ResumeFormat4TerminalState {
    fn deserialize<Deserializer>(deserializer: Deserializer) -> Result<Self, Deserializer::Error>
    where
        Deserializer: serde::Deserializer<'de>,
    {
        let mut terminal_state = TerminalState::deserialize_with_state_shape(
            deserializer,
            StoredStateShape::ResumeFormat4,
        )?;
        terminal_state.release_blank_alternate_grid();
        Ok(ResumeFormat4TerminalState(terminal_state))
    }
}

impl TerminalState {
    fn deserialize_with_state_shape<'de, Deserializer>(
        deserializer: Deserializer,
        stored_state_shape: StoredStateShape,
    ) -> Result<Self, Deserializer::Error>
    where
        Deserializer: serde::Deserializer<'de>,
    {
        let mut fields =
            TerminalStateFields::deserialize_with_state_shape(deserializer, stored_state_shape)?;
        if stored_state_shape == StoredStateShape::ResumeFormat4 {
            let (_, primary_column_count) = fields.primary.get_grid_dimensions();
            fields
                .scrollback
                .fit_lines_to_column_count(primary_column_count);
        }
        validate_alternate_screen(&fields).map_err(serde::de::Error::custom)?;
        images::validate_image_state(&fields).map_err(serde::de::Error::custom)?;
        validate_hyperlink_state(&fields).map_err(serde::de::Error::custom)?;

        let mut terminal_state = TerminalState {
            native_images: Vec::new(),
            native_fragment_count_by_image_source_id: HashMap::new(),
            cell_size: fields.cell_size,
            primary: fields.primary,
            alternate: fields.alternate,
            active_screen: fields.active_screen,
            primary_cursor: fields.primary_cursor,
            alternate_cursor: fields.alternate_cursor,
            primary_render: fields.primary_render,
            alternate_render: fields.alternate_render,
            primary_image_placements: fields.primary_image_placements,
            primary_image_history: fields.primary_image_history,
            alternate_image_placements: fields.alternate_image_placements,
            kitty_images: fields.kitty_images,
            next_image_placement_id: fields.next_image_placement_id,
            next_image_content_id: fields.next_image_content_id,
            modes: fields.modes,
            is_synchronized_update_open: false,
            sixel_palette: fields.sixel_palette,
            tab_stops: fields.tab_stops,
            title: fields.title,
            reported_working_directory: fields.reported_working_directory,
            is_title_changed: false,
            is_working_directory_changed: false,
            shell_integration_state: fields.shell_integration_state,
            hyperlink_table: fields.hyperlink_table,
            program_facts: Vec::new(),
            open_osc99_notification: None,
            osc_texts: VecDeque::new(),
            scrollback: fields.scrollback,
            primary_scroll_region: fields.primary_scroll_region,
            alternate_scroll_region: fields.alternate_scroll_region,
            primary_horizontal_margins: fields.primary_horizontal_margins,
            alternate_horizontal_margins: fields.alternate_horizontal_margins,
            primary_keyboard_stack: fields.primary_keyboard_stack,
            alternate_keyboard_stack: fields.alternate_keyboard_stack,
            cluster: fields.cluster,
            cluster_base: fields.cluster_base,
            last_printed_character: fields.last_printed_character,
            device_query_replies: Vec::new(),
            is_clipboard_copy_allowed: false,
            is_xtgettcap_request_open: fields.is_xtgettcap_request_open,
            xtgettcap_request_bytes: fields.xtgettcap_request_bytes,
            is_xtgettcap_request_overflowed: fields.is_xtgettcap_request_overflowed,
        };
        terminal_state
            .restore_native_image_coverage()
            .map_err(serde::de::Error::custom)?;
        Ok(terminal_state)
    }
}

/// Checks that every hyperlink id a stored cell, scrollback row, pen or saved
/// cursor names is an entry of the stored link table.
///
/// A scrollback row is read through its style table, which decodes no cell.
///
/// # Errors
/// `"hyperlink id <n> is not in the link table"` names the id that has no
/// entry.
fn validate_hyperlink_state(fields: &TerminalStateFields) -> Result<(), String> {
    for row_cells in fields.primary.list_row_cells() {
        validate_hyperlink_style_in_cells(row_cells, &fields.hyperlink_table)?;
    }
    if let Some(alternate_grid) = fields.alternate.get_allocated_grid() {
        for row_cells in alternate_grid.list_row_cells() {
            validate_hyperlink_style_in_cells(row_cells, &fields.hyperlink_table)?;
        }
    }
    for retained_line in fields.scrollback.list_retained_lines() {
        for hyperlink_id in retained_line.list_row_hyperlink_ids() {
            validate_hyperlink_id(hyperlink_id, &fields.hyperlink_table)?;
        }
    }
    for style in [fields.primary_render.style, fields.alternate_render.style] {
        validate_hyperlink_style(style, &fields.hyperlink_table)?;
    }
    for cursor in [&fields.primary_cursor, &fields.alternate_cursor] {
        if let Some(saved_cursor) = &cursor.saved {
            validate_hyperlink_style(saved_cursor.render.style, &fields.hyperlink_table)?;
        }
    }
    Ok(())
}

/// Checks that every cell of `row_cells` names a hyperlink of
/// `hyperlink_table` or none.
fn validate_hyperlink_style_in_cells(
    row_cells: &[Cell],
    hyperlink_table: &HyperlinkTable,
) -> Result<(), String> {
    for cell in row_cells {
        validate_hyperlink_style(cell.get_style(), hyperlink_table)?;
    }
    Ok(())
}

/// Checks that `style` names a hyperlink of `hyperlink_table` or none.
fn validate_hyperlink_style(style: Style, hyperlink_table: &HyperlinkTable) -> Result<(), String> {
    let Some(hyperlink_id) = style.get_hyperlink_id() else {
        return Ok(());
    };
    validate_hyperlink_id(hyperlink_id, hyperlink_table)
}

/// Checks that `hyperlink_id` is an entry of `hyperlink_table`.
fn validate_hyperlink_id(
    hyperlink_id: HyperlinkId,
    hyperlink_table: &HyperlinkTable,
) -> Result<(), String> {
    if hyperlink_table.get_entry(hyperlink_id).is_some() {
        return Ok(());
    }
    Err(format!(
        "hyperlink id {} is not in the link table",
        hyperlink_id.get_number()
    ))
}

/// Checks that a stored alternate screen with no grid is not the active
/// screen and holds no image placement.
///
/// # Errors
/// `"the active alternate screen holds no grid"` and `"an alternate screen
/// with no grid holds an image placement"` name the broken rule.
fn validate_alternate_screen(fields: &TerminalStateFields) -> Result<(), &'static str> {
    let AlternateScreen::Blank { .. } = fields.alternate else {
        return Ok(());
    };
    if fields.active_screen == Screen::Alternate {
        return Err("the active alternate screen holds no grid");
    }
    if !fields.alternate_image_placements.is_empty() {
        return Err("an alternate screen with no grid holds an image placement");
    }
    Ok(())
}

impl TerminalState {
    /// Frees the alternate grid when the primary screen is active, the
    /// alternate screen holds no image placement, and the grid equals a blank
    /// grid at the primary screen's size in the alternate pen's background
    /// fill: every cell [`Cell::build_blank_with_style`] of that style, and
    /// every row hard-ended with no prompt mark. The alternate screen then
    /// becomes [`AlternateScreen::Blank`] in that style. Any other alternate
    /// screen stays as it is.
    fn release_blank_alternate_grid(&mut self) {
        let AlternateScreen::Allocated(alternate_grid) = &self.alternate else {
            return;
        };
        let alternate_fill_style = self.alternate_render.style.get_background_fill_style();
        let (row_count, column_count) = self.primary.get_grid_dimensions();
        let is_blank_grid =
            *alternate_grid == Grid::build_blank(row_count, column_count, alternate_fill_style);
        let has_alternate_image = !self.alternate_image_placements.is_empty()
            || self
                .native_images
                .iter()
                .any(|native_image| native_image.screen == Screen::Alternate);
        if self.active_screen == Screen::Primary && is_blank_grid && !has_alternate_image {
            self.alternate = AlternateScreen::Blank {
                fill_style: alternate_fill_style,
            };
        }
    }

    /// Set the shared pixel measurement used by new images and size reports.
    pub fn set_cell_size(&mut self, pixel_cell_size: koshi_core::geometry::PixelCellSize) {
        self.cell_size = Some(pixel_cell_size);
    }

    /// Return the shared terminal cell measurement in pixels.
    #[must_use]
    pub fn get_cell_size(&self) -> Option<koshi_core::geometry::PixelCellSize> {
        self.cell_size
    }

    pub(crate) fn apply_sixel_graphic(
        &mut self,
        sixel_graphic: SixelGraphic,
        anchor_position: (u16, u16),
    ) -> Result<Option<crate::graphics::ImageRecord>, crate::graphics::GraphicsError> {
        let mut palette = if self.modes.is_sixel_private_color_registers_enabled {
            SixelPalette::default()
        } else {
            self.sixel_palette.clone()
        };
        palette.apply_palette_changes(sixel_graphic.get_palette_changes());
        if !self.modes.is_sixel_private_color_registers_enabled {
            self.sixel_palette = palette.clone();
        }

        let is_shared_palette = !self.modes.is_sixel_private_color_registers_enabled;
        if is_shared_palette
            && !sixel_graphic
                .get_palette_changes()
                .list_palette_changes()
                .is_empty()
        {
            self.refresh_shared_sixel_images(&palette)?;
        }

        let Some(indexed_image) = sixel_graphic.get_indexed_image() else {
            return Ok(None);
        };
        let sixel_image_source = SixelImageSource::from_indexed_image(
            indexed_image.clone(),
            palette.clone(),
            is_shared_palette,
        );
        let sixel_image =
            self.get_or_share_image_pixels(sixel_image_source.resolve_sixel_image(&palette)?);
        let should_scroll_cursor = self.modes.is_sixel_scrolling_enabled;
        let image_record = crate::graphics::ImageRecord {
            protocol: crate::graphics::GraphicsProtocol::Sixel,
            image: sixel_image,
            animation: None,
            action: crate::graphics::ImageAction::Display,
            display: crate::graphics::ImageDisplay {
                should_move_cursor: should_scroll_cursor,
                sixel_background: Some(sixel_graphic.get_sixel_background()),
                ..crate::graphics::ImageDisplay::default()
            },
            anchor: if should_scroll_cursor {
                anchor_position
            } else {
                (0, 0)
            },
        };
        self.apply_sixel_image_record(
            &image_record,
            should_scroll_cursor,
            self.modes.is_sixel_cursor_right_enabled,
            sixel_image_source,
        )
        .map_err(
            |placement_error| crate::graphics::GraphicsError::PlacementRejected {
                protocol: crate::graphics::GraphicsProtocol::Sixel,
                placement_error,
            },
        )?;
        Ok(Some(image_record))
    }

    /// Create per-pane state for a terminal of `pty_size`: the primary screen
    /// blank, the alternate screen with no grid and blanks in the default
    /// style, the cursor at the top-left and visible, default pen, no title.
    pub fn from_pty_size(pty_size: PtySize) -> Self {
        Self::with_scrollback(pty_size, ScrollbackLimit::default())
    }

    /// Like [`from_pty_size`](Self::from_pty_size), but with an explicit scrollback limit.
    pub fn with_scrollback(pty_size: PtySize, scrollback_limit: ScrollbackLimit) -> Self {
        let blank_screen =
            Grid::build_blank(pty_size.row_count, pty_size.column_count, Style::default());
        let home_cursor = Cursor {
            row: 0,
            column: 0,
            is_visible: true,
            is_wrap_pending: false,
            is_origin_mode_enabled: false,
            saved: None,
        };
        TerminalState {
            cell_size: None,
            primary: blank_screen,
            alternate: AlternateScreen::Blank {
                fill_style: Style::default(),
            },
            active_screen: Screen::Primary,
            primary_cursor: home_cursor,
            alternate_cursor: home_cursor,
            primary_render: RenderState::new(),
            alternate_render: RenderState::new(),
            native_images: Vec::new(),
            native_fragment_count_by_image_source_id: HashMap::new(),
            primary_image_placements: Vec::new(),
            primary_image_history: Vec::new(),
            alternate_image_placements: Vec::new(),
            kitty_images: Vec::new(),
            next_image_placement_id: images::get_default_next_image_placement_id(),
            next_image_content_id: images::get_default_next_image_content_id(),
            modes: TerminalModes::default(),
            sixel_palette: SixelPalette::default(),
            tab_stops: build_default_tab_stops(pty_size.column_count),
            title: None,
            reported_working_directory: None,
            is_title_changed: false,
            is_working_directory_changed: false,
            shell_integration_state: ShellIntegrationState::default(),
            program_facts: Vec::new(),
            open_osc99_notification: None,
            osc_texts: VecDeque::new(),
            hyperlink_table: HyperlinkTable::new(),
            scrollback: Scrollback::from_scrollback_limit(scrollback_limit),
            primary_scroll_region: None,
            alternate_scroll_region: None,
            primary_horizontal_margins: None,
            alternate_horizontal_margins: None,
            primary_keyboard_stack: KeyboardStack::default(),
            alternate_keyboard_stack: KeyboardStack::default(),
            cluster: String::new(),
            cluster_base: None,
            last_printed_character: None,
            device_query_replies: Vec::new(),
            is_clipboard_copy_allowed: false,
            is_synchronized_update_open: false,
            is_xtgettcap_request_open: false,
            xtgettcap_request_bytes: Vec::new(),
            is_xtgettcap_request_overflowed: false,
        }
    }

    /// Resize the tab-stop table while keeping stops in surviving columns.
    fn resize_tab_stops(&mut self, column_count: u16) {
        self.tab_stops.truncate(column_count as usize);
        let retained_tab_stop_count = self.tab_stops.len();
        self.tab_stops.extend(
            build_default_tab_stops(column_count)
                .into_iter()
                .skip(retained_tab_stop_count),
        );
    }

    /// Resize both screen buffers to `pty_size`, preserving their contents.
    ///
    /// The primary screen REFLOWS: soft-wrapped rows re-join into logical
    /// lines ([`RowEnd`](crate::grid::state::RowEnd)) and re-wrap to the new
    /// width, while prompt marks stay with their rows. Text wider than the new
    /// width wraps onto continuation rows, and widening re-joins what an
    /// earlier narrow width wrapped. Rows past the new height scroll into
    /// history (trailing blank padding rows drop instead), a taller screen
    /// pulls history back in, and the cursor stays on its logical line at its
    /// content offset. Cursor-line tracking holds for heights of one row or
    /// more; a zero-row resize parks every row in history without panicking,
    /// and after regrowing the cursor restarts on the first logical line.
    /// The alternate screen has no history: each row crops on the right or
    /// pads with the screen's own background (a wide glyph whose right half is
    /// cut off is blanked), and a height shrink crops off the top. An
    /// alternate screen that holds no grid stays with no grid. Both
    /// screens' vertical and horizontal margins are dropped until the app
    /// issues DECSTBM or DECSLRM again.
    /// Primary image anchors follow their row's reflowed text and remain in the
    /// primary history list while any of their cells stay addressable.
    /// Alternate placements follow the cropped rows and retain their image scale.
    /// Both cursors are clamped into the new bounds with their wrap latch
    /// cleared, and an in-progress grapheme cluster is dropped.
    pub fn resize_terminal_state(&mut self, pty_size: PtySize) {
        let alternate_fill = self.alternate_render.style.get_background_fill_style();
        let (previous_row_count, _) = self.primary.get_grid_dimensions();

        self.resize_tab_stops(pty_size.column_count);
        self.reflow_primary(pty_size);

        // The alternate screen keeps what fits: crop off the top, pad at the
        // bottom, no history on either side. Row metadata follows each row.
        let dropped_top_row_count = match &self.alternate {
            AlternateScreen::Blank { .. } => {
                usize::from(previous_row_count).saturating_sub(usize::from(pty_size.row_count))
            }
            AlternateScreen::Allocated(alternate_grid) => {
                let mut alternate_rows: Vec<(Vec<Cell>, RowMetadata)> = alternate_grid
                    .list_row_cells()
                    .enumerate()
                    .map(|(row_index, row_cells)| {
                        (
                            row_cells.to_vec(),
                            alternate_grid.get_row_metadata(row_index as u16),
                        )
                    })
                    .collect();
                for (row_cells, _) in &mut alternate_rows {
                    crop_columns(row_cells, pty_size.column_count, alternate_fill);
                }
                let dropped_top_row_count = alternate_rows
                    .len()
                    .saturating_sub(pty_size.row_count as usize);
                alternate_rows.drain(..dropped_top_row_count);
                alternate_rows.resize(
                    pty_size.row_count as usize,
                    (
                        vec![
                            Cell::build_blank_with_style(alternate_fill);
                            pty_size.column_count as usize
                        ],
                        RowMetadata::default(),
                    ),
                );
                self.alternate = AlternateScreen::Allocated(Grid::from_rows_with_metadata(
                    alternate_rows,
                    pty_size.column_count,
                    alternate_fill,
                ));
                dropped_top_row_count
            }
        };
        self.alternate_cursor.row = self
            .alternate_cursor
            .row
            .saturating_sub(u16::try_from(dropped_top_row_count).unwrap_or(u16::MAX));

        self.remap_alternate_image_placements(|row_index, column_index| {
            Some((
                row_index.checked_sub(u16::try_from(dropped_top_row_count).ok()?)?,
                column_index,
            ))
        });
        self.rebuild_native_fragment_count_by_image_source_id();

        // Clamp both cursors to the new bounds.
        self.primary_cursor.row = min(
            self.primary_cursor.row,
            pty_size.row_count.saturating_sub(1),
        );
        self.primary_cursor.column = min(
            self.primary_cursor.column,
            pty_size.column_count.saturating_sub(1),
        );
        self.primary_cursor.is_wrap_pending = false;

        self.alternate_cursor.row = min(
            self.alternate_cursor.row,
            pty_size.row_count.saturating_sub(1),
        );
        self.alternate_cursor.column = min(
            self.alternate_cursor.column,
            pty_size.column_count.saturating_sub(1),
        );
        self.alternate_cursor.is_wrap_pending = false;

        // Both margin axes are dropped: the resized screens use their full
        // dimensions until the app issues DECSTBM or DECSLRM again.
        self.primary_scroll_region = None;
        self.alternate_scroll_region = None;
        self.primary_horizontal_margins = None;
        self.alternate_horizontal_margins = None;

        // An in-progress cluster is dropped: its recorded base position indexes
        // the old geometry.
        self.reset_cluster();
    }

    /// Which screen (primary or alternate) is currently displayed and written to.
    pub fn get_active_screen(&self) -> Screen {
        self.active_screen
    }

    /// Whether the primary screen — the one that keeps scrollback history — is
    /// the active one. `false` while a full-screen program holds the alternate
    /// screen, which keeps no history.
    pub fn is_primary_screen_active(&self) -> bool {
        matches!(self.active_screen, Screen::Primary)
    }

    /// The screen buffer currently displayed and written to — `primary` or
    /// `alternate`, per the active screen.
    pub fn get_active_grid(&self) -> &Grid {
        match self.active_screen {
            Screen::Primary => &self.primary,
            Screen::Alternate => self.alternate.get_active_grid(),
        }
    }

    /// The alternate screen's `(row_count, column_count)`: its grid's, or the
    /// primary screen's at [`AlternateScreen::Blank`].
    fn get_alternate_grid_dimensions(&self) -> (u16, u16) {
        self.alternate
            .get_allocated_grid()
            .unwrap_or(&self.primary)
            .get_grid_dimensions()
    }

    /// Mutable access to the active screen buffer, for writing cells. A frame
    /// that shares a row's snapshot keeps the contents the row had when the
    /// frame took it.
    pub(crate) fn get_active_grid_mut(&mut self) -> &mut Grid {
        match self.active_screen {
            Screen::Primary => &mut self.primary,
            Screen::Alternate => self.alternate.get_active_grid_mut(),
        }
    }

    /// This pane's text as one space addressed by absolute row number: the
    /// retained history plus the live screen on the primary, and the screen
    /// alone on the alternate, which keeps no history of its own.
    ///
    /// The scrollback belongs to the primary and stays while the alternate is
    /// up; the alternate's view holds its grid alone. A word or line grown from
    /// the alternate's top row stops at that row.
    pub fn get_text_view(&self) -> TextView<'_> {
        match self.active_screen {
            Screen::Primary => {
                TextView::from_scrollback_and_grid(&self.scrollback, self.get_active_grid())
            }
            Screen::Alternate => TextView::from_grid_without_scrollback(
                self.get_active_grid(),
                self.scrollback.get_total_pushed_line_count(),
            ),
        }
    }

    /// How far the view is *actually* scrolled when `offset` was asked for:
    /// `offset` clamped to the retained line count, and `0` on the alternate
    /// screen (which keeps no scrollback) or with no history to show.
    ///
    /// This is the one place the clamp happens; the composed grid, the scroll
    /// indicator, cursor suppression, and the row a selection resolves to all
    /// read it.
    pub fn compute_effective_view_offset(&self, offset: usize) -> usize {
        if !self.is_primary_screen_active() {
            return 0;
        }
        offset.min(self.scrollback.get_retained_line_count())
    }

    /// The rows the renderer should draw at scrollback view `offset` — lines
    /// scrolled up from the live bottom, `0` following live output — top to
    /// bottom, paired with the *effective* offset actually shown.
    ///
    /// The effective offset is the single source of truth for how far the view is
    /// scrolled: it is `0` — the rows are the active screen's — when `offset`
    /// is `0`, on the alternate screen (which keeps no scrollback), or with
    /// empty history. In every other case it is `offset` clamped to the
    /// retained line count: an over-scrolled or stale value stops at the oldest
    /// line. The composed rows, the scroll indicator, and cursor suppression all
    /// read the returned value.
    ///
    /// A non-zero effective offset lists a window `row_count` tall from the
    /// primary screen: its top rows are the newest scrollback lines, its lower
    /// rows the top of the live grid. A view scrolled that many lines up shows
    /// that much history with the rest of the live screen below. Each row is a
    /// shared snapshot: no cell is copied.
    ///
    /// Every history row holds the primary screen's column count, with the
    /// default blanks that padded it out to that width.
    pub fn get_scrolled_view(&self, offset: usize) -> (Vec<Arc<RowSnapshot>>, usize) {
        let scrolled = self.compute_effective_view_offset(offset);
        if scrolled == 0 {
            return (self.get_active_grid().list_row_snapshots().collect(), 0);
        }

        let (row_count, _) = self.primary.get_grid_dimensions();
        let history = self.scrollback.list_retained_lines();
        let retained_line_count = history.len();

        // The visible window: the `scrolled` newest history rows, then the live
        // rows, capped at the screen height.
        let window_row_snapshots = history
            .iter()
            .skip(retained_line_count - scrolled)
            .cloned()
            .chain(self.primary.list_row_snapshots())
            .take(row_count as usize)
            .collect();
        (window_row_snapshots, scrolled)
    }

    /// The window/tab title set by OSC 0/1/2, or `None` if the app has not set
    /// one.
    pub fn get_title(&self) -> Option<&str> {
        self.title.as_deref()
    }

    /// Drop the OSC 0/1/2 title, and mark the change when there was one.
    fn clear_title(&mut self) {
        if self.title.take().is_some() {
            self.is_title_changed = true;
        }
    }

    /// Whether the title ([`get_title`](Self::get_title)) changed value since
    /// the last call, and clear the mark. An OSC 0/1/2 naming another title,
    /// a reset (`ESC c`) that cleared a title, and a command end (`OSC 133`) that
    /// cleared one, set the mark. An OSC 0/1/2
    /// that repeats the current title leaves it as it is.
    ///
    /// On a pane titled `htop`, `ESC ] 2 ; vim BEL` makes the next call give
    /// `true`. A second `ESC ] 2 ; vim BEL` makes the call after that give
    /// `false`.
    pub fn take_title_change(&mut self) -> bool {
        std::mem::take(&mut self.is_title_changed)
    }

    /// The working directory last reported by the shell via OSC 7 (its host and
    /// decoded path), or `None` if none has been reported. The pane-spawn layer
    /// compares the host to the local machine before inheriting the path; a
    /// directory reported from a remote host (over SSH) is not opened locally.
    pub fn get_current_working_directory(&self) -> Option<&ReportedWorkingDirectory> {
        self.reported_working_directory.as_ref()
    }

    /// Whether the reported working directory
    /// ([`get_current_working_directory`](Self::get_current_working_directory))
    /// changed value since the last call, and clear the mark. An OSC 7 naming
    /// another host or path sets the mark. An OSC 7 that repeats the current
    /// directory, or that does not parse, leaves it as it is.
    pub fn take_working_directory_change(&mut self) -> bool {
        std::mem::take(&mut self.is_working_directory_changed)
    }

    /// Whether the cursor should be drawn — toggled by DECTCEM (`?25`).
    pub fn is_cursor_visible(&self) -> bool {
        self.get_active_cursor().is_visible
    }

    /// Whether bracketed-paste mode (`?2004`) is active — the input layer reads
    /// this to decide whether to bracket a paste in `ESC[200~`…`ESC[201~`.
    pub fn is_bracketed_paste_enabled(&self) -> bool {
        self.modes.is_bracketed_paste_enabled
    }

    /// The active mouse tracking level (`?9`/`?1000`/`?1002`/`?1003`) — the
    /// mouse layer reads this to decide which events to report to the app.
    pub fn get_mouse_tracking(&self) -> MouseTracking {
        self.modes.mouse_tracking
    }

    /// The active mouse report encoding (`?1005`/`?1006`/`?1015`) — the mouse
    /// layer reads this to format the coordinates of a report.
    pub fn get_mouse_encoding(&self) -> MouseEncoding {
        self.modes.mouse_encoding
    }

    /// Whether alternate-scroll mode (`?1007`) is active — the mouse layer reads
    /// this to translate wheel motion into arrow keys on the alternate screen.
    pub fn is_alternate_scroll_enabled(&self) -> bool {
        self.modes.is_alternate_scroll_enabled
    }

    /// Whether application-cursor-keys mode (DECCKM `?1`) is active — the input
    /// layer reads this to pick the arrow-key byte form.
    pub fn is_application_cursor_keys_enabled(&self) -> bool {
        self.modes.is_application_cursor_keys_enabled
    }

    /// Whether reverse-video mode (DECSCNM `?5`) is active — the renderer reads
    /// this to swap foreground and background across the screen.
    pub fn is_reverse_video_enabled(&self) -> bool {
        self.modes.is_reverse_video_enabled
    }

    /// Whether cursor-blink mode is active — the renderer reads this to blink
    /// the cursor cell. Set by `?12` (att610) and by DECSCUSR, whose style
    /// value says both shape and blink; the last of the two to arrive wins.
    pub fn is_cursor_blink_enabled(&self) -> bool {
        self.modes.is_cursor_blink_enabled
    }

    /// The shape the cursor is drawn as (DECSCUSR), or `None` while the pane has
    /// asked for no shape — the renderer reads this to pick the outer terminal's
    /// cursor style: vim's insert-mode bar shows as a bar, and a pane that never
    /// asked leaves the user's own cursor alone.
    pub fn get_cursor_shape(&self) -> Option<CursorShape> {
        self.modes.cursor_shape
    }

    /// The pane's scrollback history. The renderer reads its rows to compose a
    /// scrolled-back view.
    pub fn get_scrollback(&self) -> &Scrollback {
        &self.scrollback
    }

    /// Drain the program facts, oldest first, leaving the list empty.
    pub(crate) fn take_program_facts(&mut self) -> Vec<ProgramFact> {
        std::mem::take(&mut self.program_facts)
    }

    /// The number of program facts not yet taken.
    pub(crate) fn get_program_fact_count(&self) -> usize {
        self.program_facts.len()
    }

    /// Queue `osc_texts`, oldest first, behind the texts already queued. The
    /// next OSC whose command is an [`OscTextCommand`] that the VTE parser
    /// dispatches takes the oldest queued text.
    pub(crate) fn queue_osc_texts(&mut self, osc_texts: Vec<OscText>) {
        self.osc_texts.extend(osc_texts);
    }

    /// Append `program_fact` after the facts not yet taken. A
    /// [`ProgramFact::Bell`] is not appended when the newest fact not yet taken
    /// is a `Bell`: BEL, BEL, BEL gives `[Bell]`, and BEL, OSC 9, BEL gives
    /// `[Bell, Notify, Bell]`.
    fn push_program_fact(&mut self, program_fact: ProgramFact) {
        if program_fact == ProgramFact::Bell
            && self.program_facts.last() == Some(&ProgramFact::Bell)
        {
            return;
        }
        self.program_facts.push(program_fact);
    }

    /// Drain the queued device-query replies (DA/DSR/DECRQM answers), leaving
    /// the queue empty. The caller writes the returned bytes back into the
    /// pane's PTY.
    #[must_use = "undelivered replies hang the querying app"]
    pub(crate) fn take_device_query_replies(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.device_query_replies)
    }

    /// The scroll region (top and bottom margins) for the active screen, or
    /// `None` if scrolling uses the full height. Margins are zero-based and
    /// inclusive.
    pub fn get_scroll_region(&self) -> Option<(u16, u16)> {
        match self.active_screen {
            Screen::Primary => self.primary_scroll_region,
            Screen::Alternate => self.alternate_scroll_region,
        }
    }

    /// Mutable access to the scroll region for the active screen.
    pub(crate) fn scroll_region_mut(&mut self) -> &mut Option<(u16, u16)> {
        match self.active_screen {
            Screen::Primary => &mut self.primary_scroll_region,
            Screen::Alternate => &mut self.alternate_scroll_region,
        }
    }

    /// The horizontal margins `(left, right)` for the active screen, or `None`
    /// when horizontal operations use the full width.
    pub fn get_horizontal_margins(&self) -> Option<(u16, u16)> {
        match self.active_screen {
            Screen::Primary => self.primary_horizontal_margins,
            Screen::Alternate => self.alternate_horizontal_margins,
        }
    }

    /// Mutable access to the horizontal margins for the active screen.
    pub(crate) fn get_horizontal_margins_mut(&mut self) -> &mut Option<(u16, u16)> {
        match self.active_screen {
            Screen::Primary => &mut self.primary_horizontal_margins,
            Screen::Alternate => &mut self.alternate_horizontal_margins,
        }
    }

    /// The Kitty keyboard flags in effect on the active screen: the top entry
    /// of that screen's stack, or `0` when the stack is empty.
    pub fn get_keyboard_flags(&self) -> u8 {
        match self.active_screen {
            Screen::Primary => self.primary_keyboard_stack.get_current_keyboard_flags(),
            Screen::Alternate => self.alternate_keyboard_stack.get_current_keyboard_flags(),
        }
    }

    /// Mutable access to the Kitty keyboard flag stack for the active screen.
    pub(crate) fn get_active_keyboard_stack_mut(&mut self) -> &mut KeyboardStack {
        match self.active_screen {
            Screen::Primary => &mut self.primary_keyboard_stack,
            Screen::Alternate => &mut self.alternate_keyboard_stack,
        }
    }

    /// The cursor position `(row, column)` on the active screen, both zero-based.
    pub fn get_active_cursor_position(&self) -> (u16, u16) {
        (
            self.get_active_cursor().row,
            self.get_active_cursor().column,
        )
    }

    /// The cursor for the active screen.
    fn get_active_cursor(&self) -> &Cursor {
        match self.active_screen {
            Screen::Primary => &self.primary_cursor,
            Screen::Alternate => &self.alternate_cursor,
        }
    }

    /// Mutable access to the cursor for the active screen.
    fn get_active_cursor_mut(&mut self) -> &mut Cursor {
        match self.active_screen {
            Screen::Primary => &mut self.primary_cursor,
            Screen::Alternate => &mut self.alternate_cursor,
        }
    }

    /// The render state (pen, charsets, GL slot) for the active screen.
    fn get_active_render(&self) -> &RenderState {
        match self.active_screen {
            Screen::Primary => &self.primary_render,
            Screen::Alternate => &self.alternate_render,
        }
    }

    /// Mutable access to the render state for the active screen.
    fn get_active_render_mut(&mut self) -> &mut RenderState {
        match self.active_screen {
            Screen::Primary => &mut self.primary_render,
            Screen::Alternate => &mut self.alternate_render,
        }
    }
}

/// Build the default tab stops at columns 0, 8, 16, and every eighth column.
fn build_default_tab_stops(column_count: u16) -> Vec<bool> {
    (0..column_count)
        .map(|column_index| column_index % 8 == 0)
        .collect()
}

/// `terminal_cell` rebuilt with display `cell_width`, keeping its character, combining
/// marks, and style. `Cell::from_character('가', 2, style)` with a `~` combining mark
/// re-widthed to 1 gives the same character, mark, and style in one column.
fn rebuild_cell_with_width(terminal_cell: &Cell, cell_width: u8) -> Cell {
    let mut rebuilt_cell = Cell::from_character(
        terminal_cell.get_character(),
        cell_width,
        terminal_cell.get_style(),
    );
    for combining_mark in terminal_cell.list_combining_characters() {
        rebuilt_cell.push_combining(*combining_mark);
    }
    rebuilt_cell
}

/// Normalize `row_cells` to exactly `column_count` cells: truncate on the right or pad with
/// blanks in `fill_style`. A wide glyph whose right (width-0) half falls past the new
/// edge leaves its base as the last cell; that dangling base is blanked.
pub(crate) fn crop_columns(row_cells: &mut Vec<Cell>, column_count: u16, fill_style: Style) {
    row_cells.resize(
        column_count as usize,
        Cell::build_blank_with_style(fill_style),
    );
    if let Some(trailing_cell) = row_cells.last_mut() {
        if trailing_cell.get_display_width() > 1 {
            *trailing_cell = Cell::build_blank_with_style(fill_style);
        }
    }
}

#[cfg(test)]
pub(crate) mod tests;
