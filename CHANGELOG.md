# Changelog

Notable user-facing changes are recorded here.

## v0.8.0

- `koshi invite` prints one code that lets one device in. The code works once, for 10 minutes, and `koshi invite --cancel` cancels the codes that no device has used. The device keeps access for 24 hours, or for as long as `--expires` says, and `koshi invite --revoke` ends it at once.
- `koshi join --invite` takes that code on the other machine, saves the server under its host name, and opens its sessions. Nobody copies an address, a certificate fingerprint or a secret.
- **`koshi join` replaces `koshi attach`.** It takes the same session and the same `--remote`.
- **`koshi invite` replaces `koshi share`.** `koshi invite --list` and `koshi invite --revoke` replace `koshi share list` and `koshi share revoke`. `koshi share grant`, `koshi share open`, `koshi remote new`, `koshi remote set-secret`, `KOSHI_REMOTE_SECRET`, `--certificate-fingerprint` and `--save-as` are gone. Access that you gave before stays, and saved servers keep working.
- `koshi invite --tailscale` lets one device of your tailnet in with no code, and `koshi join --remote <device>` on that device takes it.
- **Session folder:** the files of a saved server show at `~/koshi/<server>` on Linux and macOS, and every app opens and saves them there. Ctrl+click on a path in a pane, or `koshi folder <server>`, mounts it. Files that you read before open while the server is away, and saves wait on your machine until it is back. When both sides changed a file, a card asks and no version is lost. Linux needs the `fuse3` package. [config-docs/cli.md](config-docs/cli.md#the-session-folder) states the limits, such as file locks.
- **Port forwards:** `koshi forward -L` and `-R` carry ports, Unix sockets and named pipes between your machine and a server, from a shell or from a pane. Open connections outlive a dropped link and an update. With `auto-forward-ports #true`, each port that a program in a pane listens on is forwarded to your machine by itself.
- **`koshi open`** in a pane opens links and files on the machine you sit at, and `xdg-open` and `open` in a pane do the same for links. A harmful link is refused, and one that can hide where it goes asks first.
- **`koshi paste`**, `OSC 52` and the clipboard tools `pbpaste`, `wl-paste`, `xclip` and `xsel` in a pane read your clipboard after you choose `Allow once`. Copies that a program makes reach it with `pane-clipboard-writes`, and `allow-clipboard-writes #false` refuses them for one server.
- `git`, `ssh` and `ssh-add` in a pane can use the ssh agent of the machine you sit at. The first use asks, and `koshi forward ssh-agent` shares it while the command runs.
- The first join to a server asks whether it may act on your machine. Nothing above that acts on it works before you allow it.
- Desktop notifications of a program in a pane reach the terminal app you sit at, with `system-notifications #true`.
- `--remote <server>` works with every listing, `inspect`, `detach`, `kill-session`, `server-version` and the pane, tab and input commands, in one request.
- A saved server holds up to 16 addresses, such as a home address and a VPN address. Each connection tries them until one answers, and an attached terminal reconnects through whichever address works.
- A dropped link dials until you quit, and at once when your network comes back. What you typed in the meantime is sent once, in order, when it is 30 seconds old or less.
- The tab bar names the machine of a remote session, and a card warns before your access ends.
- Commands from a shell reach a session that no terminal shows: `new-tab`, `new-pane` and `run` work there.
- The router starts again by itself after a crash, and the sessions stay reachable. A router that restarts into a new koshi on a busy machine no longer ends.
- Messages name the cause and the machine: a session that ended, a server that runs an older koshi, a port in use on the other end, and a missing `fuse3`. `koshi doctor` checks for `fuse3` on Linux.
- On Windows, Ctrl+C ends a program in a pane of a session that runs in the background.
- Panes no longer get the `TMUX`, `STY` or `ZELLIJ` variables of the multiplexer that koshi was started in.
- A download goes to `~/Downloads` when a Linux account names no download folder, and koshi makes that folder when it is missing.
- Typed text shows at once on a slow link to another machine, before the session answers. It is underlined while it waits, and a password typed at a prompt that hides it is not drawn. `local-echo` in `koshi.kdl` turns it off or keeps it always on.
- A terminal attached to another machine continues in the new koshi after an update, as the same client, when the old one can no longer connect.
- **When you update from v0.7.0:** update the machine that runs your sessions first, then the machine you sit at. A v0.7.0 terminal that is attached to another machine ends when its connection drops, and its session keeps running. Run the `koshi attach` command that it prints to open the session again.

## v0.7.0

- Floating panes hold split layouts: pane commands work inside a floating pane, a whole floating pane docks into a tab, and one pane undocks out of it. A floating pane sizes to the clients that show it.
- Each attached terminal lays out a tab at its own size, and a resize keeps its share on every terminal.
- Shared sessions show who is there: each terminal gets its own number, color, and label named by its grant and host. Chips on pane borders show where the others type, three then `+N`, with the name on hover. The session announces who joins and leaves.
- A key typed against a screen that another terminal just changed is dropped instead of landing in a pane it was not aimed at.
- Panes wait for a person: a bell, a desktop notification (`OSC 9`, `OSC 777`, `OSC 99`), a command that ran for 5 seconds or more, or a program status report marks the pane on every terminal. The border, the `●` before the tab name, the statusline's `N waiting`, and the floating pane tray show it. The `attention` block of `koshi.kdl` picks the signals, and the theme key `border-attention` sets the color.
- Programs report their status on their pane with `OSC 7501`. A `blocked`, `done`, or `error` report posts one notification in the program's own words, and `koshi list-panes` shows why each pane waits.
- A waiting pane's toast shows only on terminals that cannot see the pane, a click on a notification's arrow goes to its pane, and `attention-bell` rings your terminal once when a blocked program's toast shows.
- `Alt+/` or the statusline's `[?]` button opens a popup that lists every key binding, the current mode's keys first, in the theme's colors.
- Move files between your machine and a session: paste or drop files to upload them, Save or Decline a download in the notification center, and run `koshi download` or `koshi upload`. The `file-transfer` block of `koshi.kdl` sets when koshi asks first and where files land.
- Config files reload live: `koshi.kdl`, the theme, and `keybinding.kdl` apply as soon as they change. A file with an error keeps the running settings, and a toast names the line and column.
- Hover follows the pane under a resting pointer.
- Remote sessions: refusals say what to do, a dead link ends within one `remote-link-timeout-ms`, attach saves a round trip, and the key exchange is `X25519MLKEM768` only.
- `koshi doctor` reports the uploads folder, names terminals that report no focus, and counts the sessions that did not answer.
- Sessions of v0.6.0 restart into this build and keep their panes. Version and no-room refusals name what to fix.
- Short-line output scrolls up to 7× faster, and frames build and encode without scanning every cell.
- `REP` repeats the last character as xterm does, and an emoji no longer shifts the rest of its row.
- The install scripts show progress, ask before they act, and check the archive against `checksums.txt`. On macOS, `install.sh` installs through Homebrew.

## v0.6.0

- Floating panes: a pane can float above its tab, fit each attached client, move and pin by keyboard or chooser, focus, minimize and restore, resize by mouse, and dock back into a tab. The floating pane tray lists and minimizes floats, and the tray and notification buttons are always shown. One key floats or docks a pane.
- Notification center: a toast and a bell button show session notifications.
- Every key action runs from the CLI: `koshi actions run <ACTION>` runs any action a key can be bound to, and `koshi actions list` names the command for each action.
- A relaunched viewer keeps its client and its place in the session.
- The session keeps sending data to every attached client even when one client reads slowly, so a slow reader no longer stalls the session.
- Each config file is read and parsed once per command, so startup and repeated commands are faster.

Performance (v0.5.0 → v0.6.0, measured on a Linux VM):

| Area | v0.5.0 | v0.6.0 | Change |
|------|--------|------------|--------|
| Warm start to a prompt | 506 ms | 81 ms | 6.2× faster |
| Output through a pane, plain | 1529 ms | 280 ms | 5.5× faster |
| Output through a pane, fullscreen | 1217 ms | 227 ms | 5.4× faster |
| Output through a pane, colour | 774–973 ms | 393–459 ms | 2.0–2.1× faster |
| Output through a pane, Unicode/CJK | 1644 ms | 1265 ms | 1.3× faster |
| Parser speed, ASCII and colour | 10.5–22.5 MB/s | 51–254 MB/s | 2.7–18× faster |
| Parser speed, Unicode | 9.8 MB/s | 11.5–16.4 MB/s | 1.2–1.7× faster |
| Scrollback memory, 200,000 lines | 780.8 MiB | 78.5 MiB | 10× less |
| Session memory under load | 88–93 MiB | 16–26 MiB | 3.4× less |
| Idle CPU | 0% | 0% | same |
| Remote attach (direct link) | 575 ms | 235 ms | 2.4× faster |
| Remote flood, time / bytes | 754 ms / 47 KiB | 254 ms / 8 KiB | 3× faster, 6× fewer bytes |
| Remote CLI command, 100 ms RTT | n/v | 1272 ms | — |
| Slow-client stall after flood | stalls, 5 of 5 runs | stays responsive | fixed |

## v0.5.0

- Pane placement mode moves tiled or stacked panes by keyboard or mouse. It previews the affected panes and supports swaps and insertions within or across tabs.
- The kitty keyboard protocol preserves complete key events from the outer terminal through the session to pane programs. `extended-keys` controls whether panes receive enhanced key sequences on request or always.
- Terminal programs can set horizontal margins and origin mode.
- Clients that meet the session protocol reconnect to their sessions after an update.
- `koshi update` verifies the release checksum before it installs an archive.
- Updates migrate saved sessions, config files, remote access records, saved servers, certificates, and runtime files while preserving panes, programs, and scrollback.
- Config schema 1 migrates to schema 2. Remote stores migrate from format 1 to format 2.

## v0.4.0

- Programs in a pane can draw images. Koshi decodes Sixel, Kitty graphics protocol, and iTerm2 inline images, keeps each image at its cell placement through scrolling, scrollback, resizing, and screen switches, and paints it in every attached terminal that can show images. A terminal that cannot show images sees `terminal image unavailable` in the cells the image covers.
- `image-support` in `koshi.kdl` is read by each terminal for itself. `#true`, the default, probes the terminal for Kitty, iTerm2, or Sixel output and paints images with the protocol it finds. `#false` keeps the text and the placeholders and sends no image bytes.
- A terminal that does not answer the cell-size query still places Sixel and iTerm2 images at the right scale, using its window pixel size instead.
- `pane { gap N }` in `koshi.kdl` leaves `N` blank cells between two panes that meet along a horizontal or vertical split. Every terminal attached to the same session sees the same gaps. Stacked panes stay contiguous. Dragging a pane border with the mouse still works across a gap.
- A shell that prints OSC 133 prompt markers gives koshi the start and end of every command it runs. Koshi keeps the prompt marks on their rows through scrolling, scrollback, resizing, and reflow, and publishes `PaneCommandStarted` and `PaneCommandFinished` events that name the pane and nothing else, never the command line or its output.
- `koshi debug events [--since <LENGTH>] [--filter <NAME>]` prints the last 1000 events each running session published, oldest first. A line names when the event was stamped, which event it was, and the ids it named. A keystroke prints as `PaneTyped` with its ids, never as the character typed. A session started by an older koshi keeps no such buffer, and the command says so.
- A bare `lock` node in a profile starts the session's first terminal with input locked, so keys go straight to the program in the focused pane until `koshi unlock`, `koshi toggle-lock`, or `<C-l>` releases it.
- `koshi new-tab` opens a tab with one shell pane, and `--client` names the terminal that switches onto it.
- `koshi toggle-pane-fullscreen [--client <CLIENT_ID>]` zooms or restores the focused pane of one terminal, and leaves every other terminal of the session tiled.
- Each terminal measures the area it draws panes into and reports it. The session sizes the shared programs of a tab from the smallest reported area, so a viewer whose tab bar or shortcut bar is a different height no longer gets a wrong grid. A terminal with no room stays connected, shows the too-small notice, and is left out of the calculation. `koshi inspect client` and `koshi debug dump-state` gain a `pane_area` column showing `-`, `starving`, or a size like `80x22`.
- Drawing, cursor placement, and mouse routing use one committed geometry per painted frame, so a click lands on the pane it appears to hit. A frame that fails to paint leaves the previous screen, mode, hints, title, cursor, and selection in place.
- `Shift`+drag selects text in a pane whose program owns the mouse, without entering mouse selection mode.
- Remote connections agree on a hybrid post-quantum key exchange, `X25519MLKEM768`, in place of classical `X25519` alone. An older koshi that offers only classical methods is still accepted. Certificates, pinning, and timeouts are unchanged.
- A pane title is cut to 512 bytes and stripped of control characters, right-to-left overrides, invisible tag characters, and other characters that cannot be safely drawn, before it reaches your screen, the other attached terminals, or the terminal title bar. Session and tab names arriving from another machine are filtered where they are printed and kept exactly as sent where they are matched.
- The saved-session file this build writes is format 3. A 0.3.0 build refuses to read it, so `koshi update` from 0.3.0 restarts each running session into 0.4.0, and a `koshi update` that would move a session back to 0.3.0 is refused and leaves that session on 0.4.0.

## v0.3.0

- `koshi attach --remote <server>` attaches this terminal to a session on another machine, over TLS.
- The first connection to a machine records the certificate it presents and pins it; a later connection presenting a different certificate is refused and names both fingerprints.
- `remote-listen` in `koshi.kdl` names the address the remote listener binds. Writing that line opens no port: the port opens the first time `koshi share grant` runs and you answer yes to the offer, and on every start after that.
- `koshi share grant`, `koshi share revoke`, and `koshi share list` hand out, stop, and list the access tokens that reach the sessions on this machine. A grant reaches every session or one named session, prints its token once, and stops working after `24h` unless `--expires` says otherwise.
- `koshi remote new`, `edit`, `list`, `forget`, and `set-secret` keep the servers this machine dials. `new` and `edit` ask for the name, the address, and the secret in turn, then dial the server to check the secret before saving.
- A secret never appears on a command line: koshi reads `KOSHI_REMOTE_SECRET`, and with that unset asks for it at the terminal without printing what is typed.
- `koshi list-sessions` also lists the sessions of every saved server that answers, each row naming its server in a new `server` column; `--remote <server>` lists that one server's sessions.
- Bare `koshi attach` offers the sessions on the saved servers beside this machine's own, and asks which one to attach to whenever a session on a server is listed.
- `remote-reconnect` dials a dropped remote link again — after 1, 2, 4, 8 seconds, and 8 before every dial after that, for up to 120 seconds — while the tab strip counts down to the next dial. Joining again restores the active tab, each tab's focused and fullscreened pane, and each pane's scroll position.
- A remote refusal no dial can change stops the dialing at once and names itself: a certificate that is not the pinned one, a token the server does not admit, a token that does not reach the session, or two builds sharing no protocol version.
- `koshi share` verbs run inside a koshi pane are refused while anyone is attached to that pane's session from another machine, so a token never prints onto a screen someone else reads.
- `allow-other-users` lets the other users of this machine list, attach to, and kill your sessions, and `shared-sessions-dir` names where those session sockets live. `koshi --headless --allow-other-users` opens one session that way for its whole life.
- `koshi update` restarts the running koshi servers into the new release: each session replaces its own program while keeping its panes, the programs in them, and their scrollback, and the process that tracks sessions restarts after them. A session that refuses the restart is named on standard error and keeps the old build.
- `koshi server-version` prints the build every running koshi server runs, one row per server, so a session still on the old build shows beside the ones that moved.
- `koshi doctor` checks this machine's installation — config, shell, terminal, runtime directory, log directory, plugins directory, router, session directory, remote access, and remote connections — and rates each row `ok`, `warn`, or `fail`.
- Sessions are advertised in `/tmp/koshi-<your user id>` on Linux and macOS, named after your user id alone, so every shell finds the same sessions. `KOSHI_RUNTIME_DIR` names another directory when it holds an absolute path.

## v0.2.0

- Sessions run in their own process and keep running after the terminal leaves.
- `koshi attach` joins a running session; without a name it lists the running ones to pick from.
- `koshi detach` leaves a session without ending it; `--all` detaches every terminal of one session.
- `koshi --headless` starts a session with no terminal attached and prints its id.
- `koshi attach <session>` typed inside a pane moves that terminal to another session.
- Several terminals can view one session at once, each with its own focus and view.
- A terminal that missed an event resyncs instead of drawing a stale view.
- The quit shortcut leaves the session running instead of ending it.
- `auto-close-session` ends a session once its last terminal leaves.
- Each terminal reads its own theme, keybindings, and view settings from its own files.
- Sessions and tabs accept their printed id anywhere their name is accepted, and an id is never re-read as a name.
- `koshi debug dump-state` and `koshi debug dump-layout` print running state and solved layouts.
- A panic writes `crash-<timestamp>.txt` to the data directory after restoring the terminal.
- Terminal reset and custom tab stops.
- A koshi that cannot speak another koshi's protocol version refuses and names both version ranges.
- The session server starts with no console window on Windows.
- Dragging a pane border moves it the whole drag distance in one step instead of one cell at a time.
- The shortcut hint bar updates without waiting for the next frame.
- A stop request that fails skips the wait and ends the process at once.
- `allow-beta-features` runs features still marked beta; this release marks none.
- Smaller cell storage, cheaper mouse movement, and lower scrollback memory.

## v0.1.0

- Split, stacked, fullscreen, focus, resize, and close operations for panes.
- Tab creation, closing, movement, and switching.
- Per-pane processes, terminal screens, scrollback, and selections.
- True color, text styles, alternate screens, wide characters, emoji, and box drawing.
- Mouse focus, border resizing, scrolling, text selection, and OSC 52 clipboard copy.
- Multi-key shortcuts, configurable leader keys, shortcut hints, and conflict checks.
- Locked input mode and mouse selection mode.
- KDL files for app settings, themes, keybindings, and saved layouts.
- Twenty-five ready-made themes.
- Saved profiles with tabs, pane layouts, commands, working directories, and environment values.
- Local config path, explanation, validation, and migration commands.
- Session, tab, pane, and client discovery commands.
- External pane, tab, input, focus, lock, and session control commands.
- Per-session text or JSON logging.
- Startup update checks, explicit self-update, and release installers.
- Linux, macOS, and Windows support on x86-64 and ARM64.
- Input aimed at an open shortcut stays in Koshi until that shortcut completes or is cancelled.
- Pane input reaches only panes visible to the issuing client.
- New panes inherit the issuing terminal's working directory when no directory is given.
- Config files require an explicit schema version.
- Config migration validates the source and every version step before accepting output.
