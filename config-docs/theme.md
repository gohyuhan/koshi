# `themes/<name>.kdl` — colors

Colors for pane borders, tab bar, key hints, and stack headers. Pane programs
keep their own colors.

**Where it goes:** in a `themes/` subdirectory of the config directory —
`~/.config/koshi/themes/midnight.kdl` on Linux,
`~/Library/Application Support/koshi/themes/midnight.kdl` on macOS,
`%APPDATA%\koshi\config\themes\midnight.kdl` on Windows. See
[README](README.md#where-the-files-go).

Select a theme in [`koshi.kdl`](koshi.md):

```kdl
// koshi.kdl
version 2
theme "midnight"        // reads themes/midnight.kdl
```

[`themes-example/`](../themes-example/) contains 25 themes ready to copy. Its
[README](../themes-example/README.md) lists them.

The theme's name **is** its file name — `themes/midnight.kdl` is the theme
`midnight`. The file itself carries no name.

Built-in `default` colors apply when:

- `theme` is omitted;
- `theme "default"` is used; or
- the selected file is missing or invalid.

Koshi logs theme load errors. A bad color keeps its default; other valid colors
still apply. Each skipped color is logged with its line and column, such as
``line 3, column 5: ignored `colors.accent`: expected a string``. A theme with
a bad `version` is not used, and the log names every problem of the file in
file order, joined by `; `. A theme that declares a `version` newer than this
koshi supports names only that problem.

The file is the theme itself — no wrapping block, just a required `version`
and an optional `colors` block. Every color is a `#RRGGBB` hex string (the
leading `#` is optional).

## `colors`

The tab bar and the key-hint bar draw five color roles. Each role reads one
theme color.

| Role | Theme key | Where |
|---|---|---|
| surface | `bar-bg` | the background of both bars |
| text | `on-ramp-dim` | the session name |
| quiet text | `border-unfocused` | tabs that are not active, key labels, the folder in a pane's top border |
| accent | `ramp-start`, and `ramp-end` for keys | the block of the active tab; keys, buttons and the mode tag |
| attention | `border-attention` | the `●` of a tab that waits |

If a role's color has a contrast ratio below 4.5:1 against `bar-bg`, koshi draws
a shade of it that reaches 4.5:1. The text on a filled block takes `on-ramp` or
`on-accent`. If that color has less than 4.5:1 against the block, the text is
black or white.

On a terminal that shows 256 or 16 colors, koshi draws the nearest color of the
palette that keeps the contrast. Koshi reads `COLORTERM` and `TERM` for this. On
Windows, koshi draws 24-bit colors. With `NO_COLOR` set, koshi draws no color,
and the active tab is a reverse-video block.

| Key | Value / type | Default | Since |
|---|---|---|---|
| `ramp-start` | `#RRGGBB` — the block of the active tab and of a key cap, and the mode headings of the keybinding hint popup | `#d0a5ff` | ≥ 0.1.0 |
| `ramp-end` | `#RRGGBB` — keys, buttons and the mode tag | `#7dbcff` | ≥ 0.1.0 |
| `on-ramp` | `#RRGGBB` — text on the block of the active tab and of a key cap | `#12091f` | ≥ 0.1.0 |
| `on-ramp-dim` | `#RRGGBB` — plain text on the bars | `#f0ecfa` | ≥ 0.1.0 |
| `accent` | `#RRGGBB` — marks the chords already pressed in a pending shortcut; in the keybinding hint popup, the `● current` mark, the prefix headings and the labels of keys that start longer keys | `#f5c2ff` | ≥ 0.1.0 |
| `on-accent` | `#RRGGBB` — text over an accent block | `#1e1033` | ≥ 0.1.0 |
| `bar-bg` | `#RRGGBB` — background of the tab bar and the key-hint bar | `#000000` | ≥ 0.1.0 |
| `border-focused` | `#RRGGBB` — border of the focused pane | `#00afd7` | ≥ 0.1.0 |
| `border-unfocused` | `#RRGGBB` — border of the other panes | `#585858` | ≥ 0.1.0 |
| `border-hover` | `#RRGGBB` — border of an unfocused pane whose content, top border or handle is under the pointer | `#af5fff` | ≥ 0.1.0 |
| `border-attention` | `#RRGGBB` — a pane that waits for a person: its border, the `●` before its tab's name, the statusline's `N waiting` and its floating pane's tray tile | `#ffaf00` | ≥ 0.7.0 |
| `stack-header-fg` | `#RRGGBB` — text of a collapsed stack member's header | `#f4f1fa` | ≥ 0.1.0 |
| `stack-header-bg` | `#RRGGBB` — background of that header | `#300f4a` | ≥ 0.1.0 |
| `letterbox` | `#RRGGBB` — the cells a pane's grid does not cover. A theme that sets `bar-bg` and no `letterbox` uses `bar-bg` | `#000000` | ≥ 0.1.0 |

The name of a pane takes your terminal's own text color. The folder takes
`border-unfocused`, and the `●` and the name of a waiting pane take
`border-attention`. Koshi makes these two readable against `bar-bg`. A pane
border is on your terminal's own background, which the theme does not know. A
dark theme on a light terminal can give these colors a low contrast.

## Full example

Every theme field at its default value:

```kdl
// themes/midnight.kdl — every color, at its default value.
version 2

colors {
    ramp-start "#d0a5ff"
    ramp-end "#7dbcff"
    on-ramp "#12091f"
    on-ramp-dim "#f0ecfa"
    accent "#f5c2ff"
    on-accent "#1e1033"
    bar-bg "#000000"
    border-focused "#00afd7"
    border-unfocused "#585858"
    border-hover "#af5fff"
    border-attention "#ffaf00"
    stack-header-fg "#f4f1fa"
    stack-header-bg "#300f4a"
    letterbox "#000000"
}
```
