# `keybinding.kdl` — key bindings

User bindings are applied over built-in bindings. A user binding wins for the
same key. Unchanged keys keep built-in actions.

**Where it goes:** directly in the config directory —
`~/.config/koshi/keybinding.kdl` on Linux,
`~/Library/Application Support/koshi/keybinding.kdl` on macOS,
`%APPDATA%\koshi\config\keybinding.kdl` on Windows. See
[README](README.md#where-the-files-go).

**Any error drops the whole file.** `koshi keys conflicts` reports problems,
and exits 2 when koshi drops the file. Each terminal reads the file again when
it changes. A new file that has an error leaves the running keymap in place,
and a toast names the first problem. A key sequence you are typing stays open
unless the keymap changes.
`koshi keys list` prints the active keymap.

## Top-level settings

`version` is required. Every other setting is optional and may appear at most
once beside the `mode` blocks.

| Key | Value / type | Default | Since |
|---|---|---|---|
| `chord-timeout-ms` | integer — ms a shortcut waits for its next key when it is a complete binding and also the start of a longer one. When the time passes, the complete binding fires. A shortcut that only starts longer ones has no time limit (see [Key sequences](#key-sequences)) | `500` | ≥ 0.1.0 |
| `which-key-delay-ms` | integer — ms from a shortcut's first key until the hint bar shows the keys that continue it. A shortcut that ends sooner leaves the hint bar as it was. `0` shows them with the first key | `300` | ≥ 0.1.0 |
| `max-chord-depth` | integer 0–255 — most keys a single shortcut may chain. A shortcut longer than this can never fire, and `koshi keys conflicts` reports it | `4` | ≥ 0.1.0 |
| `leader` | string — the key `<leader>` stands for in bindings; a modifier run like `"C-"` or a single chord like `"<Space>"` | `"C-"` (the Ctrl modifier run) | ≥ 0.1.0 |
| `unlock-alternative` | string — the chord that leaves locked mode, in place of `<C-l>`. Setting it frees `<C-l>` to rebind, and the whole file is rejected unless the `locked` block also binds this chord to `core:unlock`. A chord plain typing produces is rejected | (none) | ≥ 0.1.0 |

## Key grammar

Keys use angle brackets. Spaces join keys into a sequence.

- `<C-t>` — Ctrl+t. Modifiers: `C` Ctrl, `A` Alt, `S` Shift.
- `<Tab>`, `<CR>`, `<Esc>`, `<BS>` — named keys. A bare word like `Tab` is read
  as one chord *per character* (`T`, `a`, `b`), so always bracket named keys.
- `<leader>p` — leader plus `p`. Leader `"C-"` makes `<C-p>`. Leader
  `"<Space>"` makes `<Space>` then `p`. Explicit keys such as `<A-f>` do not
  move when the leader changes.

### Key sequences

A key that starts a longer shortcut opens a sequence. While the sequence is
open, no key reaches the program. A sequence that is not also a complete
binding waits for its next key with no time limit. A key that continues
nothing is discarded, and the sequence stays open. The sequence ends when a key
completes a binding whose action does not repeat (see
[Repeating keys](#repeating-keys)), when you press `<Esc>`, when the input
mode changes, or, in locked mode, when you press the unlock chord. For example,
in normal mode `<C-p>` then `z` discards `z` and leaves `<C-p>` open, and a
following `n` opens a new pane.

### Repeating keys

Some actions repeat from their prefix. If a shortcut of two or more keys fires
one of them, the shortcut without its last key opens again. The last key alone
then fires the action again. For example, `<C-p> <Left> <Left> <Down>` focuses
the pane on the left, then the next pane on the left, then the pane below.
`<C-p>` stays open after each key.

These actions repeat:

- `core:focus-pane-left`, `core:focus-pane-down`, `core:focus-pane-up`,
  `core:focus-pane-right`
- `core:resize-pane-left`, `core:resize-pane-down`, `core:resize-pane-up`,
  `core:resize-pane-right`
- `core:focus-next-floating-pane`, `core:focus-previous-floating-pane`
- `core:scroll-pane-up`, `core:scroll-pane-down`

`koshi keys describe` prints `continuous: true` for a shortcut that fires one
of them. Every other action, a plugin action included, does not repeat.

The prefix that opens again is an open sequence like any other:

- A key bound under it fires its action. If that action repeats, the prefix
  stays open. If it does not, the prefix ends. For example, `<C-p> <Left> n`
  focuses the pane on the left, opens a new pane, and ends `<C-p>`.
- A key bound to nothing under it is discarded, and the prefix stays open. For
  example, `<C-p> <Left> a` focuses the pane on the left and discards `a`.
- `<Esc>` ends it, and the program receives no key.
- `chord-timeout-ms` does not end it. It waits for its next key with no time
  limit.
- The hint bar keeps the timing of the first key. With the default
  `which-key-delay-ms 300`, the hint bar shows the keys that continue `<C-p>`
  300 ms after `<C-p>`. A repeated `<Left>` does not restart that wait.

A one-key shortcut opens no prefix. With `bind "<A-h>" "core:focus-pane-left"`,
each `<A-h>` focuses the pane on the left once, and the next key goes where it
went before.

### Key names in the hint bar

The hint bar and the keybinding hint popup name keys in words: `Enter`,
`Esc`, `Space`, `Backspace`, `Tab`. A key that starts longer keys shows
the built-in name of its group, such as `PANE` for `<C-p>`. If your own
`bind` or `remove` changes a key under it, the name adds the count of the
keys under it: `PANE +7`. A key with no built-in name shows the count alone:
`+3`.

## `mode` blocks

A `mode` block holds the bindings for one built-in keymap — `"normal"`,
`"locked"`, `"pane-placement"`, `"pane-move-choice"`, `"floating-pane-move"`,
`"floating-pane-tray"`, `"notification-center"`, `"session-list"`,
`"file-upload-question"`, `"file-upload-progress"`, `"send-enter-question"`,
or `"keybinding-hint-popup"`. Normal and locked are base modes. The other ten are
local modes. Each one takes priority over the base mode while it is open, and
`"keybinding-hint-popup"` takes priority over every other mode. The two file
upload modes and `"send-enter-question"` bind only the keys of their card
([File upload card](#file-upload-card),
[Question before Enter](#question-before-enter)).

A block for any other mode name, such as `mode "resize"`, binds nothing. The
rest of the file still applies, and `koshi keys conflicts` warns that the mode
is unregistered.

- `bind "<key>" "core:action"` — exactly two strings: the key sequence and the
  **full** action reference (namespaced, e.g. `core:new-tab`; a bare `new-tab`
  is rejected with a hint). A `bind` takes no arguments — a fixed choice lives
  in the action name (`core:new-pane-left`), an open value lives in the CLI.
- `remove "<key>"` — void a key in this mode, so lower layers no longer bind it.

Run `koshi actions list` to see every action name you can bind to. `koshi
actions run <action>` runs one action from a shell, as a key bound to it runs
it: `koshi actions run toggle-notification-center` opens the notification
center.

## Full example

Complete built-in keymap. `<leader>` bindings follow the configured leader.
`<C-l>`, `<A-f>`, `<A-n>`, `<A-o>`, `<A-/>`, `<A-v>`, Tab, and Shift+Tab stay fixed. `unlock-alternative`
and `remove` are commented out: by default, koshi has no alternative unlock
chord and removes no key.

```kdl
// keybinding.kdl — the complete default keymap.
version 3

chord-timeout-ms 500
which-key-delay-ms 300
max-chord-depth 4
leader "C-"                      // the leader = the Ctrl modifier run (default)
// unlock-alternative "<A-u>"    // replaces <C-l>; also bind it to core:unlock in "locked"

mode "normal" {
    // reserved lock/unlock chord — explicit, never moves with the leader
    bind "<C-l>" "core:lock"

    // leader-relative — rebind `leader` and all of these move together
    bind "<leader>q" "core:quit"
    bind "<leader>g" "core:mouse-select"
    bind "<leader>p n" "core:new-pane"          // <C-p> n with the default leader
    bind "<leader>p h" "core:new-pane-left"
    bind "<leader>p j" "core:new-pane-down"
    bind "<leader>p k" "core:new-pane-up"
    bind "<leader>p l" "core:new-pane-right"
    bind "<leader>p s" "core:new-pane-stacked"  // <C-p> s: a new pane in the focused pane's stack
    bind "<leader>p f" "core:new-pane-floating"
    bind "<leader>p m" "core:begin-pane-placement"
    bind "<leader>p u" "core:toggle-pane-floating"
    bind "<leader>p <S-u>" "core:dock-floating-pane"             // <C-p> U docks every pane of the floating pane
    bind "<leader>p o" "core:undock-pane"                        // <C-p> o moves one pane out of its floating pane
    bind "<leader>p <Tab>" "core:focus-next-floating-pane"       // repeats: the prefix stays open
    bind "<leader>p <S-Tab>" "core:focus-previous-floating-pane"
    bind "<leader>p w" "core:toggle-floating-pane-tray"
    bind "<leader>p i" "core:toggle-pane-pinned"
    bind "<leader>p x" "core:close-pane-tree"
    bind "<leader>p <Left>" "core:focus-pane-left"              // repeats: the prefix stays open
    bind "<leader>p <Down>" "core:focus-pane-down"
    bind "<leader>p <Up>" "core:focus-pane-up"
    bind "<leader>p <Right>" "core:focus-pane-right"
    bind "<leader>s <Left>" "core:resize-pane-left"             // repeats: the prefix stays open
    bind "<leader>s <Down>" "core:resize-pane-down"
    bind "<leader>s <Up>" "core:resize-pane-up"
    bind "<leader>s <Right>" "core:resize-pane-right"
    bind "<leader>t n" "core:new-tab"           // <C-t> n with the default leader
    bind "<leader>t x" "core:close-tab"

    // explicit chords — they never move with the leader
    bind "<A-f>" "core:toggle-pane-fullscreen"
    bind "<A-n>" "core:toggle-notification-center"
    bind "<A-o>" "core:toggle-session-list"
    bind "<A-/>" "core:toggle-keybinding-hint-popup"   // in every mode
    bind "<A-v>" "core:upload-clipboard-image"
    bind "<Tab>" "core:next-tab"
    bind "<S-Tab>" "core:previous-tab"

    // remove "<A-f>"            // voids a key in this mode; the default keymap removes no key
}

mode "locked" {
    // locked mode passes every other key straight to the program.
    bind "<C-l>" "core:unlock"
    bind "<leader>q" "core:quit"
    bind "<leader>g" "core:mouse-select"
    bind "<A-/>" "core:toggle-keybinding-hint-popup"
    bind "<A-v>" "core:upload-clipboard-image"
}

mode "pane-placement" {
    // Placement owns these keys while a pane placement is open.
    bind "<Left>" "core:select-pane-target-left"
    bind "<Down>" "core:select-pane-target-down"
    bind "<Up>" "core:select-pane-target-up"
    bind "<Right>" "core:select-pane-target-right"
    bind "<S-Left>" "core:select-pane-insertion-left"
    bind "<S-Down>" "core:select-pane-insertion-down"
    bind "<S-Up>" "core:select-pane-insertion-up"
    bind "<S-Right>" "core:select-pane-insertion-right"
    bind "<Space>" "core:cycle-pane-placement-span"
    bind "s" "core:toggle-pane-placement-stack"
    bind "<Tab>" "core:select-next-placement-tab"
    bind "<S-Tab>" "core:select-previous-placement-tab"
    bind "<CR>" "core:confirm-pane-placement"
    bind "<Esc>" "core:cancel-pane-placement"
    bind "<A-/>" "core:toggle-keybinding-hint-popup"
}

mode "pane-move-choice" {
    // The chooser owns these keys while it is open.
    bind "t" "core:begin-tiled-pane-placement"
    bind "f" "core:begin-floating-pane-move"
    bind "<CR>" "core:confirm-pane-move-choice"
    bind "<Esc>" "core:cancel-pane-move-choice"
    bind "<A-/>" "core:toggle-keybinding-hint-popup"
}

mode "floating-pane-move" {
    // Floating pane move mode owns these keys while it is open.
    bind "<Left>" "core:move-floating-pane-left"
    bind "<Down>" "core:move-floating-pane-down"
    bind "<Up>" "core:move-floating-pane-up"
    bind "<Right>" "core:move-floating-pane-right"
    bind "<Tab>" "core:select-next-floating-pane"
    bind "<S-Tab>" "core:select-previous-floating-pane"
    bind "<CR>" "core:confirm-floating-pane-move"
    bind "<Esc>" "core:cancel-floating-pane-move"
    bind "<A-/>" "core:toggle-keybinding-hint-popup"
}

mode "floating-pane-tray" {
    // The floating pane tray owns these keys while it is open.
    bind "<Left>" "core:select-tray-tile-left"
    bind "<Down>" "core:select-tray-tile-down"
    bind "<Up>" "core:select-tray-tile-up"
    bind "<Right>" "core:select-tray-tile-right"
    bind "k" "core:select-tray-tile-up"
    bind "j" "core:select-tray-tile-down"
    bind "?" "core:toggle-keybinding-hint-popup"
    bind "<CR>" "core:activate-selected-tray-tile"
    bind "a" "core:toggle-minimize-all-floating-panes"
    bind "<Esc>" "core:close-floating-pane-tray"
    bind "<leader>p w" "core:toggle-floating-pane-tray"
    bind "<A-/>" "core:toggle-keybinding-hint-popup"
}

mode "notification-center" {
    // The notification center owns these keys while it is open.
    bind "<Up>" "core:select-newer-notification"
    bind "<Down>" "core:select-older-notification"
    bind "k" "core:select-newer-notification"
    bind "j" "core:select-older-notification"
    bind "?" "core:toggle-keybinding-hint-popup"
    bind "x" "core:dismiss-selected-notification"
    bind "<CR>" "core:open-selected-notification"
    bind "<Del>" "core:deny-selected-download"
    bind "y" "core:accept-selected-question"
    bind "n" "core:deny-selected-question"
    bind "c" "core:clear-notifications"
    bind "u" "core:undo-notification-clear"
    bind "<Esc>" "core:close-notification-center"
    bind "<A-n>" "core:toggle-notification-center"
    bind "<A-/>" "core:toggle-keybinding-hint-popup"
}

mode "session-list" {
    // The session list owns these keys while it is open.
    bind "<Up>" "core:select-previous-session-list-row"
    bind "<Down>" "core:select-next-session-list-row"
    bind "k" "core:select-previous-session-list-row"
    bind "j" "core:select-next-session-list-row"
    bind "<CR>" "core:open-selected-session-list-row"
    bind "/" "core:find-in-session-list"
    bind "n" "core:start-session-from-list"
    bind "r" "core:reload-session-list"
    bind "?" "core:toggle-keybinding-hint-popup"
    bind "<Esc>" "core:close-session-list"
    bind "<A-o>" "core:toggle-session-list"
    bind "<A-/>" "core:toggle-keybinding-hint-popup"
}

mode "file-upload-question" {
    // The question card takes these keys while it shows. Every other key
    // resolves in the base mode.
    bind "<CR>" "core:upload-pasted-files"
    bind "<Esc>" "core:paste-pasted-text"
    bind "<A-/>" "core:toggle-keybinding-hint-popup"
}

mode "file-upload-progress" {
    // The progress card takes these keys while it shows. Every other key
    // resolves in the base mode.
    bind "<Esc>" "core:stop-file-upload"
    bind "<A-/>" "core:toggle-keybinding-hint-popup"
}

mode "send-enter-question" {
    // The question before Enter takes these keys while it shows. Every other
    // key drops the Enter that waits, then resolves in the base mode.
    bind "<C-y>" "core:send-enter"
    bind "<Esc>" "core:cancel-enter"
    bind "<A-/>" "core:toggle-keybinding-hint-popup"
}

mode "keybinding-hint-popup" {
    // The keybinding hint popup owns these keys while it is open.
    bind "<Up>" "core:scroll-keybinding-hint-popup-up"
    bind "<Down>" "core:scroll-keybinding-hint-popup-down"
    bind "k" "core:scroll-keybinding-hint-popup-up"
    bind "j" "core:scroll-keybinding-hint-popup-down"
    bind "?" "core:toggle-keybinding-hint-popup"
    bind "<PageUp>" "core:scroll-keybinding-hint-popup-page-up"
    bind "<PageDown>" "core:scroll-keybinding-hint-popup-page-down"
    bind "<Esc>" "core:close-keybinding-hint-popup"
    bind "<A-/>" "core:toggle-keybinding-hint-popup"
}
```

## Pane placement mode

`core:begin-pane-placement` opens the local `pane-placement` mode when this
client draws no floating pane that it did not pin. Otherwise it opens the pane
move chooser (see [below](#the-pane-move-chooser)). Pane placement mode moves
tiled and stacked panes only: its pane is the focused pane of the active tab,
also while a floating pane is focused. While it is open, this client draws no
floating pane, and a click never reaches one. The mode keeps the
current base mode: a client that enters it from locked mode is still locked
when the mode ends. The default `locked` keymap binds no key that opens it. A
locked client opens it by dragging a pane's grab handle, or with a key bound in
the `locked` block, such as `bind "<leader>p m" "core:begin-pane-placement"`.
While it is active, the `pane-placement` keymap has priority over
the normal or locked keymap. An unbound key and every key release are consumed
by placement.

The default `pane-placement` bindings are:

- Arrow keys choose a destination pane. A collapsed stack member is a
  destination at its header strip: in a stack `[A, B, C open]`, Up from `C`
  picks `B`, and Enter gives `[A, C open, B]` on this client's screen. A swap
  trades places, so a pane that lands in a stack slot joins that stack and a
  stack member that lands in a plain slot leaves it.
- Shift+Arrow keys choose a split edge. Toward a stacked pane, the edge belongs
  to the whole stack, and the placed pane lands beside the stack as a plain pane.
- Space cycles the available split spans.
- `s` (`core:toggle-pane-placement-stack`) switches the target between a
  swap with a pane, or a split edge of a pane, and that pane's stack. In
  `[A | B]` with `A` picked, Right then `s` targets the stack of `B`, and
  Enter gives the stack `[B, A]` with `A` open on this client's screen.
  Pressed on the stack target, `s` goes back to the swap. On the split edge
  of a whole stack, `s` targets that stack, and pressed again it picks the
  swap with the member that stack shows open. On the edge of a whole tab,
  `s` targets the pane or the stack that fills the tab: in a tab that holds
  only the stack `[S1, S2]` with `S2` open, `s` targets that stack, and
  Enter gives the stack `[S1, S2, A]`. A tab that a split fills has no stack
  target, and `s` changes nothing there.
- Tab and Shift+Tab preview the next or previous visible tab with the pane
  placed at the right edge of that whole tab. Enter places it there: from tab
  `#1` `[A | B]`, Tab and Enter on `A` give `#1` `[B]` and `#2` `[C | A]`. In
  that preview, Shift+Arrow picks another edge of the tab and an Arrow picks a
  pane in that tab to swap with. Returning to the pane's own tab selects no
  destination.
- A left-button drag previews the pane under the pointer and a valid release
  submits the placement. Pressing a pane's content, its grab handle, or a
  collapsed stack header picks that pane up. On the tab you are on, the pane
  also takes focus, so a collapsed member opens in its stack as the drag
  starts. On a tab you only preview, focus stays where it is and a collapsed
  member stays collapsed. A release over a target with no room sends nothing,
  and the target stays selected. A drag that began on a grab handle outside
  pane placement mode ends there, and nothing moves. A valid release of that
  drag ends pane placement mode: the tabline shows the mode the client was in
  before the drag, such as `LOCK` or no mode tag, whether the session accepts or
  rejects the placement, and whatever
  `stay-in-pane-placement-mode-after-placement` says.
- Enter submits the selected placement. Pane placement mode stays active after
  the session accepts it, unless `koshi.kdl` sets
  `stay-in-pane-placement-mode-after-placement #false`.
- If the selected target has no room, the preview draws the tab as it is.
  The moving pane reads `Moving pane cannot go there`, and the target's panes
  read `No room for this pane in <name>`, or `No room for the panes left in
  <name>` when the pane's own tab cannot hold the panes it leaves behind. A
  tab that no client would show with a pane area reads `No room to show
  <name>`, and any other refusal reads `This place is not available`. Enter
  then changes nothing, and the target stays selected until you pick another
  target or press Escape.
- Escape runs `core:cancel-pane-placement`, discards the unconfirmed placement,
  and returns to the base normal or locked mode.

Every placement action is a normal bindable action in the `pane-placement`
block. For example, this changes the cancel key while keeping Escape available
for a different placement action:

```kdl
mode "pane-placement" {
    bind "<Esc>" "core:select-pane-target-right"
    bind "<C-c>" "core:cancel-pane-placement"
}
```

The effective `pane-placement` map must keep one live
`core:cancel-pane-placement` binding. Removing Escape without binding that
action to another key rejects the keymap. The same rule holds for
`core:cancel-pane-move-choice` in `pane-move-choice`,
`core:cancel-floating-pane-move` in `floating-pane-move`,
`core:close-floating-pane-tray` in `floating-pane-tray`,
`core:close-notification-center` in `notification-center`,
`core:close-session-list` in `session-list`, and
`core:close-keybinding-hint-popup` in `keybinding-hint-popup`.

`<leader>p m` opens the mode, then `<Right>` selects a destination instead of
running `core:focus-pane-right`. A normal-mode binding for `<leader>p
<Right>` still applies before placement opens.

### Drag a pane by its grab handle

When the pointer is over the top border of a pane, the pane shows its grab
handle `⠿⠿⠿` beside its top-left corner, and the
[pane buttons](koshi.md#pane-buttons) at its right end. In normal or locked
mode, a drag of the handle onto another pane swaps the two panes. After the
drop, the client stays in normal or locked mode, and typed keys go to the same
pane as before the drag.

In pane placement mode, a drag of a pane onto another pane also swaps them. To
insert the pane instead, press `<C-p> m`, wait for `PLACE PANE` in the
tabline, and hold Shift when the drag starts. While the mode is open, koshi
asks the outer terminal to send mouse events that carry Shift. A terminal that
accepts the request sends Shift with the drag. Another terminal can keep Shift
for its own text selection. Shift+Arrow selects an insertion edge without a
mouse.

Outside pane placement mode, Shift+drag over pane content selects text, and
Shift on a grab handle does not open pane placement mode.

### What the placement preview shows

The preview dims each visible pane that the placement changes. The moving pane
and the destination have different tints. A centered message names the moving
pane and tells what happens to each changed pane or group. Each message stays
inside visible pane content and clear of every visible stack header. A
collapsed stack header keeps its title and its position, and takes the tint of
its role. A group shows its message in an uncovered area of one visible
destination pane. When panes overlap during a slide, the tint of the moving
pane is on top.

## Float and dock a pane

`<leader>p u` (`core:toggle-pane-floating`) floats the pane that holds this
client's input, or docks it when it floats. It opens no mode, and the session
decides between the two when it runs the command.

On a tiled or stacked pane, the key floats the pane up where this client draws
it:

- The pane keeps its id, its program and its scrollback. It keeps its top-left
  cell and its size. Each axis is cut to 90% of the smallest pane area of the
  attached clients, rounded down. A client with a pane area smaller than `5x5`
  does not count. A client that can move its view over a pane counts only while
  every attached client can. A collapsed stack member keeps the top-left cell
  and the size it opens into in its stack: in an `80x22` tab that holds only the
  stack `[vim, htop]` with `vim` open, `htop` floats at `(0, 1)` with the size
  `72x19`.
- The other panes of its tab fill the space it leaves. If the pane was the
  only pane of its tab, the tab closes, and every client on that tab goes to
  the nearest tab.
- The pane takes this client's input. Every other client whose input is on
  the pane also shows it, at the top-left cell where that client draws the
  pane, and keeps typing in it. Every other client holds it minimized. A
  client cannot draw floating panes when its pane area is smaller than `5x5`,
  or when its tab shows `Terminal too small — enlarge window` in place of
  every pane. That client also holds the pane minimized, and its input moves
  to the pane that inherits its focus in the tab. With motion on, the pane
  slides to its floating place in 160 ms.

Example: tab `#1` holds `A | B` in an `80x22` pane area, with `B` focused.
`<C-p> u` leaves `A` alone in tab `#1`, and `B` floats at `(40, 0)` with the
size `40x19`.

On a floating pane, the key docks the pane into this client's active tab:

- Only the pane leaves its floating pane. A floating pane of 2 or more panes
  keeps its other panes, which take the room the pane leaves. It keeps the
  size it asks for. If its panes held it larger than that size, it shrinks to
  the larger of that size and the room its other panes need. Example: with
  `60%` of a 10-column pane area, `[A | B]` asks for 6 columns, needs 8 and
  holds 8. After `B` docks, `[A]` holds 6.
- The session takes the center cell of the box where this client draws the
  pane, grown up by one row for the titlebar strip. For a floating pane of
  one pane, that box is the whole floating pane. The pane docks beside the smallest pane, group or tab span under that
  cell, on the edge of that span nearest the cell. Over a stack, the span is
  the whole stack. Between spans of the same size, the span with fewer panes
  wins. A center cell outside the tab counts from the nearest cell of the
  tab.
- If this client zooms a pane in the tab, the zoomed pane fills the tab, and
  the other panes have no span. The pane docks beside the zoomed pane, or
  beside the whole stack that holds it, and this client leaves the zoom.
- When this client draws the pane nowhere, such as when this client
  minimized it, has a pane area smaller than `5x5`, or zooms another pane of
  the floating pane, the pane docks at the right edge of the whole tab.
- The docked pane takes this client's input: every other floating pane this
  client shows is minimized. Every other client whose input is on the pane
  moves with it in the same way. Every other client keeps the stack member it
  shows open.
- If the tab has no room for the pane, the session refuses the dock with
  `tab <name> has no room for another pane`, and nothing changes.

Example: tab `A | B` fills an `80x22` pane area, and `B` is at `(40, 0)` with
the size `40x22`. Floating pane `F` is drawn at `(62, 6)` with the size
`16x10`. Its center cell `(70, 11)` is 9 cells from the right edge of `B` and
10 cells from its bottom edge. `<C-p> u` docks `F` right of `B`. If this
client zooms `A`, `A` fills the tab, and `<C-p> u` docks `F` right of `A`.

Example: the floating pane `[vim | htop]` is drawn at `(16, 4)` with the size
`48x13`, and `htop` at `(40, 5)` with the size `24x12`. The grown box is
`24x13` at `(40, 4)`, and its center cell is `(52, 10)`. `<C-p> u` in `htop`
docks `htop` alone, and the floating pane keeps `vim` at the size `48x13`.

The session refuses a float, and changes nothing, when the pane is the only
pane of the only tab, or when the session already holds 12 floating panes.

`<leader>p U` (`core:dock-floating-pane`) docks every pane of the floating pane
that holds this client's input into this client's active tab, as one subtree:

- The subtree keeps its splits and its split weights. If no pane of the
  subtree, or of the tab's row or column it docks into, is resized or has a
  minimum or a preferred size, a subtree split in the direction of the dock
  joins that row or column, and every pane keeps its exact share. Else the
  split stays nested, and each resize keeps its cell count: `[vim | htop]`
  resized from `24/24` to `32/16` docks into 40 columns as `28/12`.
- The session takes the center cell of the rect where this client draws the
  floating pane, and docks the subtree beside the span under that cell, as
  `<leader>p u` docks one pane. When this client draws the floating pane
  nowhere, the subtree docks at the right edge of the whole tab.
- The floating pane leaves the session. This client, and every other client
  whose input is on one of its panes, moves to the tab. A client whose input
  was on a docked pane keeps that pane. This client, when its input was on no
  docked pane, takes the pane it focused last in the floating pane.
- Every client that moves, and every client that focuses a pane in the tab,
  keeps the member it shows in each stack of the floating pane. Every other
  client gets no focus in the tab, and sees each stack's own open member when
  it opens the tab.
- If the tab has no room for the subtree, the session refuses the dock with
  `tab <name> has no room for <n> more panes`, and nothing changes. A focused
  tiled pane is refused with `<pane-id> is not in a floating pane`.

Example: tab `A | B` fills an `80x22` pane area, and `B` is at `(40, 0)` with
the size `40x22`. The floating pane `[vim | htop]` is drawn at `(62, 6)` with
the size `16x10`, and its center cell is `(70, 11)`. `<C-p> U` docks both
panes right of `B`: `A` keeps 40 columns, `B` takes 20, and `vim` and `htop`
take 10 each.

`<leader>p o` (`core:undock-pane`) floats the pane that holds this client's
input on its own:

- On a tiled or stacked pane, the key floats the pane as `<leader>p u` does.
- On a pane of a floating pane of 2 or more panes, the pane moves into a new
  floating pane, at the box where this client draws it, grown up by one row
  for the titlebar strip. The floating pane it leaves keeps its other panes
  and the size it asks for.
- A pane alone in its floating pane is refused with `<pane-id> is already
  alone in its floating pane`.

Example: the floating pane `[vim | htop]` is drawn at `(16, 4)` with the size
`48x13`. `<C-p> o` in `htop` floats `htop` at `(40, 4)` with the size `24x13`,
and `[vim]` stays at the size `48x13`.

## Floating pane tray

The tabline shows the tray button `⧉` left of the mode tag, also while the
session holds no floating pane. With the pointer on the button, a tooltip
names the tray and its shortest key: `Floating panes`, then the key of
`core:toggle-floating-pane-tray`. The tooltip shows the name alone when no
key toggles the tray. `<leader>p w`
(`core:toggle-floating-pane-tray`) or a click on the button opens the tray under
the button. The tray lists every floating pane of the session as a tile, in the
order the floating panes were created, then the `+ new` tile:

- A tile shows its number, `1` to `12`, on its top border, and the pane's
  [name and folder](koshi.md#pane-name-and-folder) under it, called the title
  below. A waiting pane has `●` first. A tile is 10 cells wide. A title of 8
  cells or more shows the characters that fit in its first 6 cells, then `…`:
  `logserver` reads `logser…`. A pane with no name and no folder shows its
  number alone.
- A floating pane that holds 2 panes or more shows its pane count at the
  right end of the title row, and the title takes the cells before it, less
  one: with 3 panes, `htop` reads `htop [3]`, and `logserver` reads
  `log… [3]`.
- A lit tile is a pane that this client shows. A gray tile is a pane that
  this client minimized.
- The `+ new` tile sits in the slot right after the last floating pane. With
  no floating pane, it is the first tile. With 12 floating panes, every slot
  holds a pane and the tray shows no `+ new` tile.
- The tray holds 12 slots in 2 rows of 6. A narrow terminal puts fewer slots
  in each row. A terminal too short for every row shows the rows up to the
  selected tile's row, and the bottom border shows the tile's place, such as
  `7/9`.
- The tray's top border reads `Floating panes`, then ` · ` and the full title
  of the tile under the pointer, else of the selected tile: `Floating panes ·
  htop`. A border too narrow for that reads `Panes · htop`. A title too long
  for the cells that are left ends in `…`. While that tile has no title, such
  as the `+ new` tile, the border reads `Floating panes`. Right of the title, the border reads `minimize all` while
  this client shows a floating pane, and `restore all` while it shows none,
  then the close button `✕`. With no floating pane in the session, and in a
  tray of one slot per row, the border has no label.
- The selected tile shows `▌` before its title, in bold.
- The bottom border shows the keys: `←↓↑→ move · Enter open · a minimize all ·
  ? keys · Esc close`. A narrow tray drops whole entries, and keeps
  `Esc close` longest.

While the tray is open, the tabline shows the tag `TRAY`. The
`floating-pane-tray` keymap has priority over the normal or locked keymap, and
the tray consumes every key it does not bind. Opening, selecting, minimizing
and restoring change this client's screen only, and another client sees no
change. The `+ new` tile creates a pane of the session, and every client
gains a tile for it.

- The arrow keys (`core:select-tray-tile-left`, `-down`, `-up`, `-right`)
  select the next tile in that direction. `j` selects down and `k` selects up.
- `?` (`core:toggle-keybinding-hint-popup`) shows every key.
- Enter (`core:activate-selected-tray-tile`) minimizes the pane of a lit tile.
  On a gray tile, it shows the pane on top and focuses it. On the `+ new`
  tile, it closes the tray and creates a floating pane, as
  `core:new-pane-floating` does.
- `a` (`core:toggle-minimize-all-floating-panes`) minimizes every floating
  pane this client shows. When this client shows none, it shows every one, in
  the order the floating panes were created, and focuses the last one. A
  click on `minimize all` or `restore all` does the same.
- A click on a tile does what Enter does on that tile.
- Escape (`core:close-floating-pane-tray`), `<leader>p w`, a click on the
  button and a click on the close button `✕` close the tray.
- A click outside the tray closes the tray. The same click then acts as it
  does with no tray open.

The tray stays open after a tile changes, and it shows each change at once.
It closes when the terminal has no room for it. A lock mode change, a
mouse-select change, the loss of the terminal's focus, a lost link to the
session and a session switch also close it. The tray and the notification
center are never open together: while the center is open, the tray's actions
do nothing. The keybinding hint popup opens over the tray, and the tray stays
open under it.

A minimize shrinks the pane into its tile in 160 ms. With the tray closed, it
shrinks into the cell under the glyph `⧉`, on the top row of the pane area. A
restore grows the pane out of the same tile or cell. With
`reduced-motion #true`, the pane changes in one frame.

Example: the session holds `htop`, `logs` and `notes`, and this client shows
`htop` and `logs`. Tiles 1 and 2 are lit, and tile 3 is gray. Enter on tile 1
minimizes `htop`, and tile 1 turns gray. `a` then minimizes `logs` too, and
the label changes to `restore all`.

## Session list

`<A-o>` (`core:toggle-session-list`) or a click on the session name on the
tabline opens one list of the sessions of this machine and of every saved
server. The terminal moves to the one you pick. The session name shows in
reverse video while the list is open, and the tabline shows the tag
`SESSIONS`. `koshi actions run core:toggle-session-list` opens it too, from a
shell of a session that runs on this machine.

```text
╭ Sessions ─────────────────────────────── ✕ ╮
│ Find: / to type                            │
│ this machine                               │
│ ▌ quiet-lake              3 tabs  here     │
│     1 claude  ~/storefront       ● waiting │
│   + new session                            │
│ staging-1  no answer                       │
╰ Enter open · / find · Esc close ───────────╯
```

The list shows this machine first, then each server that
`koshi remote list` names. Under each machine are its sessions, and under
each session its tabs: the number, the name of the active pane and its folder.
`here` marks the session on the screen. `● waiting` marks a session or a tab
with a pane that waits for you.

The rows of this machine arrive at once. Servers are read at the same time, at
most 16 at once. A server that gave no answer within 10 seconds says
`no answer`. A server that refuses the saved secret says `needs a new invite`,
and one that presents another certificate says `certificate changed`. The
list asks no question about a secret or a host key. A closed list reads
nothing.

The `session-list` keymap has priority over the normal or locked keymap while
the list is open, and the list consumes every key it does not bind. No key
reaches a pane.

- Up or `k` and Down or `j` select the row above or below.
- Enter (`core:open-selected-session-list-row`) moves the terminal to the
  selected session or tab, and asks no question. The screen shows the session
  you are in until the other one shows its first frame. On the session on the
  screen, Enter closes the list and cancels a move under way. On one of its
  tabs, Enter also shows that tab.
- Enter on `+ new session`, or `n` (`core:start-session-from-list`), starts a
  session on that machine and moves the terminal to it. A server offers it only
  when your grant there is for the whole machine.
- `/` (`core:find-in-session-list`) starts the find. The characters you type
  then filter the rows. Escape clears the filter and ends the find.
- `r` (`core:reload-session-list`) reads every machine again.
- Escape (`core:close-session-list`), `<A-o>` or `✕` closes the list.

A click selects a row, and a double click picks it. The wheel scrolls. A
click outside the list closes it, and then acts as it does with no list.

Locked mode binds no key for the list: `<A-o>` goes to the program in the
pane. The click on the session name still opens it. To open it with a key in
locked mode too, bind `core:toggle-session-list` in `mode "locked"`.

A program in a pane cannot read the list, and a terminal attached from another
machine does not show your servers to the session. In a session on another
machine, or of another account, `koshi actions run` refuses every session
list action.

## Notification center

Koshi states each message of its own as a notification: a pane that a signal
killed, a config warning, a key whose command the session refused, or a
terminal that joins or leaves the session. The notification center lists the
notifications of this client, and a toast shows each new one for a short
time. If this client reads its session slower than
the session writes, the session keeps each refusal of this client's commands
until the client catches up. Then equal refusals in a row show as one
notification with their count: `[Koshi] Warning ×3`.

When a terminal attaches to the session or leaves it, every other terminal of
the session gets an `Info` notification with that terminal's label and
number:

- `bob (2) joined remotely` for a terminal on another machine;
- `bob (2) joined from another account on this machine` for a terminal of
  another user of this machine;
- `bob (2) left` for a terminal that detaches, quits, or closes;
- `bob (2) disconnected` for a terminal whose connection ended without
  leaving, as when its link dropped or its koshi process stopped, and for a
  terminal that does not attach again within 60 seconds after the update that
  restarted the session finishes;
- `bob (2) reconnected` for a terminal that attaches again after it
  disconnected.

A `disconnected` notification takes the place of the same terminal's
`reconnected` notification when that notification is the session's newest,
and a `reconnected` notification takes the place of a `disconnected` one the
same way. The card then shows the newest text, and its count rises by 1.
Example: `bob`'s link drops and comes back 3 times while nothing else posts.
Every other terminal sees each change as it happens, and keeps one card:
`[Koshi] Info ×6` above `bob (2) reconnected`.

The arrival notification posts once the new terminal tells the session that
it got the session's answer to its attach. Until then, the session sends the
terminal no screen and no notification, and a key or any other request from
it ends its connection. A new terminal that never tells it so gets no
notification when it arrives or when it leaves, and counts for no other
terminal's notification. A terminal that takes its place back after an
update keeps what it had before the update: when it was announced then, it
counts at once, and its `disconnected` posts as usual. When the answer to
that dial is lost on the way, the next dial comes back as `bob (2)` again:
every other terminal sees `bob (2) disconnected`, then
`bob (2) reconnected`. Example: `bob`'s link drops, and every other
terminal sees `bob (2) disconnected`. The answer to `bob`'s next dial is
lost on the way, and no terminal sees a notification. `bob` dials again,
gets the answer, and every other terminal sees `bob (2) reconnected` once.

A terminal of the account that runs the session gets a notification only as
that account's first or last terminal while another person is attached:
`host (1) joined`, `host (1) left`. A terminal that has not come back yet
after an update, of that account or of another person, still counts until
its `disconnected` notification posts. Example: after an update, `host` and
`carol` are back and `host-2` is not. `host` leaves, and no notification
posts. `host-2` comes back, and no notification posts.

A terminal shows no toast for a notification about itself, and that
notification still counts as unread.

The tabline shows the notification button `●` left of the tray button, also
while this client holds no notification. A tabline with no room for the tray
button shows no notification button. With unread notifications, the button
shows their count: `●3`, and `●99+` above 99. A notification is read once the
center opens after it arrives. The notifications a session holds when a
terminal attaches arrive as read, and show no toast. Example: the session
holds 3 notifications, and `bob` attaches: `bob`'s button reads `●`, and the
center lists the 3 notifications. With no notification, the center reads
`Nothing needs you.`. With the pointer on the button, a tooltip names the
center and its shortest key: `Notifications  Alt+n`. A press on a button
closes the button's tooltip until the pointer leaves the button.

`<A-n>` (`core:toggle-notification-center`) or a click on the button opens the
center. The center covers the right side of the pane area and changes no pane.
It is as tall as the pane area and 1/10 of the pane area's width, from 24 to
48 columns wide. A pane area narrower than 24 columns gives it the full width.
The center slides in from the right edge in 160 ms, and slides out the same
way when it closes. With `reduced-motion #true`, it opens and closes in one
frame.

The center's top border holds the title `Notifications` and the close button
`✕`. Its last row holds `Clear all` while a clear removes a card, `Undo clear`
while there is a clear to undo, and `Clear all · Undo clear` while both apply.
The row is blank in a center with nothing to clear and nothing to undo. Its
bottom border shows the keys, such as `↑↓ move · Esc close`, and the place of
the selected card among the cards, such as `2/14`. An entry shows only while
its key does something: `u undo` while there is a clear to undo, `move` with 2
cards or more, `Enter open` with a card, and `c clear` while a clear removes a
card. A narrow center drops whole entries, and keeps `Esc close` longest. Above
that last row, the center lists one card per notification, newest first. A card
shows a header above the text: `[Koshi] Error` above `pane …a1b2 killed by
signal 9.`. Only koshi's own notifications show `[Koshi]`. A notification from
a program in a pane shows the level first, then ` · ` and the pane's name and
folder: `Warning · cargo test` above `build · failed — exit 101 after 2m 14s`.
No header of a program starts with `[Koshi]`, whatever the program names its
pane. A header too wide for its row loses the end of the name, and the level
stays. A notification that repeats shows the count in its header: `[Koshi]
Warning ×3`, and `Warning ×3 · cargo test`. Each card holds a dismiss button `✕` on its top
border. A card about a pane also holds `↗` left of `✕` while the session holds
that pane, and `pane closed` after the pane closes. When this client held more
notifications than it keeps, the text under the last card reads `3 older
notifications were dropped`.

The center opens with the newest card that asks a question selected and in
view. When no card asks one, it opens with the newest card selected. The
selected card draws its border in the hover color, `▌` in place of its left
border, and bold text. While the center is open, the tabline shows
the tag `NOTIFICATIONS`, and the button shows in reverse video. The
`notification-center` keymap has priority over the normal or locked keymap,
and the center consumes every key it does not bind. No key reaches a pane.

- Up or `k` (`core:select-newer-notification`) and Down or `j`
  (`core:select-older-notification`) select the next card in that direction.
  The center then scrolls the fewest rows that show the whole card. While no
  card is selected, both keys select the card that the center selects when it
  opens.
- Enter (`core:open-selected-notification`) goes to the selected card's pane
  and closes the center. It does nothing on a card about no pane, and it never
  answers a question.
- `?` (`core:toggle-keybinding-hint-popup`) shows every key.
- `x` (`core:dismiss-selected-notification`) and a click on a card's `✕`
  remove that notification. If the removed card was selected, the next older
  card is selected, or the next newer card when no older card is left.
- A card that asks a question holds its answers in its top border and has no
  `✕`. `y` (`core:accept-selected-question`) gives the first answer, such as
  `Allow`, `Open` or `Save`. `n` (`core:deny-selected-question`) gives the
  last answer, such as `Deny`. On a question about an edit that
  waits for a server, neither key loses a file: only a click gives `Discard`,
  `Overwrite desk` or `Send the deletion`. A click on an answer gives
  that answer. Only an answer removes the card: `x` does nothing on it. `y` and
  `n` do nothing on a card that asks nothing.
- An answer that lets something happen, such as `Allow`, `Open` or `Save`,
  acts only after every row of its card was on the screen. Before that, `y` and
  a click on the answer scroll the card to its next rows and answer nothing.
  `Deny` acts at once. Example: a question of 30 rows stands in a center with
  room for 20. The first `y` shows the last rows, and the second `y` gives the
  answer. While the center still slides in, no row counts as shown.
- A center that opened while a question waited closes when no question waits
  in it. An answer by key or by mouse, an answer in another terminal, a
  question that expires, a pane or a session that ends and a lost link all end
  a question. The cards that ask nothing stay in the list. A center that you
  opened while no question waited stays open after the answer to its last
  question.
- The center that opened for a question becomes a center that you opened when
  you use it: you select a card that asks nothing, scroll, click such a card,
  dismiss one, or press `c` or `u`.
- A key that you press while the closed center is still on the screen reaches
  neither the center nor the pane. Example: you press `y` twice, fast, on the
  last question. The first `y` answers it. The second `y` does nothing until
  the screen shows no center, and after that `y` goes to the pane.
- After any other answer, the center selects the next card only when that card
  asks nothing, and else no card. The same holds for a question that ends with no
  answer: the sender stops a download, or another terminal saves the answer.
  A question that arrives while the center is open is not selected. Example: a
  selected download offer stands above `Let desk act on this machine?`. The
  first `y` saves the download, and a second `y` answers nothing.
- A card that asks about a download, `desk sends report.pdf (2.1 MB) to
  /home/user/Downloads`, names the folder the files save to. With no download
  folder known, it reads `desk sends report.pdf (2.1 MB). No download folder is
  known. Set download-folder in koshi.kdl.`. Its answers are `Save` and `Deny`.
  `y` and a click on `Save` save the files to this client's download folder.
  Delete (`core:deny-selected-download`), `n` and a click on `Deny` deny them.
  Delete on any other card does nothing. Enter never answers a question. To
  answer with a key of your own, bind `core:save-selected-download`.
- A card that asks whether a server may act on this machine, `Let desk act
  on this machine? It can open links and files, forward its ports, and ask for
  your clipboard and ssh agent. Change it later in koshi.kdl.`, has the answers `Allow` and `Deny`. It shows at the first join
  to a saved server ([koshi.md](koshi.md#the-question-at-the-first-join)).
- A click on a card's `↗` closes the center and takes this client to the
  card's pane: onto the pane's tab, with the pane focused. A card that shows
  `pane closed` has no `↗`.
- A click on a card selects it. The mouse wheel over the center scrolls it by
  `scroll-lines` rows.
- Escape (`core:close-notification-center`), `<A-n>`, a click on the button,
  and a click on the close button `✕` close the center. Every notification
  stays.
- `c` (`core:clear-notifications`) and a click on `Clear all` remove every
  notification but the cards that ask a question. The center stays open. A
  notification that arrives after the clear stays in the center.
- `u` (`core:undo-notification-clear`) puts back the notifications that the
  last clear removed, in their places, with the ones that arrived after the
  clear. A click on `Undo clear` does the same. The hint bar shows `u` only while
  there is a clear to undo. A second
  clear replaces the first. After the center closes, `u` puts back nothing.
  A clear and its undo change the list of this client only.
- A click outside the center closes it. The same click then acts as it does
  with no center open.

Any other action, a lock mode change and a lost link to the session also
close the center. A keybinding hint popup action does not: the popup opens
over the center, and the center stays open under it. While the center slides out, it takes no key, and a click
on it does nothing. The center
and the floating pane tray are never open together. While the tray is open,
the center's actions do nothing, and a click on the notification button
closes the tray and opens the center. While another local mode is on, such as
pane placement, the move chooser, or floating pane move mode, the center does
not open. It also does not open while the link to the
session is lost. A pane area narrower than 10 columns or
shorter than 6 rows has no room for the center. Then the center does not
open, and a resize to such a size closes it at once. It stays closed when the
pane area grows again. The center and its notifications belong to this client
only. Another client of the same session keeps its own list, and a clear on
one client removes nothing from another.

A toast slides in from the side of its corner, stays, and slides out again:
1 s in, 3 s in place, and 1 s out. When more notifications wait, each part
takes 0.5 s. A slide with more than 0.5 s left then ends in 0.5 s. At most
3 notifications wait for a toast. Each further one joins
one last toast that counts them: `36 more notifications in the center`. Once
that toast shows, it counts no new notification: a notification that arrives
then waits for a toast of its own after it. A click on the toast's ` ✕ `
slides it out at once, and its notification stays in the center. A toast
about a pane that the session holds shows ` ↗ ` left of ` ✕ `. A click on
` ↗ ` takes this client to that pane, and closes the floating pane tray first
when the tray is open. The click does nothing while pane placement, the move
chooser or floating pane move mode is on, while a placement waits for the
session's answer, and while the link to the session is lost. A click on ` ↗ ` that lands this client's input on a waiting pane
ends the wait, as any other click does. A toast that asks a question shows
its answers on its bottom border, such as ` Save` and ` Deny` for a download. A
click on an answer gives it and removes the notification. A toast that has no
room for the whole question shows ` Deny` and ` Read` in their place. ` Read`
opens the center at the card of the question. A click on ` ✕ `
hides the toast, and the question stays in the center. A click anywhere else
on a toast opens the center with that toast's notification selected. A click
on the toast that counts notifications opens the center as `<A-n>` does. The
toast takes no key, so a key typed for the pane never answers it. A question
stays in the center until it is answered, its sender stops, or `koshi.kdl` answers it. The center holds 256 notifications, and a full
center removes its oldest notification that asks no question. At most 255 of
them ask a question. While 255 questions wait, a new download is denied with
`255 questions wait in this terminal`. A new request that asks is refused, and
a notification names it. A question longer than 4096 bytes is refused the same
way, and is never cut. A notification that asks nothing and is longer than 4096
bytes keeps its first part, and ends in `…`.
Opening the center removes every toast. A notification that arrives while the
center is open shows no toast.

The toast is as wide as the center. Its top border holds the header, such as
`[Koshi] Error ×2`, and the close button. It shows at most 2 rows of text, or
at most 12 rows for a question. A pane area too short for
every row keeps the rows that fit, and the last row then ends in `…`. The toast's time stops while the pane area has
no room for a box 10 columns wide that holds the toast's borders and the first
row of its text: 3 rows tall. It also stops after a terminal
resize, until a frame of the new size shows. The `notifications`
block of `koshi.kdl` sets the corner and the time in place, and turns toasts
off.

Example: a build in a command pane fails with exit code 2 while the center is
closed. The toast `[Koshi] Error` `pane …c3d4 exited 2` slides in at the top
right, and the button changes from `●` to `●1`. `<A-n>` opens the center with
the notification on top, and the button changes back to `●`.

## Keybinding hint popup

The hint bar shows only the keys that fit on its row. `<A-/>`
(`core:toggle-keybinding-hint-popup`) opens the keybinding hint popup, which
lists every key of this client's keymap. Every mode binds `<A-/>`, locked mode
included, so the popup opens over every mode. A program in a pane does not get
`<A-/>`. While a key sequence waits for its next key, `<A-/>` opens the popup
on the keys that can come next: `<C-p>` then `<A-/>` opens it on
`Normal › Ctrl+p PANE`, and the sequence ends. To give `<A-/>` back to
programs in one mode, remove it there:

```kdl
mode "locked" {
    remove "<A-/>"
}
```

The statusline shows the button `[?]` on its last three columns. A click on
`[?]` opens the popup in every mode, pane placement and floating pane move
mode included, and a second click closes it. While the popup is open,
the button shows in reverse video. With the pointer on the button, a tooltip
names the popup and its shortest key: `Keybindings  Alt+/`. The tooltip closes
when the button is clicked, and it opens again after the pointer leaves the
button and comes back. A statusline narrower than 3 columns shows no button.

The popup fits its rows: their widest row and their count, plus the border
and one blank column on each side of the text. It takes at most 80% of the
terminal's width and 90% of its height, rounded down, and it is centered. It
draws over every other surface, except a tooltip. Its top border holds the
title `Keybindings` and the close button `✕`, and its bottom border shows the
keys, such as `↑↓ scroll · Esc close`. The popup lists one section per mode,
and each section lists its keys in the order the hint bar shows them:

1. The mode under the popup, its heading followed by `● current`.
2. One section for each key in that mode that starts longer keys, with the
   keys that follow it: `Normal › Ctrl+p PANE` lists `n New Pane`.
3. Every other mode, each with its own sections, in the order of the list in
   [`mode` blocks](#mode-blocks). A mode with no key has no section.

Each key takes its own row: its keys in the key column, then its label two
cells after the column. The key column is as wide as the widest keys of the
popup, at most a third of the text width, and the same in every section.
Keys that run one action share a row, with `|` between them, and each key
shows its own modifiers: `Alt+/|Alt+h`. A rule follows each mode heading, and
a blank row separates two sections:

```text
Normal  ● current
──────────────────────────────────────
Ctrl+p   PANE
Ctrl+q   Quit
Alt+/    Toggle Keybinding Hint Popup

Normal › Ctrl+p PANE
←|↓|↑|→  Focus Pane
n        New Pane
x        Close Pane
```

The title of the popup shows the version of your koshi, such as
`Keybindings · v0.8.0`.

The colors come from the theme ([theme.md](theme.md)). The popup fills no
cell with a background color:

- A mode heading is bold `ramp-start` text, and `● current` is `accent`
  text.
- The rule under a mode heading is `border-unfocused` text.
- A prefix heading names the mode in dim text, `Normal ›`, and the rest,
  `Ctrl+p PANE`, in bold `accent` text.
- The keys of a row are bold `ramp-end` text.
- The label of a key that starts longer keys, such as `PANE`, is bold
  `accent` text. Every other label has the terminal's default colors.

The popup lists keys that the hint bar does not show: the hint bar never shows
the keys of `core:toggle-keybinding-hint-popup`. While the rows do not fit,
the bottom border shows the rows on screen and the row count: ` 1–17 of 140 `.

While the popup is open, the tabline shows the tag `KEYBINDINGS`, and the
`keybinding-hint-popup` keymap has priority over every other mode:

- Up or `k` (`core:scroll-keybinding-hint-popup-up`) and Down or `j`
  (`core:scroll-keybinding-hint-popup-down`) scroll one row. `?` closes the
  popup. PageUp
  (`core:scroll-keybinding-hint-popup-page-up`) and PageDown
  (`core:scroll-keybinding-hint-popup-page-down`) scroll one popup height.
  The mouse wheel scrolls `scroll-lines` rows.
- Escape (`core:close-keybinding-hint-popup`), `<A-/>`, and a click on the
  close button `✕` close the popup.
- Any other key closes the popup, and no pane gets it: `q` closes the popup
  and types nothing in the shell.
- A paste closes the popup, and no pane gets the text.
- A click outside the popup closes it. The same click then acts as it does
  with no popup. A click inside the popup does nothing.
- A key that the popup binds nothing to closes the popup and does nothing
  else: `<A-n>` closes the popup, and the notification center stays closed.
- A client action that `koshi actions run` requests, such as `koshi actions
  run core:toggle-notification-center`, closes the popup, then runs.

The popup stays open when the lock mode changes, when the link to the session
is lost, and when the terminal loses focus. Its sections then follow the new
mode: a `koshi lock --client` under the open popup moves the `Locked` section
first, with `● current` after its heading. The popup does not open, and a resize closes it,
when the terminal is narrower than 13 columns or shorter than 6 rows. On a
narrow terminal, a heading, the `● current` mark, a key or a label that does
not fit its column continues on the next rows: in a 20-column terminal, the key column takes 4
cells, and `Ctrl+p` takes the two rows `Ctrl` and `+p`. The popup belongs to this client only. While it is
open, the session hears only that this client keeps its keys in koshi, so
other clients do not show this client typing in a pane.

## File upload card

A paste into a session that another machine or another user account runs can
upload files. koshi reads the paste as a list of paths when it holds at most
64 KiB and 1 to 256 words, and every word is an absolute path or a `file://`
URL, quoted or escaped as a shell of this machine writes it:
`/home/user/shot\ 1.png '/home/user/My Docs'`. `see /etc/hosts` is text,
because `see` is not a path. If every path names a file or a
folder of this machine, koshi uploads them, then pastes the paths they got on
the session machine. Two more triggers upload the image on the clipboard of
this machine:

- An empty paste while the clipboard of this machine holds an image.
- `<A-v>` (`core:upload-clipboard-image`) in normal and locked mode. With an
  own session on this machine, it posts the warning
  `core:upload-clipboard-image uploads only to a session that another machine
  or another account runs.`.

A drag and drop from the file manager also uploads, in a terminal that
speaks the kitty drag-and-drop protocol (`OSC 72`). koshi accepts drops only
while this client attaches to a session that another machine or another user
account runs. A drop of files of this machine uploads them as a pasted list
of their paths does. A drop of text, or of a URL that is not a `file://` URL,
goes to the pane as a paste: `https://example.com/a.png` pastes that text,
and koshi never fetches the URL. koshi refuses these drops:

- A drop while the keybinding hint popup is open. The drop closes the popup.
- A drop while another local mode owns the keyboard, such as pane placement
  mode.
- A drop of more than 1 MiB of names or text. It posts the warning `Nothing was
  pasted. The drop holds more than 1 MiB of names or text. Drop fewer files.`.
- A drop that the terminal cannot hand over. It posts the warning `Your
  terminal could not hand over the drop: <error>`.

A paste that is not a list of paths goes to the pane at once. A list of paths
that names a missing path goes to the pane as text. If koshi cannot tell
within 2 seconds, it shows the question card. On Linux and macOS, koshi
compares the paste with the clipboard through a clipboard reader: `pbpaste`
on macOS, and `wl-paste` or `xclip` on Linux. With no reader installed, or
with neither `WAYLAND_DISPLAY` nor `DISPLAY` set on Linux, koshi cannot tell,
and a pasted list of paths always shows the question card. A paste into an own
session on this machine always goes to the pane as text.

With `ask-before-upload #true` in `koshi.kdl` ([koshi.md](koshi.md)), koshi
shows the question card at the bottom of the pane area. The top border of each
card shows its title, such as `Upload files`, and the bottom border shows its
keys. A terminal too narrow for one row shows the buttons under the text:

```text
Upload shot.png (2.1 MB) to desk and paste its path there?  [Upload]  [Paste the text]
```

While the question card shows, the `file-upload-question` keymap applies:

- Enter (`core:upload-pasted-files`) and a click on `[Upload]` start the
  upload.
- Escape (`core:paste-pasted-text`) and a click on `[Paste the text]` paste
  the text as it was pasted.

With `ask-before-upload #false`, the default, the upload starts at once, and
the progress card shows:

```text
Uploading shot.png to desk · 45% · 2.1 MB/s · 1s left  [Stop]
```

The time left counts the bytes the session does not hold yet at the rate of
the running attempt. An attempt that starts after the link dropped reads
`resumed after link drop` until its rate is known.

While the progress card shows, the `file-upload-progress` keymap applies.
Escape (`core:stop-file-upload`) and a click on `[Stop]` stop the upload, and
nothing is pasted. While the link to the session is lost, the card reads
`waiting for the link`, and the upload continues when the link comes back.
If the link stays up and no byte from the session arrives for
`remote-link-timeout-ms`, the upload fails. While the session checks the bytes
it already holds, it sends a keepalive frame every third of that time, and the
upload waits. If the session's disk stops answering, the keepalive frames
stop, and the upload fails `remote-link-timeout-ms` after the last one.

When the upload ends, the card closes, and one notification reports the
result:

- `Uploaded shot.png (2.1 MB) to desk as
  `/home/user/.local/state/koshi/uploads/20261127T100000Z-3f9a0c1d/shot.png`.
  koshi pastes the new paths into the pane that the paste went to.
- `Uploaded shot.png, but your view changed, so nothing was pasted: <path>`.
  The pane that the paste went to moved under another client's action.
- `Uploaded 50%off.txt, but a path holds characters a Windows shell expands,
  so nothing was pasted: <path>`. The session runs on Windows, and a new path
  holds `%`, `$` or `` ` ``, which `cmd.exe` or PowerShell expand inside
  double quotes.
- `Stopped uploading shot.png. Nothing was pasted.`
- `Could not upload shot.png to desk: <reason>. Nothing was pasted.`

While a card shows, a key that its keymap binds acts on the card. Every other
key resolves in the base mode, and koshi holds it. The keys, the bindings and
the pastes that you type after the paste go to the session after the pasted
paths, in the order you typed them. A stop, a failure, or an upload whose paths
are not pasted drops them, and the notification counts them: `Stopped uploading
shot.png. Nothing was pasted, and the 4 keys typed after the paste were
dropped.`, or `Nothing was pasted, and the 4 keys typed after the paste were
dropped. Uploaded shot.png, but your view changed. The path is `<path>`.`.
`<C-q>` (`core:quit`) and `<A-/>` are not held. A paste typed during an upload
starts its own upload after the first one ends. Mouse events other than a left
click on a button do nothing while a card shows, and every mouse event does
nothing while koshi reads the paste before the card shows, so your input stays
in the pane that the paste went to.

The card belongs to this client only. While it shows, the session hears only
that this client keeps its keys in koshi.

## Question before Enter

When a pane misses keys or a paste that you typed, koshi says how many:
`12 keys did not reach desk`. The line in the pane can then miss a part, so the
next Enter does not go to the pane. It asks first:

```text
Some keys did not reach desk. This line can miss a part.  [Send Enter]  [Cancel]
```

- `<C-y>` (`core:send-enter`) and a click on `[Send Enter]` send it, then
  the keys and pastes that you typed after it in the same read. koshi asks no
  more.
- Escape (`core:cancel-enter`) and a click on `[Cancel]` drop the Enter. The next
  Enter asks again.
- Every other key drops the Enter, closes the question, and goes to the pane or
  runs its binding. A click outside the card drops the Enter too. `<A-/>` opens
  the key list and leaves the question up.

Enter itself does not answer the question. Ctrl+J and Ctrl+O, a paste that holds
a line break, and a binding that writes a line break to a pane wait as an Enter
does. The card for a paste reads `[Send paste]` in place of `[Send Enter]`. Ctrl+C and Ctrl+U start a new line, so koshi asks no more after one of
them. If the link drops while the question shows, the Enter is dropped.

Example: the link drops while you type `rm -r build/cache`, and it stays down for
a minute. The session shows `rm -r build`. Your next Enter opens the question.
Press Escape, finish the line, then press Enter and `<C-y>`.

[Remote reconnect](koshi.md#remote-reconnect) says which keys reach the session
after a link drops.

## Floating pane actions

`<leader>p f` (`core:new-pane-floating`) opens a shell in a new floating pane.
This client shows the pane above its other floating panes and gives it its
input. Every other client holds the pane minimized, and so does a client that
cannot draw floating panes (`cli.md`, *Floating panes*). The pane takes the
size and the place that `koshi new-pane --floating` gives without `--cols`,
`--rows`, `--x` and `--y`. The shell starts in the working directory of the
pane that has this client's input. With 12 floating panes in the session, the
key is refused with `a session holds at most 12 floating panes`.

`<leader>p i` (`core:toggle-pane-pinned`) pins the focused floating pane for
this client at the cell where it is drawn, as the titlebar's `[ ]` does. When
this client pinned the pane, the key unpins it, as `[⚪]` does. With no
floating pane focused, the key is refused with `no floating pane is focused`.

No default key runs these actions. Bind them in `normal` or `locked`:

- `core:pin-pane` and `core:unpin-pane` pin and unpin the focused floating
  pane for this client.
- `core:minimize-pane` minimizes the focused floating pane for this client.
- `core:minimize-all-floating-panes` minimizes every floating pane this client
  shows. `core:restore-all-floating-panes` shows each floating pane this
  client minimized, in the order the floating panes were created, and
  focuses the last one it shows.

`core:toggle-minimize-all-floating-panes` has a default key only in the tray,
`a`. Bound in `normal` or `locked`, it runs with the tray closed: it minimizes
every floating pane this client shows, or shows every one when this client
shows none. With no floating pane in the session, it does nothing.

`core:close-floating-pane` has no default key. It closes every pane of the
floating pane that holds the focused pane, as the floating pane's `✕` does.
A focused tiled pane is refused with `<pane-id> is not in a floating pane`.

With no floating pane focused, `core:pin-pane`, `core:unpin-pane` and
`core:minimize-pane` are refused with `no floating pane is focused`.

`core:dock-pane`, `core:move-floating-pane` and `core:restore-pane` need a
pane, a tab or a cell. They run only from the command line: `koshi
dock-pane`, `koshi move-pane --x --y`, and `koshi restore-pane --pane`. A key
bound to one of them loads with an unresolvable-arguments warning and sends
nothing when pressed.

`<leader>p <Tab>` (`core:focus-next-floating-pane`) and `<leader>p <S-Tab>`
(`core:focus-previous-floating-pane`) step through every floating pane of the
session, in the order the floating panes were created, and wrap at the ends:

- Each step shows the pane it lands on above this client's other floating
  panes and gives it this client's input. A minimized pane is shown again.
- The panes a step passes stay shown.
- From a tiled or stacked pane, `<Tab>` lands on the first floating pane and
  `<S-Tab>` on the last.
- Both actions repeat (see [Repeating keys](#repeating-keys)). The prefix
  stays open, so each further `<Tab>` or `<S-Tab>` takes one more step.

Example: the floating panes `htop` and then `logs` were created, this client
minimized both, and its input is on the tiled pane `A`. `<C-p> <Tab>` shows
and focuses `htop`. `<Tab>` again shows `logs` on top, and `htop` stays shown.

With no floating pane in the session, both are refused with `the session holds
no floating pane`. A client that cannot draw floating panes refuses both with
`no floating pane can be drawn on this client`: its pane area is smaller than
`5x5`, or its tab shows `Terminal too small — enlarge window` in place of every
pane.

## The pane move chooser

`<leader>p m` opens the chooser when this client draws at least one floating
pane that it did not pin. The tabline shows the tag `MOVE`, and the hint bar
lists the chooser keys. The chooser itself sends no command. The mode that a
key opens sends what that mode sends: floating pane move mode focuses the
pane it selects.

- `t` (`core:begin-tiled-pane-placement`) opens pane placement mode.
- `f` (`core:begin-floating-pane-move`) opens floating pane move mode.
- Enter (`core:confirm-pane-move-choice`) opens floating pane move mode when a
  floating pane is focused, and pane placement mode otherwise. The hint bar
  names the mode Enter opens: `Move Floating Pane` or `Move Tiled Pane`.
- Escape (`core:cancel-pane-move-choice`) returns to the base mode.

The chooser discards every other key. A mouse click acts as it does in the
base mode. `core:begin-tiled-pane-placement` and
`core:begin-floating-pane-move` also work bound in `normal` or `locked`, with
no chooser.

## Floating pane move mode

Floating pane move mode moves one floating pane inside this client's view.
The tabline shows the tag `MOVE FLOAT`. The mode selects the focused floating
pane, or the front-most floating pane when a tiled pane is focused, and
focuses the selected pane. It never selects a pinned or minimized floating
pane.

- Arrow keys move the selected pane one cell. The pane stops at the edge of
  the pane area. Only this client draws the moved pane until you confirm.
- Tab and Shift+Tab select the next or previous floating pane in the order
  the floating panes were created, and focus it. With floating panes `a`, `b`
  and `c` created in that order and `c` selected, Shift+Tab selects
  `b`, then `a`, then `c`. A move you did not confirm is discarded.
- A left-button press on a floating pane's content or grab handle selects
  that pane and focuses it. A drag moves it, and the release sends the move.
  A press on any other place does nothing.
- Enter sends the move. Pane placement mode's setting
  `stay-in-pane-placement-mode-after-placement` also covers this mode: `#true`
  (the default) keeps the mode open for the next move, and `#false` ends it
  once the session runs the move. Until the session answers, the keys and the
  mouse of the mode do nothing, and Escape does not close it. A move the
  session rejects keeps the mode open, and the pane goes back to where the
  session places it. A mouse release that sends a move does the same.
- Escape discards the move and returns to the base mode. During a drag, the
  first Escape ends only the drag.

Each confirmed move sends one `MoveFloatingPane` command. It changes only
this client's view: other clients keep the pane where they put it. If the
selected pane is pinned, minimized or closed while the mode is open, the
unconfirmed move is discarded and nothing is sent.

### Pane placement mode and `koshi move-pane`

- Pane placement mode shows a preview only in the client that opened it.
  Other clients see nothing until Enter or a mouse drop confirms the
  placement. Then every client sees the new layout. In the client that opened
  the mode, each pane stays where the preview drew it. The other clients slide
  to it. If another person changed the layout in between, the panes slide from
  the preview to the new layout.
- `koshi move-pane --direction <direction> [--pane <pane-id>]` swaps a pane
  with its visible neighbor at once. It has no preview and no confirm step,
  and every client showing that tab slides to the new layout. Its action,
  `core:move-pane`, runs only from the command line: a key bound to it loads
  with an unresolvable-arguments warning and sends nothing when pressed.
