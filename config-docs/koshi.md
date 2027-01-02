# `koshi.kdl` — app settings

Main settings for theme, panes, scrollback, layout, mouse, terminal values,
logging, updates, beta features, session closing, who else on this machine may
reach your sessions, whether programs in panes may write your clipboard, and
which program signals make a pane wait for you, and how files move between
machines.
`version` is required. Other settings are optional.

**Where it goes:** directly in the config directory — `~/.config/koshi/koshi.kdl`
on Linux, `~/Library/Application Support/koshi/koshi.kdl` on macOS,
`%APPDATA%\koshi\config\koshi.kdl` on Windows. See [README](README.md#where-the-files-go).

**Bad fields:** startup skips them, keeps their defaults, and logs each one
with its line and column, such as ``line 3, column 5: ignored `pane.gap`:
expected an integer``.
`koshi config check` rejects them. `koshi config migrate` keeps them in the
migrated file. A bad value in `update` rejects the whole app file for that
launch.

Settings use blocks. `theme`, `image-support`, `reduced-motion`,
`stay-in-pane-placement-mode-after-placement`, `allow-beta-features`, `allow-other-users`,
`remote-listen`, `remote-reconnect`, `local-echo`, `remote-link-timeout-ms`,
`max-frames-per-second`, `shared-sessions-dir`, `auto-close-session`,
`open-url-schemes` and `viewer-socket-variables` are top-level.

**Changes apply while koshi runs:** each terminal reads its own `koshi.kdl`,
the theme it names, and `keybinding.kdl` again each time one of them changes,
and each session reads its `koshi.kdl` again in the same way. Every setting
applies at once, except these:

- `image-support`, `max-frames-per-second`, `remote-link-timeout-ms` and
  `logging` apply at the next attach.
- `term`, `colorterm`, `default-shell`, `max-lines` and `max-bytes` apply to
  each pane opened after the change. A running pane keeps the values it
  started with.
- A pane started while `pane-clipboard-writes` did not allow writes runs the
  real clipboard tools until it ends. Its `OSC 52` copies follow the change at
  once.
- The router reads `remote-listen` when it starts, and again before a closed
  port opens by itself. `koshi invite` applies a changed line to a running
  router.

1. If a file is deleted, its built-in defaults apply.
2. If a file cannot be read or does not parse, the settings already running
   stay. A toast names the file, the line and the column, such as
   ``koshi.kdl not applied (/home/user/.config/koshi/koshi.kdl): line 2,
   column 6: No closing '}' for child block``. A koshi that starts on such a
   file runs on the built-in defaults. A config file is a regular file or a
   symbolic link to one. A folder or a named pipe in its place cannot be read.
3. If a folder of the config directory does not exist yet, koshi watches the
   nearest folder above it, and reads the file once it is created.

A toast shows once for each problem. It shows again only after the problem
goes away and comes back. Writes to other files, such as the log and upload
folders, read nothing.

**Whose settings they are:** some belong to the session and are shared by every
terminal looking at it; the rest belong to the terminal you are sitting at,
which reads its own `koshi.kdl`, `themes/<name>.kdl`, and `keybinding.kdl`. Two
terminals showing one session can differ on those. Each section below says
which.

## `theme`

`theme "midnight"` loads `themes/midnight.kdl`. Missing, invalid, omitted, or
`"default"` themes use built-in colors. Each terminal reads this for itself, so
two terminals showing one session can wear different colors. See
[theme.md](theme.md).

| Key | Value / type | Default | Since |
|---|---|---|---|
| `theme` | string — the `themes/<name>.kdl` to use, without the `.kdl` | `"default"` | ≥ 0.1.0 |

## `pane`

The session reads these: panes are the session's, so every terminal looking at
it sees the same sizes.

| Key | Value / type | Default | Since |
|---|---|---|---|
| `min-cols` | integer — smallest width a pane may shrink to | `2` | ≥ 0.1.0 |
| `min-rows` | integer — smallest height a pane may shrink to | `1` | ≥ 0.1.0 |
| `gap` | integer — blank cells between two panes that meet along a horizontal or vertical split; stacked panes stay contiguous | `0` | ≥ 0.4.0 |

## `scrollback`

`max-lines` and `max-bytes` size the history the session keeps, so every
terminal looking at the session gets the same amount. `scroll-on-input` is about
what one terminal's view does, but the session applies it from its own
`koshi.kdl` — so it too is the same for everyone.

| Key | Value / type | Default | Since |
|---|---|---|---|
| `max-lines` | integer — lines of history kept per pane (a negative value means `0`: no scrollback) | `10000` | ≥ 0.1.0 |
| `max-bytes` | integer — bytes the history of one pane may hold in memory. Each line counts its stored bytes plus a fixed cost, so blank lines count too (negative means `0`) | `33554432` (32 MiB) | ≥ 0.1.0 |
| `scroll-on-input` | boolean — when you have scrolled up into history, typing or pasting into the pane snaps the view back to the newest line (`#false` keeps it parked while the input still goes through). Only the primary screen follows; the alternate screen is left to the full-screen program on it | `#true` | ≥ 0.1.0 |

## `layout`

| Key | Value / type | Default | Since |
|---|---|---|---|
| `new-pane-direction` | `"left"` \| `"right"` \| `"up"` \| `"down"` — which side `new-pane` opens on, both the keybinding and `koshi new-pane`. Read by each client for itself, so two terminals viewing one session can differ. The `new-pane-<side>` keybindings and an explicit `--direction` name their own side and ignore this | `"right"` | ≥ 0.1.0 |

## `mouse`

Each terminal reads these for itself.

| Key | Value / type | Default | Since |
|---|---|---|---|
| `border-resize` | boolean — drag a pane border to resize it | `#true` | ≥ 0.1.0 |
| `scroll-lines` | integer — lines per wheel notch | `3` | ≥ 0.1.0 |
| `wheel` | `"scroll-scrollback"` (scroll koshi's history) \| `"ignore"` | `"scroll-scrollback"` | ≥ 0.1.0 |

A drag on the corner of a tiled pane moves each of the two borders that meet
there and have a pane beside them.

A program in a pane that asked for the mouse gets one release for each press
that koshi sent it, and no drag or release without a press. If one of these
comes before your release, koshi sends the release itself, at the cell your
pointer was over at the last press or drag koshi sent. A cell past the edge of
the program's screen goes to the nearest edge cell:

- pane placement mode opens;
- the pane leaves your view;
- your terminal's connection to the session ends: you detach, your terminal
  closes, the link drops, or the session restarts;
- you press the same button again;
- a press of another button reaches the program.

A left press ends a koshi drag that is still held. The highlight is not
copied, the border stays where it is, and a grab-handle drag sends no move.

Example: you drag in `vim`, and a key opens pane placement mode before you let
go. `vim` gets a left release at the cell of your last drag.

A floating pane takes the mouse on every cell it covers, the margin around
the tiled panes too. A wheel notch on any of those cells, the titlebar and the
border included, goes to that floating pane.

On a floating pane's titlebar strip, the top row of its box:

- Drag the grab handle `⣿⣿` to move the pane in your own view. The pane follows
  the pointer and stays inside the pane area. The move is sent when you
  release. A release where you pressed, a release that leaves the pane where
  it started, `Esc` during the drag, pane placement mode opening during the
  drag, or a focus loss that your terminal reports sends no move. `Esc`
  during the drag also drops a key sequence you started. A pane you pinned
  does not move. Until the session has moved the pane you released, a press
  on a grab handle starts no new move.
- `[ ]` pins the pane at its cell, and `[⚪]` unpins it. `–` minimizes the
  pane, and `✕` closes it.

A pane you minimized keeps its program running. `<C-p> <Tab>` steps through
the floating panes, and shows and focuses each pane it lands on
(`keybinding.md`, *Floating pane actions*). `koshi restore-pane --all` shows
every floating pane you minimized.

Drag a floating pane's border to resize it, up to the edge of your pane area
on that side. A drag on a corner moves the two borders that meet there. A pane
you pinned resizes from its right and bottom borders only. A pinned pane that
does not fit at its pinned cell is drawn left of or above that cell, against
the pane area edge. A drag on its right or bottom border changes its size by
the cells you drag. Until the pane fits at its pinned cell, that border stays
at the edge and the opposite edge moves. A press on the titlebar, the grab
handle or the border also focuses the pane and shows it above your other
floating panes; the three buttons do not.

Example: a `40x12` floating pane at column `30` of an `80`-column pane area,
its right border dragged 15 columns right, becomes `50` columns wide.

Example: the bottom-right corner of a `40x12` floating pane, dragged 3 columns
right and 2 rows down, makes it `43x14`. On a pinned pane, a drag on the
top-left corner resizes nothing, and a drag on the bottom-left corner moves
the bottom border only.

Example: a `40`-column pane pinned at column `20` of a `50`-column pane area is
drawn at column `10`. Its right border dragged 3 columns left makes it `37`
columns wide, drawn at column `13`.

### Opening a link, a file or a folder with Ctrl+click

Ctrl+click in the focused pane of a session of another machine to open what is
under the pointer. It opens on the machine of your terminal. koshi reads three
things, in this order:

1. a link that a program prints with `OSC 8`;
2. a plain address that starts with `http://`, `https://` or `file://`;
3. a path of a file or a folder that exists on the machine of the session.

Example: you are on your laptop, and a pane of `desk` shows
`src/main.rs:42: error`. Ctrl+click `src/main.rs`, and `src/main.rs` of `desk`
opens on your laptop, through the [session folder](cli.md#the-session-folder).
The app opens the file at its start, not at line 42. In a session of your own
machine, a Ctrl+click goes to the program in the pane, as every other click does.

**Addresses.** A plain address ends before a blank, a quote, `<`, `>` or any
character that is not plain ASCII. A `.`, `,`, `:`, `;`, `!` or `?` at its end is
not part of it, and neither is a `)` or `]` with no partner inside it. An address
that the terminal wrapped onto the next row is read whole. An address that a
program broke onto two lines itself ends at the end of the first line. An
address opens as one that `koshi open` sends: the same addresses are refused, and
the same ones ask first. An address of a port of `desk`, such as
`http://localhost:5173`, asks before koshi forwards the port. If koshi forwards
that port by itself while the question waits, the question goes and the address
opens.

**Paths.**

- A path may be absolute, start with `~/`, or start at the pane's working
  directory. A line and a column may follow it, such as `src/main.rs:42:7`. On
  a Windows session machine, `C:\src\main.rs:42` works too.
- A path needs a `/`, or a `\` on Windows, or an ending such as `.rs`. So
  `src/` opens a folder, and the word `src` alone does not.
- In a diff, `b/src/main.rs` opens `src/main.rs` of the repository when no
  `b/src/main.rs` exists. `/dev/null` opens nothing.
- A path with blanks opens when quotes stand around it, or a `\` before each
  blank: `"/work/my report.pdf"` or `/work/my\ report.pdf`. Without them, the
  path ends at the blank. Inside quotes every character counts, blanks too. A
  line and a column may follow the closing quote: `"my report.pdf":42:7`.
- Outside quotes on Linux and macOS, a `\` makes the next character a part of
  the name: `my\ notes\!.md` is `my notes!.md`, and `\~/a.md` is in a folder
  named `~`. A file with a `\` in its own path does not open.
- A path in a pane whose shell runs on a third machine over ssh does not open
  when that shell reports its working directory with `OSC 7`. A `file://`
  address there opens only when it holds the name of the session machine, not
  `localhost`. For a shell that reports none, koshi looks for the path on the
  session machine.
- On Windows, koshi reads no path of a network share and no device name, such as
  `NUL`.

**When koshi asks first.** The text comes from a program, and a program can
print anything. `Open` opens, and `Deny` opens nothing.

- The text on your screen does not clearly name what would open:
  `Open run.sh of desk? The text you clicked may name another file. The file is
  /home/user/run.sh`. This happens when a link's text says something else, when
  a link shows another address than its own, when a symbolic link leads to a
  file of another name, when you click a part that has another color than the
  name, such as the line number that `rg` prints, when the text changed as you
  clicked, when a part of the name is or may be off your screen, and when the
  name is a part of a longer text in quotes. A name may go on off your screen
  when it touches a floating pane, an image or an edge of the view. An address
  that a character other than plain ASCII or a blank ends asks too: a click on
  `https://evil.test/аpple`, with a Cyrillic `а`, asks
  `Open https://evil.test/? The text you clicked may name another address.`
- Opening it can run a program. Your terminal reads the real file on your own
  machine just before it opens it, with every link followed. A file can run a
  program when its name ends like a program, a shortcut or a disk image, such
  as `.app`, `.command`, `.desktop`, `.exe`, `.iso`, `.lnk` or `.url`. A file of
  your own machine can also run a program when it has an execute bit. The
  folder of a saved server runs no program, so an execute bit in it does not
  count. The question is `Open run of desk? Opening it can
  run a program. The file is /home/user/run`. When the text on your screen did
  not clearly name the file, this is a second question, after the first one. A
  file that your terminal cannot read does not open.
- A name in the path holds a character that does not show, such as one that
  turns the text around.
- More than 5 things opened in 10 seconds.

**What the click does.**

- When koshi takes the click, the program in the pane gets nothing of it. Else
  the program gets the click. koshi holds the click until the session answers,
  and for 5 seconds at most. A key press, a paste or another click sends it at
  once.
- A path that names no file or folder posts `No file or folder src/gone.rs on
  desk`, while the program in the pane takes no mouse input.
- Hold Ctrl alone. Ctrl+Shift+click, and a click in a pane that is not focused,
  open nothing.
- The click works with any `allow-remote-actions`. A terminal that joined with
  access to one session opens nothing.
- A Windows machine shows no session folder. There a click on a file of `desk`
  posts `This Windows machine shows no folder of desk. For a copy, run `koshi
  download /home/user/report.pdf` in the pane.`. Addresses open.

## `copy`

Each terminal reads this for itself: the copy is made where the selection was
dragged.

| Key | Value / type | Default | Since |
|---|---|---|---|
| `trim-trailing-whitespace` | boolean — drop trailing blanks from copied lines | `#true` | ≥ 0.1.0 |

## `notifications`

Each terminal reads this for itself. It sets the toast that shows each new
notification for a short time. The notification center keeps every
notification whatever these keys say (see the notification center in
`keybinding.md`).

A toast slides in from the side edge of its corner in 1 s, stays in place for
`toast-duration-ms`, then slides out in 1 s. When more notifications wait,
each of the three parts takes 0.5 s. A part that slides and has more than 0.5 s
left then ends in 0.5 s. With `reduced-motion #true`, the toast
appears and goes in one frame, and it stays in place as long.

An answer button that lets something happen, such as `Save`, `Open` or
`Allow once`, takes a click only after its toast or the notification center
has stayed in one place for 0.4 s. An earlier click on it does nothing. A
refusal, such as `Deny`, takes a click at once. Example: a toast with
`Allow once` appears under the pointer as you click a pane. The click does
nothing, and the question stays.

With `attention-bell #true`, a toast about a program that reports `blocked`
([`attention`](#attention)) writes one `BEL` (`0x07`) to this terminal as it
starts to slide in, and the terminal plays its own bell. A second such toast
less than 1 s after the last bell writes no bell. A terminal whose koshi output
goes to a file or a pipe writes no bell. Example: `codex` reports `blocked` in
a pane of a tab you do not view. The toast slides in, and your terminal beeps
once.

With `system-notifications #true`, a program's desktop notification reaches
this terminal app, which shows it as a system notification. The notification
goes to the terminal of the person who last typed in that pane. Example:
`notifications { system-notifications #true }` lets a build that prints
`OSC 777 ; notify ; Build ; done` show a system notification on this terminal.

A value the key does not accept is skipped with a warning, and the key keeps
the value it had.

Example: `toast-position "bottom-left"` and `toast-duration-ms 5000` slide a
toast in from the left edge at the bottom left of the pane area, and keep it
there for 5 s.

| Key | Value / type | Default | Since |
|---|---|---|---|
| `toast` | boolean — show a toast for each new notification | `#true` | ≥ 0.6.0 |
| `attention-bell` | boolean — write one BEL to this terminal when a toast about a blocked program starts to show, at most once a second | `#true` | ≥ 0.7.0 |
| `system-notifications` | boolean — pass a program's desktop notification (OSC 9, OSC 777 `notify`, OSC 99) from a pane you typed in last to this terminal app, which shows it as a system notification | `#false` | ≥ 0.8.0 |
| `toast-position` | `"top-right"`, `"top-left"`, `"bottom-right"` or `"bottom-left"` — the corner of the pane area the toast sits in | `"top-right"` | ≥ 0.6.0 |
| `toast-duration-ms` | integer, `1000` to `60000` — how long a toast stays in place, in milliseconds | `3000` | ≥ 0.6.0 |

## Pane name and folder

The top border of a pane reads its name, two spaces, then its folder. The
collapsed stack header, the tray, a floating pane's strip, the window title of
your terminal, a notification, `koshi list-panes` and `koshi inspect pane`
give the same name and folder.

```text
╭─── claude  ~/code/storefront ────────╮╭─── zsh  ~/code/api ──╮
```

The name is:

1. The title that the program set with `OSC 0`, `OSC 1` or `OSC 2`. Windows
   titles a pane with the path of its program. Koshi leaves that path out:
   `C:\Windows\system32\cmd.exe - ping host` reads `ping host`.
2. Else the file name of the program that the pane was started with, such as
   `zsh`. Koshi does not look at the process that runs in the pane.

If the shell reports the end of a command (`OSC 133 ; D`), the title that was
set before it no longer counts. A shell that reports the start of a command
(`OSC 133 ; C`) and no end ends the title at its next prompt
(`OSC 133 ; A`).

A pane that an older release started with the default shell has no file name,
so it shows its title or only its folder.

The folder is:

1. The folder that the program reports with `OSC 7`. A folder on another host
   reads `host:/path`.
2. Else the folder of the pane's own process, on Linux and macOS. Koshi reads
   it when the pane prints output, at most once a second.

A folder on this machine starts with `~` in place of your home directory. If
the name already holds the folder text, the folder is left out. If the two do
not fit, the folder is left out first, and then the name ends in `…`.

A pane that waits for a person has `●` before its name. The name of the
focused pane is bold.

Box corners are round: `╭ ╮ ╰ ╯`. A client whose console cannot draw them
draws `┌ ┐ └ ┘`: the Linux virtual console (`TERM=linux`), and a Windows
console with a raster font. No setting changes this.

### Pane buttons

If your pointer is on the top border of a tiled pane, the border shows the grab
handle `⠿⠿⠿` and five buttons at its right end:

```text
╭⠿⠿⠿ claude  ~/code/storefront ─ │ ─ ⧉ □ ✕ ╮
```

| Button | Name | Action it runs on that pane |
|---|---|---|
| `│` | Split right | `core:new-pane-right` |
| `─` | Split down | `core:new-pane-down` |
| `⧉` | Float | `core:toggle-pane-floating` |
| `□` | Zoom, or Unzoom on a zoomed pane | `core:toggle-pane-fullscreen` |
| `✕` | Close | `core:close-pane` |

1. Move the pointer to a button. A tooltip names the action and its key in your
   current mode.
2. Press the left button, then release it on the same button. The action runs.
   A release at any other place runs nothing.

The buttons act on the pane that holds them, and it does not need the focus. A
press on a button starts no drag, and the program in the pane gets no mouse
event. A press on the rest of the border drags as before. The buttons show in
locked mode. If the session refuses an action, a notification says why.

The buttons stay left of the number chips of other clients. A pane narrower
than 19 columns shows none, and a zoomed pane narrower than 33 columns shows
none. A floating pane keeps the controls of its own titlebar.

## `attention`

The session applies a new reading of this block as soon as the config file
changes. It sets which signals from a program make its pane wait for a person.

Four signals make a pane wait:

- A bell: the program writes `BEL` (`0x07`) outside an escape sequence.
  Example: `printf '\a'`. A run of bells in one read is one signal.
- A desktop notification: `OSC 9`, `OSC 777 ; notify` or `OSC 99`.
  Example: `printf '\033]9;build done\033\\'`.
- A finished command that ran for 5 seconds or more, as the shell reports it
  with `OSC 133 ; C` at the start and `OSC 133 ; D` at the end.
- A program status report (`OSC 7501`) that moves a record into `blocked`,
  `done` or `error`. Example: `printf '\033]7501;state=blocked:kind=question\033\\'`.
  A report into `idle` or `working` makes no pane wait, and neither does a
  report that repeats the state its record holds.

A signal raises nothing when a client whose terminal has keyboard focus types
into that pane. A pane that waits holds one reason of each kind, and keeps
the time of the first signal. A new signal replaces the reason of its own kind
and keeps the reasons of other kinds. The pane shows its most important
reason, in this order: `blocked`, `error`, desktop notification, finished
command, `done`, bell. Example: a bell, then a `blocked` report, makes the
pane show `blocked` and keep the bell beneath it. Each signal takes the time
koshi read it, also when synchronized output (`CSI ? 2026 h`) held it.

The wait ends at the first of the first three below. The last two remove only
the reason they name, and the wait ends when no reason is left:

1. A client moves its own input onto the pane with a key binding or a mouse
   click, from a pane that still exists.
2. The terminal of a client that types into the pane gets keyboard focus.
3. A client types or pastes into the pane, or clicks in it while the program
   reads the mouse.
4. The program closes an `OSC 99` notification with `p=close`. The
   reason that notification set goes.
5. A program status record leaves the state that set a reason, and that
   reason goes: a report into another state, a `state=clear`, a new shell prompt
   (`OSC 133 ; A`) for a `blocked` record, a terminal reset, or the removal
   of the record a program wrote longest ago when a pane holds 64 records.

`koshi input`, other `koshi` commands and a focus change that a closed pane
causes end no wait. A close-pane key binding is one: its client's input lands
on another pane because the pane it was on closed. A waiting pane keeps
waiting when every client detaches and when the session restarts into a new
build. The session sends each start and end of a wait to every attached
client, one change at most for each read of the program's output.

Every attached client marks a waiting pane in the `border-attention` color of
its theme ([theme.md](theme.md)):

- The pane's border, and `●` before the pane's name. A collapsed stack member
  marks its header row, and the front pane of a floating pane marks the
  floating pane's strip.
- `●` in place of the leading space of the name of each tab that holds a
  waiting pane: ` build ` becomes `● build`, at the same width.
- ` N waiting ` at the right end of the statusline, left of the button
  `[?]`, where `N` counts every waiting pane of the session, floating panes
  included. A row with no room for the text left of `[?]` shows no count.
- The tray tile of a floating pane that holds a waiting pane: its text, and
  its ring while the tile is not selected.

A terminal that sends no focus reports keeps the client's focus `unreported`.
A signal on the pane you type into then makes it wait, but a client whose
focus is `unreported` leaves unmarked the pane its input is on: its border,
its tab, its tray tile and the count stay plain. Every other client marks it,
including a client whose focus is
`unreported` and whose input is on another pane, and the notification still
posts. Your client marks it from your terminal's first focus report on. `koshi inspect client` shows `terminal_focus: unreported` for such a
terminal. In tmux, turn focus reports on with `set -g focus-events on`.

The mark comes before every other border color: a waiting pane that has the
focus or the pointer shows the attention color. `koshi list-panes` names the
reason each pane shows in its `attention` column ([cli.md](cli.md)).

Each reason a pane takes also posts one notification to the session. Every
attached client lists it in its notification center
([`notifications`](#notifications)). A bell posts no notification. The
notification's header reads `<level> · <pane>`, and its text reads
`<place> · <what>`:

- `<pane>` is the pane's [name and folder](#pane-name-and-folder), or
  `pane …a1b2` (the last four hex digits of the pane id) when the pane has
  neither. The header starts with the level, so only koshi's own notifications
  start with `[Koshi]`. A header too wide for its row loses the end of
  `<pane>`.
- `<place>` is the name of the tab that holds the pane, or `floating` for a
  floating pane.
- `<what>` is what the program sent:

| Reason | Level | `<what>` |
|---|---|---|
| desktop notification | info | `<title>: <body>`, or `<body>` when it has no title |
| finished command, exit code `0` or none | info | `finished after <time>` |
| finished command, another exit code | warning | `failed — exit <code> after <time>` |
| `blocked` report | warning | `<app>: blocked (<kind>) — <message>` |
| `done` report | info | `<app>: done — <message>` |
| `error` report | error | `<app>: failed — <message>` |

`<time>` reads `45s`, `2m 14s` or `1h 3m`. A part the program did not send
drops out with its separator. `<app>` is the record's app name, or the app
name of the nearest record above it, then ` / ` and the record's title when it
has one.

Examples:

```text
Warning · pane …a1b2      agents · codex: blocked (question) — Which branch?
Warning · cargo test      build · failed — exit 101 after 2m 14s
Info · pane …09f3         floating · Claude Code: Waiting for input
```

A pane posts each reason at most once between two visits. A visit is one of
the first three ends of a wait above, also on a pane that waits for nobody.
Example: a program that reports `blocked`, `working` and `blocked` again 1000
times while nobody visits the pane posts one notification. A visit, then
`blocked` again, posts a new one.

Example: a program writes `BEL` and `ESC ] 9 ; tests passed ESC \` 500 times
in one write. Each client receives one start of a wait, with the reason
`Notify`, and the pane keeps the bell beneath it.

A key set to `#false` drops new signals of its kind. A pane that already waits
keeps waiting. A value that is not a boolean is skipped with a warning, and the
key keeps the value it had.

Example: `command-finished #false` and `cargo test` running for 12 seconds:
the pane does not wait when the test ends. A bell from the same pane still
makes it wait.

| Key | Value / type | Default | Since |
|---|---|---|---|
| `bell` | boolean — a bell makes the pane wait | `#true` | ≥ 0.7.0 |
| `notify` | boolean — an `OSC 9`, `OSC 777` or `OSC 99` notification makes the pane wait | `#true` | ≥ 0.7.0 |
| `command-finished` | boolean — a command that ran for 5 seconds or more makes the pane wait when it finishes | `#true` | ≥ 0.7.0 |
| `program-blocked` | boolean — a program status record that moves into `blocked` makes the pane wait | `#true` | ≥ 0.7.0 |
| `program-done` | boolean — a program status record that moves into `done` makes the pane wait | `#true` | ≥ 0.7.0 |
| `program-failed` | boolean — a program status record that moves into `error` makes the pane wait | `#true` | ≥ 0.7.0 |

## `file-transfer`

This block sets how files move between this terminal and a session that
another machine or another user account runs. Two halves read it:

- The terminal you are sitting at reads `ask-before-upload`,
  `ask-before-download` and `download-folder` from its own `koshi.kdl`.
- The router of the account that runs the session reads
  `upload-cleanup-days` from the `koshi.kdl` of that account.

An upload lands in the uploads folder of the account that runs the session:
`~/.local/state/koshi/uploads` on Linux,
`~/Library/Application Support/koshi/uploads` on macOS, and
`%LOCALAPPDATA%\koshi\data\uploads` on Windows. Each upload gets its own
folder, such as `uploads/20261127T100000Z-3f9a0c1d/shot.png`.
`koshi download` and `koshi upload` ([cli.md](cli.md#moving-files)) read the
same block.

`download-folder` takes an absolute path. An empty value or a relative path is
ignored with a warning, such as ``ignored `file-transfer.download-folder`:
`Downloads` is not an absolute path``. koshi does not expand `~` and does not
create the folder. If the folder does not exist when a download starts, the
download is refused: `download-folder /media/usb does not exist. Create it or
change download-folder.`.

On macOS and Windows, every file and folder that a download saves carries the
download mark of the OS: the `com.apple.quarantine` attribute on macOS, and the
`Zone.Identifier` stream with `ZoneId=3` on Windows. macOS and Windows then
check an app or a script from the download before it runs. On Linux, each saved
file gets mode `0600` with no execute bit, and each saved folder keeps the mode
it was created with. If the file system of the download folder holds no mark,
such as a FAT32 or exFAT drive on Windows, koshi saves the entry without it.

`upload-cleanup-days` takes an integer from `1` to `36500`, or `#false`.
The router deletes an upload folder when its arrival time is that many days
old. `#false` keeps every upload. Any other value is ignored with the warning
``ignored `file-transfer.upload-cleanup-days`: expected an integer from 1 to
36500, or #false``.

The router reads `upload-cleanup-days` again before each cleanup pass, and a
pass runs at least once a day, so a change needs no restart. A longer value
or `#false` applies before the next deletion. A shorter value applies at the
next pass, within one day. If `koshi.kdl` cannot be read or does not
parse when a pass runs, that pass deletes no finished upload.

| Key | Value / type | Default | Since |
|---|---|---|---|
| `ask-before-upload` | boolean — ask before a drop or a clipboard image uploads to a session that another machine or another account runs ([keybinding.md](keybinding.md#file-upload-card)) | `#false` | ≥ 0.7.0 |
| `ask-before-download` | boolean — ask before a file that a pane offers downloads to this machine | `#true` | ≥ 0.7.0 |
| `download-folder` | string — absolute folder that downloads land in | the OS download folder, and `~/Downloads` where a Linux account names none | ≥ 0.7.0 |
| `upload-cleanup-days` | integer, `1` to `36500`, or `#false` — days an upload stays on the session machine | `30` | ≥ 0.7.0 |

## `remote-server`

The terminal you are sitting at reads a `remote-server "<server>"` block for
each saved server. You may write any number of blocks. Each block names one
saved server by its name, or by any of its addresses when the saved server has
no name.
`allow-remote-actions` says whether a program in a pane of that server may act
on the machine of this terminal. `auto-forward-ports` says whether a port a
program in a pane of that server listens on is forwarded to this machine by
itself. It acts only with `allow-remote-actions #true`. `share-sockets` lists
the environment variables whose local sockets this terminal shares with that
server, such as `SSH_AUTH_SOCK`
([`viewer-socket-variables`](#viewer-socket-variables)). This terminal shares
them only with `allow-remote-actions #true` for that server. The question for a
viewer socket adds a variable to this list when you choose `Always for desk`.
`allow-forward-targets` lists the ports of this machine that a pane of that
server may reach through a forward with no question
([cli.md](cli.md#forwarding-a-port-from-a-pane)). Each target is
`<host>:<port>`, with the host in lowercase and an IPv6 address in brackets,
such as `localhost:3000` or `[::1]:3000`. The question for a forward adds a
target to this list when you choose `Always`. A text that is no such target
ignores the key with a warning.
`auto-forward-ports` forwards two kinds of port:

1. A port that a program under a pane listens on.
2. A port that a pane printed in a loopback address, such as
   `localhost:8080` or `127.0.0.1:8080`, when a program of the account that
   runs the session listens on it. A container or a background service is such
   a program. A printed port that no listener answers is forgotten after 30
   seconds of looking. A session looks for at most 64 printed ports: a new
   port takes the place of the port printed first. The session reads its
   panes for printed ports only while a terminal with `auto-forward-ports` on
   is attached. A port printed before that terminal attached is not looked
   for.

A port of another account is never forwarded. A program in a pane can print any
port, so with this key on it can bring any loopback service of the session's
account to `localhost` on this machine. Each forward shows a notice.

When a port is in use on this machine, the forward listens on the next free
port of the 19 after it. A port below 1024 that this account cannot listen on
moves up by 8000, so port 80 listens on 8080. The notice names both ports:
`localhost:3001 → desk port 3000 (pane …a1b2, node)`. A link to
`localhost:3000` that koshi opens for this server then opens port 3001. The
forward stays on port 3001 when port 3000 becomes free. Two sessions that both
forward port 3000 use 3000 and 3001. A terminal on another machine shows a program's notification only when
`allow-remote-actions #true` for that server and `system-notifications #true`
([`notifications`](#notifications)) are both set. A terminal on the session
machine needs `system-notifications #true` alone. The terminal checks this
itself, and writes a relayed notification only in the shapes that koshi relays:
`OSC 9`, `OSC 777` `notify`, and `OSC 99`. Any other bytes that a server
sends for the terminal, such as `OSC 52`, reach nothing.
`session-folder-idle-minutes` is an integer from `1` to `10080`. It sets the
minutes without an attached terminal before the session folder unmounts. The
default is `10`.
`allow-clipboard-writes #false` refuses each copy that a program in a pane of
that server makes to the clipboard of this machine. The program gets no answer
from `OSC 52`, and a clipboard tool such as `xclip` prints `client-<id> takes no
copies from this machine; allow-clipboard-writes`. The key does not depend on
`allow-remote-actions`. Text that you select and copy yourself still reaches
your clipboard. The terminal checks this itself: a copy counts as yours only
when it answers a copy of a highlight that this terminal sent. A value that is not a boolean is ignored with a warning, and
copies stay allowed.

```kdl
remote-server "desk" {
    allow-remote-actions #true
    allow-clipboard-writes #false
    session-folder-idle-minutes 30
    share-sockets "SSH_AUTH_SOCK"
    allow-forward-targets "localhost:3000"
}
```

A program in a pane sends a desktop notification with `OSC 9`, `OSC 777`
`notify`, or `OSC 99`. Each of the three reaches this terminal from a session
on each system. The terminal that shows the notification is the terminal of
the person who last typed in that pane. A program that calls `notify-send`,
`osascript`, or a toast API does not reach this terminal. That call runs on
the session machine and shows on the session machine. Linux uses the D-Bus
notification service there. macOS runs
`osascript -e 'display notification …'`. Windows shows a toast.

A block with no string argument is ignored with a warning, such as ``ignored
`remote-server`: expected a string``. A second block that names the same server
is ignored with a warning. An unknown key in a block is ignored with a warning.
A change applies at once to each server this terminal connects to next, and to
each connection this terminal already holds. When `allow-remote-actions`
becomes `#false`, or its block goes, this terminal ends every forward that it
carries for the server, also while it reconnects. The open connections of these
forwards close. A notice reads `The forwards of desk ended, because
allow-remote-actions is off.`. A forward that a `koshi forward` command in a
shell of this machine carries stays.

### The question at the first join

A join to a saved server asks one question when the server's block holds no
valid `allow-remote-actions`: `Let desk act on this machine? It can open links
and files, forward its ports, and ask for your clipboard and ssh agent. Change
it later in koshi.kdl.` The question shows as a toast and as a card in the
[notification center](keybinding.md#notification-center). To answer, click
`Allow` or `Deny`, or press `<A-n>` and then `y` or `n`.

| Answer | What koshi writes into the block |
|---|---|
| `Allow` | `allow-remote-actions #true` and `auto-forward-ports #true` |
| `Deny` | `allow-remote-actions #false` |
| no answer | nothing; the next join asks again |

- Koshi adds a missing block or a missing `koshi.kdl`. Every other line of the
  file stays.
- Until an answer is in the file, and after `Deny`, the server may do none of
  these on this machine.
- After `Allow`, a program that reads the clipboard or uses the ssh agent still
  asks. A read of the text that the session itself copied last does not ask. The
  ssh agent does not ask when `share-sockets` lists it, or while
  `koshi forward ssh-agent` runs for the server.
- After `Allow`, a forward that a pane starts still asks when it reaches into
  this machine or lets other machines in
  ([cli.md](cli.md#forwarding-a-port-from-a-pane)).
- After `Allow`, a program can also show a desktop notification when
  `system-notifications #true` is set.
- After `Deny`, a program in a pane can still copy text to your clipboard.
  `allow-clipboard-writes #false` stops that.
- An answer that another terminal or an editor writes into the file removes the
  question.
- If koshi cannot write the file, a warning states the reason, such as
  `allow-remote-actions was not saved: config failed:
  /home/user/.config/koshi/koshi.kdl is not KDL. Add allow-remote-actions by
  hand. koshi asks again at the next join.`.
- A join with a secret that opens one session only does not ask. To allow such
  a server, write the block by hand.
- A join whose standard input is not a terminal does not ask.

| Key | Value / type | Default | Since |
|---|---|---|---|
| `allow-remote-actions` | boolean — let a program in a pane of this server act on this machine | asked at the first join; off until answered | ≥ 0.8.0 |
| `allow-clipboard-writes` | boolean — let a program in a pane of this server copy text to the clipboard of this machine | `#true` | ≥ 0.8.0 |
| `auto-forward-ports` | boolean — forward a port a pane program of this server listens on to this machine | `#false` | ≥ 0.8.0 |
| `share-sockets` | strings — environment variables whose local sockets this terminal shares with the server, such as `SSH_AUTH_SOCK` | none | ≥ 0.8.0 |
| `allow-forward-targets` | strings — ports of this machine, as `<host>:<port>`, that a pane of this server may reach through a forward with no question | none | ≥ 0.8.0 |
| `session-folder-idle-minutes` | integer, `1` to `10080` — minutes without an attached terminal before the session folder unmounts | `10` | ≥ 0.8.0 |

## `open-url-schemes`

Each terminal reads this for itself. It lists the URL schemes that open on
this terminal with no question when a pane of a session on another machine
asks this terminal to open a link ([cli.md](cli.md#opening-files-and-links)).
The scheme is the part of a URL before the first `:`, such as `zoommtg` in
`zoommtg://zoom.us/join?confno=1`.

```kdl
open-url-schemes "zoommtg" "vscode"
```

The terminal checks every target of an open request before it opens any of
them. With `allow-remote-actions #false` for the server
([`remote-server`](#remote-server)), it refuses the request. Otherwise:

1. An `http` or `https` link opens with no question.
2. A link whose scheme this list names opens with no question.
3. These ask first:
   - a link of any other scheme;
   - a file or a folder of the server;
   - a request that names an app;
   - a link that names a loopback port that this terminal does not forward yet;
   - a link whose text can hide where it goes (the table below);
   - a `javascript`, `data` or `vbscript` link, also when this list names its
     scheme;
   - a request that would open more than 5 targets in 10 seconds.
4. These are refused, and nothing in the request opens:
   - a target with no scheme, such as `C:\Windows\System32\cmd.exe`;
   - a `file` link;
   - a link with a space or a control character;
   - a link whose user name or host starts with `-`;
   - an `http` or `https` link with a host or a port that no browser opens.

The question names the pane, the saved server, every target and the app, such
as `pane …a1b2 on desk asks to open desk's file /home/user/run.sh, zoommtg://x
in Terminal`. A path is always a path of the server. For a link that names
loopback ports, the question also names each port to forward, such as `pane
…a1b2 on desk asks to open http://localhost:5173/app and forward localhost port
5173 on this machine`.

| A link that can hide where it goes | Example | The question shows |
|---|---|---|
| it holds a user name | `https://good.test@evil.test/` | `(host evil.test)` |
| its host has letters other than English ones, or an `xn--` part | `https://xn--e1awd7f.com` | `(host xn--e1awd7f.com, a name with letters that are not English)` |
| its host is written with `%` or as an unusual number | `http://2852039166/` | `(host 169.254.169.254)` |
| its host is a link-local address | `http://169.254.169.254/latest` | `(host 169.254.169.254)` |
| its host is this machine in another way than `localhost`, `127.0.0.1` or `[::1]` | `http://0.0.0.0:8080/` | `(host 0.0.0.0)` |
| its host does not follow `//`, or `\` ends it | `https:evil.test` | `(host evil.test)` |
| it holds a character that shows nothing or turns the text around | `https://good.test/` with `U+202E` | `<U+202E>` in its place |

A question shows ` Open` and ` Deny` on its toast and on its card in the
notification center. When the one reason to ask is a scheme that this list does
not name, and every link that asks has that scheme, the question shows `
Always` too. `Always` adds that scheme to `open-url-schemes` in this terminal's
`koshi.kdl`, then opens the request. If the file cannot be written, the request
still opens, and a toast reads `open-url-schemes was not saved: <reason>`. A
question waits until you answer it. It goes when the program that asked ends,
and when this terminal's connection to the session ends. At most 255 questions
wait at once. The next request that asks is refused, and a notification says
so: `pane …a1b2 on desk asks to open zoommtg://join?id=1 … koshi could not ask
you, because 255 questions wait in this terminal`. A question longer than one
notification holds, 4096 bytes, is never cut: the request is refused, and a
notification starts with `koshi could not ask you a question longer than one
notice holds:`. `koshi open` in the pane then says to open fewer targets at
once.

Before an `http` or `https` link opens, each port it names on `localhost`,
`127.0.0.1` or `[::1]` is forwarded from this machine to the same port on
the session machine. A loopback link in the query, such as
`redirect_uri=http%3A%2F%2F127.0.0.1%3A8080%2Fcb` of a sign-in page, is
forwarded too. The request asks first, and the question names each port.
After `Open`, the terminal forwards each port. A port that this terminal
already forwards stays as it is and asks nothing. If a port cannot be forwarded, a toast
gives the reason and the request is refused.

A scheme is one ASCII letter, then letters, digits, `+`, `-` or `.`, two
characters at least. Letter case is ignored. A value that is not a scheme
ignores the key with a warning, such as
``ignored \`open-url-schemes\`: \`zoom mtg\` is not a URL scheme``. `file` ignores
the key with ``ignored \`open-url-schemes\`: \`file\` links never open from a
pane``.

| Key | Value / type | Default | Since |
|---|---|---|---|
| `open-url-schemes` | strings — URL schemes that open on this terminal with no question | none | ≥ 0.8.0 |

## `viewer-socket-variables`

The session reads this. It lists the environment variables that name the viewer
socket of each pane. Example: `SSH_AUTH_SOCK` lets an `ssh-add`, `git` or
`ssh` program in a pane on the session machine use the ssh agent of the person
sitting at that pane. The default is `SSH_AUTH_SOCK`.

```kdl
viewer-socket-variables "SSH_AUTH_SOCK"
```

Each name contains ASCII letters, digits and `_`, and does not start with a
digit. A bad name ignores the key with a warning. A repeated name is kept once.
With no arguments, new panes receive no viewer socket variable.

For each listed variable, the session creates one socket path at
`<runtime directory>/session-<uuid>.<variable>.sock` on Linux and macOS. On
Windows the path is the named pipe `\\.\pipe\koshi-<session id>-<variable>`.
The fixed path stays the same while the session runs, through reconnects and
terminal detaches. On Linux and macOS only the session user can read or write
the socket file. Its mode is `0600`. A connection from another user is
refused.

If the path is too long for the operating system, the session leaves that
variable unset in every new pane. `koshi doctor` shows a warning with the
variable name and the path. On Windows the limit is 256 UTF-16 code units for
the full pipe path. Linux limits a Unix socket path to 107 bytes, and macOS to
103 bytes. Example: a session under a long runtime directory leaves only the
variable with the long path unset.

The session accepts a connection on the fixed path and sends it to the terminal
that receives the pane of the connecting program at that moment:

1. If the pane has no receiving terminal on another machine, the connection
goes to the session machine's own socket. Example: a terminal on the session
machine types in the pane, and the session machine's `ssh-agent` answers.
2. If the receiving terminal is on another machine, the session sends that
terminal a viewer socket question. The question names the pane, the server and
the variable, such as `pane …a1b2 on desk asks to use your ssh agent
(SSH_AUTH_SOCK).`. For another variable it reads `pane …a1b2 on desk asks to
use your local socket (VAR).`. Its buttons are `Allow once`, `Always for desk`
and `Deny`. When the card or toast is too narrow for the full buttons, they
read `Yes`, `Always` and `Deny`, chosen by display width.
3. `Allow once` connects the receiving terminal's own local socket for this
connection only. The next connection asks again.
4. `Always for desk` connects the local socket and adds the variable to this
attachment's shared list. It queues a write that adds the variable to
`share-sockets` in this terminal's `koshi.kdl` for that server; later
connections from this attachment use the local socket with no question. A
failed write posts `share-sockets was not saved: <detail>` and the config file
keeps its old list.
5. `Deny` gives the program the refusal bytes below. A question with no answer
in 30 seconds gets the same refusal. A late accepted answer ends its stream.

The connection goes to the local socket only when the receiving terminal is a
remote terminal whose server is still saved, with `allow-remote-actions #true`
for that server, and is sharing the variable: through `share-sockets`, a running
`koshi forward ssh-agent` for `SSH_AUTH_SOCK`, or an answer to the viewer
socket question. Otherwise the connection goes to the session's own socket.
The viewer sends no key bytes and uses no signing operation itself. Every
protocol byte travels unchanged between the program and the receiving
terminal's own socket.

A listed variable in `share-sockets` of that `remote-server` block skips the
question. Example: `share-sockets "SSH_AUTH_SOCK"` makes every later
connection use this terminal's agent. While `koshi forward ssh-agent` runs on
this terminal for that server, every connection to `SSH_AUTH_SOCK` also uses
this terminal's agent with no question. A connection that uses the running
command alone ends when the command stops. A connection whose variable
`share-sockets` lists stays open. `koshi forward ssh-agent` stays running
until Ctrl+C, `kill`, or the end of the terminal it runs in. The viewer checks the command every 250 ms. The viewer allows
at most 1 MiB of queued bytes across all viewer socket streams of one
attachment.

A program that asks for `SSH_AUTH_SOCK` and gets no agent answer receives the
agent protocol failure message `0x00 0x00 0x00 0x01 0x05`, which is
`SSH_AGENT_FAILURE`. For another variable, the session closes the connection
with no bytes.

| Key | Value / type | Default | Since |
|---|---|---|---|
| `viewer-socket-variables` | strings — environment variables that name the viewer socket of each pane | `SSH_AUTH_SOCK` | ≥ 0.8.0 |

## `pane-clipboard-writes`

A program in a pane can copy text to the clipboard in two ways:

- It writes `OSC 52`, the escape sequence that sets the clipboard of the
  terminal it runs in. Example: `printf '\033]52;c;aGk=\a'` copies `hi`.
- It runs a clipboard tool: `pbcopy`, `xclip`, `xsel` or `wl-copy`.

This block decides whether koshi passes those copies on to a terminal. The
session reads it: the session server takes it from the `koshi.kdl` it read when
the session started, reads it again each time `koshi.kdl` changes, and reads it
again when the session restarts into a new build, such as the one `koshi update`
starts.

A copy goes to the pane's operator. The operator is the terminal whose key,
pasted text, mouse button press or key-binding write last reached the pane. A
wheel turn and a pointer move do not count. A view takeover moves the operator
entry to the terminal that takes the view. The entry stays when its terminal
leaves, so the next copy does not reach another terminal. A closed pane drops
the entry. With no operator, a copy goes to the only terminal attached to the
session. With no operator and several attached terminals, no terminal gets the
copy.

With `allow #false`, an `OSC 52` copy reaches no clipboard, and a clipboard tool
runs as it does outside koshi.

With `allow #true`, the default, an `OSC 52` copy goes to the koshi that runs
in the pane's operator terminal. The copy keeps the clipboards it names: `c` for
the clipboard, `p` for the primary selection, `q` for the secondary selection,
`s` for the selection, and `0` to `7` for the cut buffers. The copy keeps the
decoded bytes unchanged, UTF-8 text or not: `ESC ] 52 ; c ; /w== BEL` copies the
one byte `0xff`. A copy longer than `max-copy-bytes` reaches no terminal. The
koshi in the operator terminal takes a copy of at most 67108864 bytes (64 MiB)
from a session. A longer copy reaches no clipboard on that machine.

The koshi in the operator terminal puts the copy on the clipboard in one of two
ways:

- On a Mac, koshi writes the text to the Mac's clipboard itself, with `pbcopy` or
  `osascript`. It needs no `OSC 52` support and no setting in the terminal app.
  This covers a copy for `c`, and a copy that names no clipboard, such as
  `ESC ] 52 ; ; aGk= BEL`.
- In every other case, koshi writes `OSC 52` to the terminal it runs in, and that
  terminal sets its own clipboard, or refuses to. These are the cases: a machine
  that is not a Mac, a koshi started in an `ssh` login or in a koshi pane, a copy
  that is not UTF-8 text, the clipboards other than `c`, and a write on a Mac that
  fails or takes 5 seconds. A copy that names no clipboard lets the terminal
  choose.

A Mac terminal app that blocks `OSC 52` does not block the first way. With
`allow #true` on the session's machine, a program in a pane, also in a pane on
another machine, replaces the clipboard of the Mac with no question. The program
cannot read the clipboard this way. With `allow #false` in the `koshi.kdl` of the
session's machine, koshi passes no copy of a program in a pane on. With
`allow-clipboard-writes #false` in the [`remote-server`](#remote-server) block of
the Mac's own `koshi.kdl`, the Mac takes no copy of a program on that server.

Text that you select with the mouse in koshi and copy reaches the clipboard in
the same two ways, with `allow #true` and with `allow #false`.

With `allow #true`, an `OSC 52` request to read the clipboard, such as
`ESC ] 52 ; c ; ? BEL`, reads the clipboard of the pane's receiving terminal.
The receiving terminal is the pane's operator, or the only terminal attached
to the session when the pane has no operator. The session applies the same
receiving-terminal rules as [`koshi open`](cli.md#opening-files-and-links). A
request that names a selection other than the clipboard alone, such as `p` or
`pc`, is refused.

The receiving terminal answers without a question when its clipboard holds the
text that the session last copied to it. A read that arrives while koshi writes
a copy to a Mac's clipboard waits for the end of that write. Otherwise it shows an `Allow once` or
`Deny` question for the pane. `Allow once` reads the clipboard again and
answers with its text. `Deny`, no answer within 30 seconds, or a closed
terminal answers a refusal. A read request has 90 seconds in total. The
session writes the text or an empty refusal as an `OSC 52` answer into the
pane. Example: a pane prints `ESC ] 52 ; p ; ? BEL`, and the session answers
`ESC ] 52 ; p ; ESC \` without reading any clipboard.

On Linux and macOS, every pane has the session's viewer tools folder first on
`PATH`: `session-<uuid>.viewer-tools`. The folder holds stand-ins for
`xdg-open`, `x-www-browser` and `www-browser`, and for `open` on macOS. On
Linux it holds an `open` stand-in when the session's `PATH` has no real `open`
([cli.md](cli.md#opening-files-and-links)). With `allow #true`, the folder also
holds a stand-in for each of `pbcopy`, `pbpaste`, `xclip`, `xsel`, `wl-copy`
and `wl-paste`. On Linux it holds `xclip`, `xsel` and `wl-copy` whether or not
their real tool is on `PATH`, and it holds `pbcopy`, `pbpaste` and `wl-paste`
when the session finds them on its own `PATH` when it starts. On macOS it holds
each of the six when the session finds it on its own `PATH` when it starts. A copy
made through a stand-in goes to the pane's operator terminal, on this machine
or on another one. A read made through a stand-in goes to the pane's receiving
terminal as [`koshi paste`](cli.md#reads-made-in-a-pane) describes. The real
tool runs too for a copy, with the same arguments and the same input, when one
exists. If a terminal took the copy, the stand-in exits with code 0 and hides
the real tool's error text. If no terminal took the copy, the real tool's exit
code and its error text pass through. A link that dropped still lets its
terminal take copies until koshi notices the drop, as
[`remote-link-timeout-ms`](#remote-link-timeout-ms) describes, but that
terminal does not get them. Example: when the operator's laptop loses its
network, the laptop's link still takes the copy and the copy reaches no remote
clipboard; the real tool still runs on the session machine, so the local
clipboard changes when that tool succeeds.

Example: `printf hi | xclip -selection clipboard` in a pane that Bob typed in
last puts `hi` on Bob's terminal clipboard, and Alice's clipboard does not
change. The real `xclip` also runs on the session machine.

A terminal on another machine gets every copy as text. Example: `pbcopy` input
that begins with an RTF header, which the real `pbcopy` keeps as rich text,
arrives there as its RTF source.

A read made through a stand-in runs `koshi paste`. A read of a selection other
than the clipboard, such as `xclip -o -selection primary`, is refused. When the
receiving terminal refuses the read, is gone, does not answer in time, or
cannot read its clipboard, the stand-in prints the text of the last copy in the
pane's session instead, when that copy was UTF-8 text to the clipboard and fits
in one reply. The session keeps that text only in memory and drops it on a
restart. For other refusals, the stand-in prints the refusal and exits with
code 1. The real tool does not run.

The real tool runs as it does outside koshi, with the same arguments and
input, for these calls:

- a clear, or a copy or read of another type than plain text, such as
  `wl-copy --clear`, `xclip -target image/png` or `wl-paste --type image/png`;
- a copy longer than `max-copy-bytes`, and a copy that is not UTF-8 text;
- a copy that the session does not take within 5 seconds. A copy goes to
  the session in parts of up to 12582747 bytes as the stand-in reads it, and
  the session has 5 seconds to take each part.

When the session took the whole copy and gives no answer within 5 seconds
more, the stand-in prints that failure and exits with code 1. The real tool
does not run, and the copy may still reach the terminal on the other machine.

The stand-in keeps every byte of input it read until the copy ends, at most
`max-copy-bytes` plus 12582748 bytes. When the real tool runs, it reads those
bytes, then the rest of the input.

On a Linux or macOS session machine, no stand-in sees these copies:

- a program that calls the system clipboard with no clipboard tool;
- a tool started by its full path, such as `/usr/bin/xclip`;
- a tool started through `sudo`, or inside a container;
- a tool in a folder that a shell startup file puts in front of the stand-ins
  on `PATH`;
- a tool installed after the session started, until the session restarts into
  a new build.

Example: on macOS, a login shell, such as `zsh -l`, reads `/etc/zprofile`, and
that file runs `path_helper`. `path_helper` puts the folders that `/etc/paths`
lists, `/usr/bin` among them, in front of the stand-ins, and `pbcopy` then runs
from `/usr/bin`. The shell that koshi starts in a new pane is not a login shell.

On Windows, no stand-in replaces a clipboard tool: `clip.exe`, `Set-Clipboard`
and a program that calls the Windows clipboard copy on the session's machine
only. An `OSC 52` copy or read follows the rule above. A read uses the Windows
clipboard of the receiving terminal.

With `allow #false`, an `OSC 52` read still asks the receiving terminal and
reads its clipboard only after `Allow once`.

| Key | Value / type | Default | Since |
|---|---|---|---|
| `allow` | boolean — pass the clipboard copies that programs in panes make on to your terminal | `#true` | ≥ 0.6.0 |
| `max-copy-bytes` | integer, at least `1` — the longest copy in decoded bytes | `8388608` (8 MiB) | ≥ 0.6.0 |

## `terminal`

The session reads these: it starts the programs in the panes, so it is the one
that decides what they are told.

| Key | Value / type | Default | Since |
|---|---|---|---|
| `term` | string — the `TERM` value child programs see | `"xterm-256color"` | ≥ 0.1.0 |
| `colorterm` | string — the `COLORTERM` value child programs see | `"truecolor"` | ≥ 0.1.0 |
| `default-shell` | string — the shell to launch | your `$SHELL` (`%COMSPEC%` on Windows) | ≥ 0.1.0 |
| `extended-keys` | `"on-request"` or `"always"` — what a pane program receives for a key whose legacy bytes another key also sends | `"on-request"` | ≥ 0.5.0 |

### Variables a pane does not get

A pane does not get the variables that another terminal multiplexer sets for its
own panes: `TMUX`, `TMUX_PANE`, `STY`, `ZELLIJ`, `ZELLIJ_PANE_ID` and
`ZELLIJ_SESSION_NAME`. `TERM_PROGRAM` and `TERM_PROGRAM_VERSION` are removed when
`TERM_PROGRAM` is `tmux`. Example: with koshi started in tmux, a pane has no
`TMUX`. With koshi started in Ghostty, a pane has `TERM_PROGRAM=ghostty`.

### `extended-keys`

`extended-keys` sets what a pane program receives for a key whose legacy
bytes another key also sends. The default is `"on-request"`.

```kdl
terminal {
    extended-keys "always"
}
```

#### Keys that share legacy bytes

With legacy key encoding, some keys send the same bytes as another key.
Shift+Enter and Enter both send `0x0d`, so the program cannot tell them apart.
Six bytes are shared. One key keeps each byte, and every other key that sends
it shares it:

| Byte | The key that keeps it | The keys that share it |
|---|---|---|
| `0x0d` | Enter | Shift+Enter, Ctrl+Enter, Ctrl+m |
| `0x09` | Tab | Ctrl+Tab, Ctrl+i |
| `0x1b` | Escape | Shift+Escape, Ctrl+Escape, Ctrl+[, Ctrl+3 |
| `0x7f` | Backspace | Shift+Backspace, Ctrl+8, Ctrl+? |
| `0x08` | Ctrl+h | Ctrl+Shift+h, Ctrl+Backspace |
| `0x00` | Ctrl+Space | Ctrl+Shift+Space, Ctrl+2, Ctrl+@ |

The Ctrl+Shift form of each Ctrl key in the right-hand column shares the byte
too, except Ctrl+Shift+Tab. A capital letter is the letter with Shift: Ctrl+M
is Ctrl+Shift+m.

Super changes no legacy byte. With Super held, every key in the table shares
its byte, the key that keeps it included: Super+Enter sends `0x0d` like Enter.

Alt puts `ESC` in front of the byte. With Alt held, the key that keeps a byte
keeps `ESC` and that byte: Alt+Enter keeps `ESC 0x0d`. Every other key that
shares the byte, and every key in the table with Super held, shares those two
bytes with Alt held: Alt+Shift+Enter, Alt+Ctrl+m and Alt+Super+Enter all send
`ESC 0x0d`.

The key that keeps a byte sends it under both values: Enter sends `0x0d`, Tab
`0x09`, Escape `0x1b`, Backspace `0x7f`, Ctrl+h `0x08` and Ctrl+Space `0x00`,
and Alt+Enter sends `ESC 0x0d`.

#### The `CSI u` form

The `CSI u` form names the key and the modifiers. Shift+Enter in this form is
`ESC [ 13 ; 2 u`: key 13 is Enter, and modifier 2 is Shift.

A program asks for this form when it writes `ESC [ > <number> u` to its
terminal. Koshi reads that request from the program's output. Each pane keeps
its own request, and the full-screen view of a pane keeps a request separate
from its normal view.

The number is a sum. Each part turns on one kind of detail:

| Number | What the program receives |
|---|---|
| 1 | an escape code for every key that produces no text, except Enter, Tab and Backspace: Escape and Ctrl+a arrive in the `CSI u` form |
| 2 | a report when a key repeats and when it is released |
| 4 | the shifted letter and the base-layout letter as well |
| 8 | an escape code for every key, text keys, Enter, Tab and Backspace included |
| 16 | the text the key produced |

Example: `ESC [ > 11 u` asks for 1, 2 and 8.

#### The two values

| Value | A program that asked | A program that did not ask |
|---|---|---|
| `"on-request"` (default) | the detail it asked for | legacy bytes for every key |
| `"always"` | the detail it asked for, and the `CSI u` form for every key that shares legacy bytes | legacy bytes, except the `CSI u` form for every key that shares legacy bytes |

Under `"on-request"`, a program that asked with `1` alone receives `0x0d` for
Shift+Enter. With `8`, it receives `ESC [ 13 ; 2 u`. Under `"always"`, it
receives `ESC [ 13 ; 2 u` with `1` alone.

`"always"` changes only the keys that share legacy bytes. Every other key sends
the same bytes under both values:

```
Tab           -> 0x09           under both values
Enter         -> 0x0d           under both values
typing "a"    -> a              under both values
Up arrow      -> ESC [ A        under both values
Shift+Tab     -> ESC [ Z        under both values
Ctrl+Right    -> ESC [ 1;5 C    under both values

Alt+Enter     -> ESC 0x0d       under both values

Shift+Enter   -> ESC [ 13;2 u   under "always", 0x0d under "on-request"
Ctrl+i        -> ESC [ 105;5 u  under "always", 0x09 under "on-request"
Alt+Ctrl+m    -> ESC [ 109;7 u  under "always", ESC 0x0d under "on-request"
```

Under `"always"`, a program that does not read the `CSI u` form receives the
keys that share legacy bytes as bytes it does not know. In bash 3.2 and zsh 5.9, typing `ab`,
Shift+Enter, `cd` gives the command line `ab3;2ucd`, and typing `ab`,
Shift+Backspace, `cd` gives `ab27;2ucd`.

#### Your own terminal

Koshi writes `ESC [ > 31 u` to the terminal it runs in, and receives each key
as that terminal reports it. A terminal that reports Shift+Enter as `0x0d`
gives koshi no Shift, so a pane receives Shift+Enter as Enter under both
values.

To check your terminal, run this in the terminal itself, not inside koshi,
then press Shift+Enter once within 2 seconds:

```sh
stty -icanon -icrnl -echo min 0 time 0; printf '\033[>8u'; sleep 2; dd bs=64 count=1 2>/dev/null | cat -v; echo; printf '\033[<u'; stty sane
```

The command prints every byte the terminal sent in those 2 seconds. A terminal
that reports Shift+Enter prints `^[[13;2u` among them, and it can also print a
report for the Shift key alone, such as `^[[57441;2u`. A terminal that does not
report Shift+Enter prints `^M`. The command restores your terminal before it
exits.

### Non-ASCII typing in a pane with no UTF-8 locale

Koshi writes the keys of one read of your terminal to the pane in one write,
in the order you typed them. Typing `é` writes the two bytes `C3 A9`.

Bash, and every other program that uses GNU readline, can read these bytes as
Meta keys. Readline does this when the pane's locale is `C` or `POSIX`, which
is the locale when `LC_ALL`, `LC_CTYPE` and `LANG` are all unset. Servers and
containers often have no locale set. In that locale, readline's `convert-meta`
setting is on: a byte of `0x80` or more that readline reads as the first byte
after its input queue is empty becomes `ESC` and the byte with its top bit
cleared. A byte of `0x80` or more that is already queued behind a typed
character goes into the line as it is.

Example: typing `echo é-ü` one key at a time gives this:

| Key | Bytes | Readline reads | Result |
|---|---|---|---|
| `é` | `C3 A9` | `M-C`, then `M-)` | `M-C` runs `capitalize-word`; `M-)` is unbound, and the `é` is lost |
| `-` | `2D` | `-` | `-` goes into the line |
| `ü` | `C3 BC` | `M-C`, then `M-<` | `M-<` puts the oldest history line on the command line |

When `echo é-ü` arrives in one write, such as from `koshi input`, every byte
after the `e` is queued, and the line reads `echo é-ü`. Typing one key at a
time gives readline the same bytes in every terminal and in tmux.

To type non-ASCII text in such a pane, do one of these:

1. Set a UTF-8 locale for the shell in the pane, such as
   `export LANG=C.UTF-8`. `locale -a` lists the locales the system has.
2. Add these lines to `~/.inputrc`, then start a new shell:

   ```
   set convert-meta off
   set output-meta on
   ```

   `convert-meta off` keeps every byte as text. `output-meta on` shows `é` on
   the command line in place of `\303\251`.

## `logging`

Neither side owns these: every koshi process reads them for its own log file.

Koshi writes its log files in `logs/` below the state directory:

- `koshi-log-<uuid>.log`, one file per session, named by the session's bare
  UUID. It holds the lines of the session server, of each client attached to
  the session, and on Windows of the process that holds the session's panes.
- `koshi-log-router.log`, one file for the router. It holds the lines of the
  router, such as a restart into a new koshi that failed.

A line that takes a log file over `max-log-file-size-in-mb` moves the file to
`<name>.1`, such as `koshi-log-router.log.1`. The move replaces the `.1` file
before it, and the next line starts a new file. Each name holds about two
times the size at most. If two processes with different sizes write one file,
the smaller size moves it. Each process reads the size when it starts.

Each start of a session server deletes the files of old sessions, with logging
on or off. It keeps its own files, the router's files, and the files of the 20
sessions written last. A session's age is the newest modification time of its
`.log` and `.log.1` files.

A failure that ends the router, a session server, or the process that holds a
session's panes is written to that process's log file at `error` level, such
as `the router ends, runtime_error: File exists (os error 17)`.

The router reads this section when it starts, and again each time it restarts.
Disabled logging creates no log file.

| Key | Value / type | Default | Since |
|---|---|---|---|
| `enabled` | boolean — write a log file at all | `#false` | ≥ 0.1.0 |
| `level` | `"info"` \| `"warning"` \| `"error"` — lowest severity written: `info` writes everything, `warning` writes warnings and errors, `error` writes only errors | `"warning"` | ≥ 0.1.0 |
| `format` | `"pretty"` \| `"json"` — `pretty` is human-readable, `json` is one JSON object per line for a machine to parse | `"pretty"` | ≥ 0.1.0 |
| `max-log-file-size-in-mb` | integer, `1` to `1024` — the size of a log file in MiB (1,048,576 bytes) before it moves to `<name>.1` | `4` | ≥ 0.6.0 |

`info` includes normal lifecycle events. `warning` includes recoverable
problems. `error` includes failures that stop Koshi. Each level includes higher
severity. Logs store ids and byte counts, not typed or copied text.

### Crash reports

A crash report is separate from the log file. No setting turns it on or off.

If Koshi panics while you have a session open, it restores your terminal and
then writes `crash-<seconds-since-1970>.txt` in the data directory —
`~/.local/share/koshi` on Linux, `~/Library/Application Support/koshi` on
macOS, `%APPDATA%\koshi\data` on Windows. Attach that file to a bug report.

The file holds the Koshi version, the operating system and processor, the time,
the panic message, the source line that panicked, and the stack. Koshi reads
only those from the panic. It never reads pane content, scrollback, or your
keystrokes into the report.

Example: a panic at 2026-08-08 12:00:00 UTC writes `crash-1786190400.txt`.

## `update`

Self-update settings. Each installed koshi reads these from its own
`koshi.kdl`. `koshi update` installs a newer release the way that koshi was
installed: a Homebrew install runs `brew upgrade`, and a build from source
downloads nothing. A bad value here drops the whole `koshi.kdl`: a koshi that starts
runs on the built-in defaults, and a running koshi keeps the settings it runs
on. The log names every problem of the file in file order, each with its
line and column, joined by `; `. `frobnicate #true` on line 2 and `update {
auto-check "yes" }` on line 5 give ``koshi.kdl not applied (<path>): line 2,
column 1: ignored unknown key `frobnicate`; did you mean `update`?; line 5,
column 10: invalid config key `update.auto-check`: expected a boolean (#true or
#false)``. `koshi config check` names the same problems.

| Key | Value / type | Default | Since |
|---|---|---|---|
| `auto-check` | boolean — check GitHub for a newer koshi in the background while koshi runs, and offer a newer release found at the next start; a build from source checks nothing | `#true` | ≥ 0.1.0 |
| `check-interval-days` | integer — days between checks | `14` | ≥ 0.1.0 |
| `allow-prerelease` | boolean — offer pre-release builds too; a Homebrew install takes stable releases only | `#false` | ≥ 0.1.0 |

An update does not migrate what a pre-release build runs. A pre-release can
carry a session protocol or a resume format in a shape that the next build
cannot read. Example: after an update from 0.7.0-pr.1, every pane and its
program keep running, but each pane comes back in a tab of its own, and a
floating pane becomes a tab. A client of the new build that attaches to a
session that 0.7.0-pr.1 still runs exits with `koshi: The session ended.
unexpectedly`.

## `allow-beta-features`

Some features are finished code that has not been used enough yet to be turned
on for everyone. Those are off unless you say otherwise. Turning this on runs
all of them; there is no per-feature switch.

Every koshi process reads this from your `koshi.kdl` when it starts, so the
interactive session and the `koshi` commands you type all get the same answer.

A beta feature you have not turned on refuses and says so, naming itself and the
line to add:

```text
koshi: `koshi <command>` is a beta feature and did nothing; add a top-level
`allow-beta-features #true` line to koshi.kdl to run it
```

Nothing crashes and nothing is lost; the command exits non-zero having done
nothing.

**0.7.0 marks no feature beta.** Every command in this release runs
whether this setting is on or off. `koshi`, `koshi join` and
`koshi --headless` were beta before 0.2.0 and are on for everyone since. The
setting stays for the features that are marked beta next.

| Key | Value / type | Default | Since |
|---|---|---|---|
| `allow-beta-features` | boolean — run features still marked beta | `#false` | ≥ 0.2.0 |

## `image-support`

Each terminal reads this for itself. On, the terminal probes for Kitty, iTerm2,
or Sixel output and paints decoded images with the selected protocol. Off, the
terminal keeps the text and image placeholders but sends no native image output.

| Key | Value / type | Default | Since |
|---|---|---|---|
| `image-support` | boolean — send native image output to the terminal | `#true` | ≥ 0.4.0 |

## `remote-reconnect`

Each terminal reads this for itself. It applies only to a terminal viewing a
session on another machine, reached with `koshi join --remote`.

A link drops when it breaks, or when no byte arrives over it for
[`remote-link-timeout-ms`](#remote-link-timeout-ms).

On, a link that drops dials that machine again until the machine answers or you
quit. The dials come after 1 second, then 2, 4, 8, 16, 32, and 60 seconds before
every dial after that. While it waits, the
tab strip reads a tag shaped like `RECONNECTING (attempt 4, retry in 8s)`: the
first number is the dial it is about to make, and the second is the seconds left
before that dial. The seconds count down by one each second. While a dial runs,
the tag reads `RECONNECTING (attempt 4, dialing)`. The attempt number rises by
one on every dial.

The next dial starts at once, and the wait after it is 2 seconds again, when:

- you press a key,
- an address of your machine changes, as when it joins another Wi-Fi or a VPN
  starts,
- your machine wakes from sleep.

At most one dial starts each second. A dial that still runs then gives way to
the new one. Example: a laptop sleeps on the train for two hours. You open it at
home, and koshi dials as soon as the laptop is awake.

A change of the network also checks a link that still looks connected. When your
machine lost the address that the link uses, koshi leaves the link and dials at
once. Else koshi asks the session for an answer. It keeps the link when an answer
comes, and it leaves the link when no byte arrives for 2 seconds plus the last
measured round trip. The [forwards](cli.md#forwarding-a-port-from-a-pane), the paste uploads and
the pane downloads of the terminal leave a dead link with it, and continue over
the new one.

Joining again puts back the tab you were on, the focused pane of
each tab, the fullscreened pane of each tab, and the scroll offset of each pane.
It also puts back your floating panes: which ones show, where each one sits,
which ones you pinned or minimized, and which one takes your keys. If that
floating pane closed while the link was down, your keys go to the shown floating
pane you focused most recently, else to the tab's focused pane.
A resize is not sent while the link is down; the link that comes back reports the
size the terminal has then.

What you type reaches the session once and in order, or not at all. koshi keeps
each key, keybinding, paste and click until the session says that it took it.
When the link comes back, koshi sends again what the session did not take, then
what you typed while the link was down:

- If the oldest of them is 30 seconds old or newer, all of them go to the session.
- If the oldest is older than 30 seconds, all of them are dropped. The time counts
  while your machine sleeps.
- If they are more than 1024 keys, keybindings and pastes, or more than one frame
  of pasted text (16 MiB), all of them are dropped.
- If the session no longer holds your terminal's place, all of them are dropped.

The session checks the age too. It refuses a key that is older than 30 seconds
when it arrives, and each key after it, until your terminal knows of the refusal.
Example: you press Enter and close the lid. You open it 10 minutes later, and the
Enter does not run.

koshi names what was dropped: `12 keys and 1 paste did not reach desk`. The next
Enter then asks before it goes to the pane
([Question before Enter](keybinding.md#question-before-enter)).

The quit keybinding (`<leader>q` by default, in normal and locked mode) leaves
at once while the link is down, also while a dial runs. koshi then prints `left
session <session> while reconnecting`, then `the session continues without
you`, then the command that lists the session on that server and the command
that joins it again. It exits with status zero. With the link up, the quit
keybinding sends the quit to the session and leaves without waiting for the
session's answer.

Each dial reads the saved server that the terminal joined through, as `koshi
remote list` shows it at that moment, and tries every address it holds then,
with the secret and the fingerprint it holds then. When a laptop leaves the home
network, a server saved with a home address and a VPN address is joined again
through the VPN address, and the forwards of the terminal come back through it
too. A `koshi remote edit` or a `koshi join
--invite` made while the terminal is attached takes effect at the next dial,
and a message that names the saved server names it as it is saved at that
moment: a server saved as `work` and renamed `lab` reads `lab`.

A server that presents another certificate than the expected one gets nothing
from koshi, and the dialing goes on: another machine can hold that address on the
network you are on. koshi says so once in the notification center: the reason,
then `koshi dials again until you quit`.

An answer no dial can change stops the dialing at once: the server does not
admit the token, the session has ended or your access does not reach it, or the
two builds share no protocol version. A terminal whose session ended while the
link was down says so and exits with code 0. The dialing also stops when no saved
server is at any of those addresses any more, as after `koshi remote forget` or
a `koshi remote edit` that replaces every address, when a newer koshi wrote the
saved servers, and when the saved servers cannot be read. Every identical dial
gets that same answer, so no dial follows it.

When the dialing stops because this koshi is too old for the server, the session
or the saved servers, and the path the terminal was started from holds another
program file, as after `koshi update` or a package manager update, the terminal
continues in the new koshi. It prints `koshi: another koshi build is installed
now; attaching to session <session> again with <path>`, and the new koshi joins
the session in the same terminal, as the same client while the session still
holds that client. The new koshi dials again while the link stays down, 2, 4, 8,
then 8 seconds apart, until the server answers. A server or a session that still
runs an older koshi is dialled again for up to 30 seconds. Ctrl+C stops the
dialing.

When the dialing stops, koshi puts your terminal back the way it found it.
Then it prints the cause it stopped on, then `the session continues without
you`, then the command that lists the session on that server and the command
that joins it again — `koshi join --remote <server> <session>`. `<server>` is
the saved name of the server at that moment, else its first address. It exits with a non-zero status.

A dialing that stops because the server is not saved at those addresses any more
prints that cause, then names `koshi remote list` to find the name the server
is saved under now, and `koshi invite` to save it again:

```text
koshi: the server at laptop.local:7654 is not saved any more: it was forgotten, saved under another address, or replaced by another machine
  The session continues without you.
  Run `koshi remote list` to find the name that server is saved under now, then reattach with `koshi join --remote <server> session-<uuid>`. If it is not saved, run `koshi invite` on that machine, then `koshi join --invite` on this one
```

Saved servers that cannot be read print `the saved servers could not be
read:` and the reason, then the two commands, after `once the saved servers
can be read,`. Saved servers that a newer koshi wrote, while the terminal's own
program file is still the old one, print both format numbers, then the two
commands, after `with the newer koshi,`:

```text
koshi: the saved servers file at /home/user/.local/share/koshi/remote/servers is from a newer koshi: it is in format 4, and this koshi reads format 3. Use the newer koshi.
  The session continues without you.
  With the newer koshi: Run `koshi join --remote laptop.local:7654` to see that server's sessions. If session session-<uuid> is among them, reattach with `koshi join --remote laptop.local:7654 session-<uuid>`
```

Off, a dropped link ends the terminal, printing how to attach again by hand.

A link to a session on this machine ends the terminal either way.

| Key | Value / type | Default | Since |
|---|---|---|---|
| `remote-reconnect` | boolean — dial a session on another machine again when the link drops | `#true` | ≥ 0.3.0 |

## `local-echo`

Each terminal reads this for itself. It applies only to a terminal viewing a
session on another machine, reached with `koshi join --remote`.

With it, the terminal draws the text you type before the session's answer
arrives. It draws characters one cell wide, Backspace, and the Left and Right
arrows. Every other key, a paste, and a mouse action shows with the session's
answer. The session's answer always replaces what the terminal drew.

- `"auto"` draws once a measured round trip to the session is over 30 ms, and
  stops once one is under 20 ms.
- `"always"` draws at every round trip.
- `"never"` draws nothing before the session's answer.

The terminal draws your text only after the program in the pane showed that it
echoes typed text. A shell that prints `OSC 133 ; B` after its prompt shows that
with the prompt. In any other program, the first character you type after
Enter, Tab, Escape, a paste or a click waits for the session's answer, and the
characters after it do not. So does the first character after the terminal
joins, after your keys go to another pane, and after the program itself moves
the cursor or changes the text before it. A password prompt echoes nothing, so
a password after `sudo true` is not drawn.

One case stays: a program that hides typed text with no key from you before it.
Example: a program reads `y` with one key, shows it, and asks for a password at
once. What you type before its question reaches you shows on your screen alone,
for at most one round trip and 50 ms. No other terminal, copy or scrollback
holds it. `"never"` turns that off too.

A drawn character is underlined once it waits 80 ms for the session's answer,
or at once when the round trip is over 80 ms. The underline goes away with the
answer. Text that you type in the middle of a line shows with the session's
answer.

Example: on a link with a 180 ms round trip, `l` typed after `$ ` shows at once,
underlined, and loses the underline when the session's answer arrives.

| Key | Value / type | Default | Since |
|---|---|---|---|
| `local-echo` | `"auto"`, `"always"` or `"never"` — when the terminal draws typed text before a session on another machine answers | `"auto"` | ≥ 0.8.0 |

## `remote-link-timeout-ms`

Each terminal reads this for itself. It applies only to a terminal viewing a
session on another machine, reached with `koshi join --remote`. A terminal
viewing a session on this machine sends no ping and has no time limit.

The terminal sends the session a ping once every third of this time. The same
message also measures the round trip, unless an answer to an earlier one is still
on its way. The session sends the terminal a pong whenever it has sent the terminal nothing
for a third of this time. A link over which no byte reaches the terminal for
this long has dropped: with `remote-reconnect` on, the terminal dials again,
and with it off, the terminal ends. A write from the terminal that puts no
byte on the link for this long ends the terminal's writing on that link.

The terminal gives the serving machine this value when it joins. That machine
closes its connection to the terminal once no byte arrives from the terminal
for this long, or the terminal takes no byte for this long. While the terminal
joins, that machine waits at least 20 seconds for the terminal's first request
to the session. The connection then leaves the `remote connections` count of
`koshi doctor`, and the session removes the terminal and keeps that terminal's
view. The terminal gets the view back when it joins again. That removal never
ends the session, also with `auto-close-session` on.

When you type and no byte comes back for 3 seconds, the terminal asks the session
for an answer. After 5 seconds with no byte, the tab strip reads `no answer for
5s`, and the seconds count up. The tag goes away when a byte arrives. The link
stays until the time above ends, or until a change of the network shows that it
is dead ([`remote-reconnect`](#remote-reconnect)).

A paste keeps the link for as long as its bytes keep moving, also when it takes
longer than this time to send.

Each connection that moves files, for a paste upload, a pane download,
`koshi upload --remote` or `koshi download --remote`, names this value too.
Each side of that connection sends a keepalive frame when it has sent nothing
for a third of this time and it still works: it waits for the other side, or
it finishes a step of its work, such as one block of a file read or hashed, or
one file created, synced or moved. A side that checks or saves held bytes for
longer than this time keeps the connection this way. A side whose work stops,
such as one whose disk stops answering, stops its keepalive frames, and the
other side ends the connection this long after the last one. The move then
fails or tries again, as after a lost link.

Example: with `remote-link-timeout-ms 30000`, the terminal sends a ping every
10 seconds. A laptop that loses its Wi-Fi address shows `RECONNECTING` at once. A
laptop that keeps its address while the network behind it stops shows
`RECONNECTING` at most 30 seconds after the last byte arrived. The serving machine closes the laptop's
connection at most 30 seconds after the last byte from the laptop arrived. A
paste that takes two minutes to send over a slow link keeps the link. A resumed
download whose 20 GB of held bytes take 90 seconds to check keeps its
connection, with a keepalive frame from each side every 10 seconds. A download
whose network drive stops answering mid-check ends 30 seconds after the last
keepalive frame.

The value is in milliseconds, from `1000` to `4294967295`. A value under `1000`
is ignored with the warning `must be at least 1000`. A value under one and a
half times the longest one-way delay of the link can drop a link that works.

| Key | Value / type | Default | Since |
|---|---|---|---|
| `remote-link-timeout-ms` | integer, `1000` to `4294967295` — the milliseconds with no byte from the other side after which a link to a session on another machine has dropped | `30000` | ≥ 0.6.0 |

## `max-frames-per-second`

Each terminal reads this for itself. It is the most frames a second the session
sends this terminal. Two terminals that view one session can set different
values, and each one gets frames at its own rate.

The session sends the terminal a frame at most once per second divided by this
value, rounded up to the next nanosecond. A screen that changes faster than
that reaches the terminal as its newest state at each frame. The frame after
your own key, paste or mouse event goes at once, without that wait. The
pane placement preview and the pane slides that
[`reduced-motion`](#reduced-motion) describes step once per the same interval.

Example: with `max-frames-per-second 60`, `cat` of a large log in a pane sends
the terminal at most 60 frames a second, one at most every 16666667
nanoseconds. A key you type during the flood shows in the next frame, with no
wait.

The value is an integer from `30` to `120`. A value outside that range is
ignored with the warning `must be between 30 and 120`. A change applies at the
next `koshi join`, and when the session moves this terminal to another
session. A link that drops and comes back keeps the value its attach read.

| Key | Value / type | Default | Since |
|---|---|---|---|
| `max-frames-per-second` | integer, `30` to `120` — the most frames a second the session sends this terminal | `60` | ≥ 0.6.0 |

## `reduced-motion`

Controls placement interpolation for this viewer. With `#false`, the pane
placement preview slides to each new destination, a pane that another viewer
places slides to its new place on this screen in 160 ms, and a pane that this
viewer undocks slides from its tiled place to its floating place in 160 ms. A
pane that this viewer places stays where the preview drew it. A cancelled or
refused placement slides the panes back.

A slide moves each edge of a pane, so a border keeps its width and two panes
that touch at both ends touch all the way. While two panes cross, the pane that
the placement moved is on top. Every motion starts fast and slows to its end,
and it is drawn once per [`max-frames-per-second`](#max-frames-per-second)
interval. If the target changes during a motion, the motion goes on from where
it stands.
`#true` shows the selected destination and confirmation state without moving
the preview through intermediate rectangles, and draws another viewer's
accepted placement and an undocked pane at their final places at once. It
also minimizes and restores a floating pane in one frame, opens and closes the
notification center in one frame, and shows and removes a notification toast
in one frame. The toast keeps the time it stays in place.

Example: another viewer swaps panes `A` and `B` in the tab you watch. With
`reduced-motion #false`, `A` and `B` slide past each other. With
`reduced-motion #true`, they change places in one frame.

| Setting | Meaning | Default | Since |
|---|---|---|---|
| `reduced-motion` | boolean — skip placement preview interpolation, the slide after another viewer's accepted placement, the slide after a cancelled or refused placement, the slide of an undocked pane, the slide of a minimized or restored floating pane, the slide of the notification center, and the slide of a notification toast | `#false` | ≥ 0.5.0 |

## `stay-in-pane-placement-mode-after-placement`

Controls what pane placement mode opened with a key, such as `<C-p> m`, does
after the session accepts a placement. Each terminal reads this for itself.

- `#true`: pane placement mode stays on, so you can place the next pane. This
  holds after Enter and after a mouse drop. For example, `<C-p> m`, Right, Enter
  swaps the pane with its right neighbor, and the tab bar still shows
  `PLACE PANE`.
- `#false`: pane placement mode ends once the new layout arrives. The same keys
  swap the panes, and the tab bar shows no mode tag.

A placement the session rejects, such as one built on a layout that changed
before it arrived, leaves that mode on.

The setting does not apply to a drag started on a pane's grab handle outside
pane placement mode. That drag ends with its drop, and the tab bar shows the
mode you were in before the drag, such as `LOCK` or no mode tag, whether the
session accepts or rejects the placement. For example, in normal mode, a drag of
the left pane's grab handle onto the right pane swaps the two panes, and the
keys you type next go to the focused pane.

The setting also covers floating pane move mode (`MOVE FLOAT`). `#true` keeps
the mode on after the session runs a floating pane move sent with Enter or a
mouse release. `#false` ends the mode once the session runs the move. A move
the session rejects leaves the mode on. For example, `<C-p> m`, `f`, Right,
Enter moves the floating pane one cell right, and with `#true` the tab bar
still shows `MOVE FLOAT`.

| Setting | Meaning | Default | Since |
|---|---|---|---|
| `stay-in-pane-placement-mode-after-placement` | boolean — keep pane placement mode opened with a key on after a placement is accepted, and floating pane move mode on after a move is run (≥ 0.6.0) | `#true` | ≥ 0.5.0 |

## `auto-close-session`

A terminal leaving a session normally leaves the session running with nothing
attached to it, so `koshi join` can rejoin it later. Turning this on ends the
session once the last terminal leaves.

Koshi counts the terminals after the one that left is gone. If any are still
attached, the session keeps running; only an empty session is ended.

Ending it asks every program in the session to stop, waits up to three seconds,
then kills whatever has not exited. A shell writes its history and an editor
writes its swap file in that window. On Windows a program cannot be asked to
stop, so there is no window and everything is killed at once.
`koshi kill-session` skips the wait.

The session reads this, not each terminal: the session server takes the answer
from the `koshi.kdl` it read when the session started, so a terminal that
attaches later cannot change it from its own file.

Every way of leaving counts: the quit keybinding (`<leader>q` by default),
`koshi detach`, closing the terminal, and moving the terminal to another
session with `koshi join <session>` from inside a pane. A terminal that moves
away has left, so a session it leaves empty ends. On Linux and macOS, a
`SIGHUP`, `SIGTERM`, `SIGINT` or `SIGQUIT`, such as one that `kill` sends, is a
leaving too, unless koshi ignores that signal, as `nohup` makes it ignore
`SIGHUP`. koshi restores the terminal, then ends by that signal. On Windows, a
Ctrl+C or Ctrl+Break signal is a leaving too, and koshi exits with
`0xC000013A` after it restores the terminal. Closing the terminal is a leaving
either way. On Linux and macOS, koshi ignores `SIGTSTP`, `SIGTTIN` and
`SIGTTOU` while it holds the terminal: a `kill -TSTP` does not stop it, and is
not a leaving.

A terminal on another machine whose link drops has not left, so the session
keeps running, also when that terminal was the last one. That terminal can
join again. A terminal that ends with no word to the session, such as one
killed with `kill -9`, counts as a dropped link when it is on another machine,
and as a leaving when it is on this machine. If koshi cannot set up a terminal
after the session accepts it, such as a terminal that cannot enter raw mode,
that terminal has not left, so the session keeps running.

A restart into a new build, such as the one `koshi update` starts, is not a
leaving. Each attached terminal reconnects by itself. Keys and pastes typed
while it reconnects go to the restarted session under the rules of
[`remote-reconnect`](#remote-reconnect). If the pane that takes your input
after the restart is not the pane your screen showed, the keys and pastes typed
before your screen shows the restarted session are dropped, and koshi shows
`Keys not sent: your view changed as you typed. Type them again.`. A keybinding
typed in that time does not run. The quit keybinding leaves at once. A terminal
that does not come back is dropped, for example a terminal that runs koshi
0.4.0, which cannot attach to a newer session. A terminal on this machine that
ends while it joins the restarted session, before it has sent anything there,
has not left either. The session keeps running even when no terminal is left;
rejoin it with `koshi join <session>`.

Quit leaves the session; it never ends one on its own. With this setting off,
`<leader>q` detaches your terminal and the session keeps running. With it on,
`<leader>q` ends the session only when no other terminal is attached. To end a
session whatever this setting says, run `koshi kill-session`.

| Key | Value / type | Default | Since |
|---|---|---|---|
| `auto-close-session` | boolean — end the session when its last terminal leaves | `#false` | ≥ 0.2.0 |

## `allow-other-users`

Your sessions are yours alone unless you say otherwise: no other user of this
machine can see them or reach them. Turning this on lets every other user
logged in to the same machine list your sessions, attach to them, and kill
them.

This works on macOS and Linux only. On Windows koshi reads the key without an
error and does nothing with it: only you reach your sessions, and your `koshi`
lists no session of another user.

Both files have to say so. Your `koshi.kdl` is what opens your sessions to
other users; their own `koshi.kdl` is what makes their `koshi` look for
sessions that are not theirs. A user who leaves it off sees only their own
sessions, whatever your file says.

Turn it on for a machine several people share on purpose — a build box, a lab
machine, a pair-programming host. Leave it off on a laptop.

The programs inside a session keep running as the user who started the session,
whoever attaches. Attaching never hands anyone your account; it hands them a
view of, and typing into, panes that still run as you.

The session reads this, and so does every `koshi` command you type. The session
reads `koshi.kdl` again for every connection and every request another user
makes, so turning it off shuts those users out without a restart: a new
connection is refused, and a terminal already attached is dropped the next time
it types. Each command reads the file again as it runs, so a listing shows what
your file says at that moment. Turning it on reaches the sessions you start
after the change. A running session keeps the socket it already has until it
restarts. `koshi restart-servers` restarts every session, and so does `koshi
update` on a build from source; `koshi update` on a release install restarts
every session that does not run the installed version. A restarted session
reads this key again and binds where your file says at that moment.

A session started with `koshi --headless --allow-other-users` keeps other users
for its whole life. That session never reads this key.

While this is on, your `koshi` lists the other users' sessions with limits:

- A session socket counts only when it is a socket, owned by the user who owns
  the folder holding it. A plain file or a link with a session's name is
  skipped.
- Every entry of the shared directory is read, up to 65,536 entries in all,
  counting the entries of each user's folder that is opened. An entry whose
  name is not a user id, such as `notes`, and a file in a user's folder whose
  name is not `session-<uuid>.sock`, are skipped without being opened.
- At most 256 user folders are opened. A shared directory that holds
  one entry or one user folder past either limit is not read further. A
  listing shows the sessions read before the limit, names the directory on
  standard error and exits with code 4, for example `koshi: some sessions were
  not asked: /tmp/koshi could not be read: it holds more than 256 user
  folders`. A lookup by name is refused and names it the same way, and koshi
  attaches to none of those sessions by name until the whole directory can be
  read.
- At most 256 sessions of one user are listed. Each one
  past that is not asked: standard error names how many, and a listing counts
  them among the sessions that did not answer.
- A lookup by session id reads only that session's own path in each user's
  folder, within the same limits. A lookup by `<user id>/<session id>`, such
  as `1001/session-3f2a…`, reads that path only in the folders that user owns,
  and reads no file of yours.
- A session id that two sockets advertise is reached through neither by its id
  alone. `koshi join <id>` is refused with `Session <id> is advertised 2 times
  in the shared directory, by user ids 1001, 1002. koshi reaches none of them.
  Name the owner to reach one, such as 1001/<id>`, and a listing counts that
  session among the sessions that did not answer. The example names the lowest
  user id whose folders advertise the id once. When the folders of every owner
  advertise it more than once, the sentence ends at `none of them`.
- A socket that another user names after one of your session ids is never
  taken for that session, also while that session restarts.
- `koshi list-sessions` and `koshi server-version` ask up to 16 sessions at
  the same time. `koshi list-sessions` stops waiting 5 seconds after it starts, and
  `koshi server-version` 5 seconds after it checked the router. A session that
  has not answered by then is named on standard error and left out of the
  listing.
- A user's folder that its owner closed to you, such as one at mode `0700`,
  advertises nothing. Its sessions are not listed and not counted.
- A read of the shared directory that fails another way, such as with
  `Input/output error`, is named on standard error, and a listing exits with
  code 4. A lookup is refused and names the path, for example ``cannot tell
  whether `quiet-lake` is unique (/tmp/koshi/1002 could not be read:
  Input/output error (os error 5))``.
- The router asks at most 16 of the other users' sessions at once, and a lookup
  by session id asks only that session. A session past that limit is not asked.
  A lookup by its id is refused with `session <id> is running but did not
  answer: 16 sessions other local users started are already being asked. Run
  the command again.`. A lookup by name counts it among the running sessions
  that did not answer.
- A lookup by name that matches one session another user started, while any
  other session did not answer, is refused with ``cannot tell whether
  `quiet-lake` is unique (1 running session did not answer)``. A session of
  yours with that name is used even then.

| Key | Value / type | Default | Since |
|---|---|---|---|
| `allow-other-users` | boolean — let other users of this machine reach your sessions; macOS and Linux only, no effect on Windows | `#false` | ≥ 0.3.0 |

## `shared-sessions-dir`

Where the session sockets other users reach are kept. Set it to a directory
every user who shares the machine can enter, such as `/var/run/koshi`. Leave it
out and koshi uses `/tmp/koshi`. On Windows koshi reads the key without an
error and does nothing with it.

Every user who shares the machine has to name the same directory. A user whose
file names a different one looks in that one and finds nobody.

This only says where the sockets go. Nobody else reaches them until
`allow-other-users` is on.

| Key | Value / type | Default | Since |
|---|---|---|---|
| `shared-sessions-dir` | string — directory the shared session sockets live in; no effect on Windows | `/tmp/koshi` | ≥ 0.3.0 |

## `remote-listen`

`remote-listen "0.0.0.0:7654"` names the address the remote listener binds, and
does nothing else: writing this line opens no port and makes this machine
reachable by nobody. The port opens the first time you run `koshi invite`, and on
every start after that. When the file has no such line and no port is open, that
command asks before it opens a port. The router then adds the line at the end of
the file, after a blank line, as [The remote port](cli.md#the-remote-port) shows. It
never changes a line that is there.
The value is an IP address and a port: IPv4 such as `192.0.2.20:7654`, or
IPv6 in brackets such as `[::1]:7654`. A host name, such as
`laptop.local:7654`, is ignored with a warning, and nothing binds. `koshi
invite` then opens and moves nothing, and names that line until you fix or delete
it. `0.0.0.0`
and `[::]` accept connections on every IPv4 or IPv6 address of this machine.
`koshi invite` puts each of those addresses in its code. A loopback address, such
as `127.0.0.1:7654`, gives no code: no other machine can connect to it.

The router reads this line when it starts. To apply a line you add or change
while the router runs, run `koshi invite`: the port opens on the new address
or moves to it, with no restart, and connections that are open stay open. If you
remove the line, the port closes after `koshi restart-servers`, which restarts
every session and the router with their panes kept. Until then the port stays
open while this machine has its address, and `koshi invite` does not write the line
back.

When the line names one address, the port follows it. The port opens when this
machine gets the address, such as when Tailscale starts, and closes when the
address goes away. Before the port opens by itself, the router reads the file
again, and opens the port only when the line still names the address. A port
that is closed when you remove the line stays closed.

The router keeps running while the port is open or waits for its address, with
no session running too. `koshi doctor` compares the
address of the router with the line, and names the step when the two differ.

If the router ends while a session runs, a session starts it again within
seconds, and the port opens again. The terminals of other machines come back by
themselves. After the router ended 3 times in 5 minutes, no session starts it
again: each session shows a notification, and the next `koshi list-sessions`
starts the router. A router that ends while no session runs starts at the next
koshi command. Koshi does not start with the machine until you run
`koshi autostart on` ([cli.md](cli.md#starting-koshi-with-the-machine)).

The router reads the `koshi.kdl` of the environment that started it, and only
that file gives the address of the port. When the `koshi` command you run reads
another `koshi.kdl`, the `remote-listen` line of that file does nothing, and
`koshi invite` names both files.

`allow-other-users` is a separate switch, about other users logged in to this
same machine. Neither key turns the other on.

| Key | Value / type | Default | Since |
|---|---|---|---|
| `remote-listen` | string — IP address and port the remote TLS listener binds, such as `0.0.0.0:7654` | unset — nothing binds | ≥ 0.3.0 |

## Full example

This shows every app setting. Fixed values match defaults. `default-shell`,
`remote-listen`, `shared-sessions-dir`, `download-folder` and `remote-server`
are commented out — they have no fixed default. `default-shell` comes from `$SHELL` or
`%COMSPEC%`, `remote-listen` is unset, the shared sessions directory is
`/tmp/koshi`, and downloads land in the OS download folder.

```kdl
// koshi.kdl — the complete default configuration.
version 3

theme "default"
allow-beta-features #false
allow-other-users #false
// remote-listen "0.0.0.0:7654"  // sets the address; opens no port on its own
// shared-sessions-dir "/var/run/koshi"  // optional override
auto-close-session #false
image-support #true
reduced-motion #false
stay-in-pane-placement-mode-after-placement #true
remote-reconnect #true
local-echo "auto"
remote-link-timeout-ms 30000
max-frames-per-second 60

pane {
    min-cols 2
    min-rows 1
    gap 0
}

scrollback {
    max-lines 10000
    max-bytes 33554432       // 32 MiB
    scroll-on-input #true
}

layout {
    new-pane-direction "right"
}

mouse {
    border-resize #true
    scroll-lines 3
    wheel "scroll-scrollback"
}

copy {
    trim-trailing-whitespace #true
}

notifications {
    toast #true
    attention-bell #true
    system-notifications #false
    toast-position "top-right"
    toast-duration-ms 3000
}

attention {
    bell #true
    notify #true
    command-finished #true
    program-blocked #true
    program-done #true
    program-failed #true
}

pane-clipboard-writes {
    allow #true
    max-copy-bytes 8388608   // 8 MiB
}

file-transfer {
    ask-before-upload #false
    ask-before-download #true
    // download-folder "/home/user/Downloads"  // optional override
    upload-cleanup-days 30
}

// remote-server "desk" {
//     allow-remote-actions #false
//     allow-clipboard-writes #false
//     share-sockets "SSH_AUTH_SOCK"
// }

viewer-socket-variables "SSH_AUTH_SOCK"

// open-url-schemes "zoommtg"

terminal {
    term "xterm-256color"
    colorterm "truecolor"
    extended-keys "on-request"
    // default-shell "/bin/zsh"  // optional override
}

logging {
    enabled #false
    level "warning"
    format "pretty"
    max-log-file-size-in-mb 4
}

update {
    auto-check #true
    check-interval-days 14
    allow-prerelease #false
}
```
