# koshi configuration

Koshi reads four optional KDL file types. With none present, built-in defaults
apply. Every present file must declare a supported `version`.

| File | What it sets | Reference |
|---|---|---|
| `koshi.kdl` | Theme, image, reduced-motion, pane placement, pane, scrollback, layout, mouse, copy, terminal, logging, update, beta-feature, session-closing, other-user access, and remote access settings | [koshi.md](koshi.md) |
| `themes/<name>.kdl` | Interface colors selected by `theme "<name>"` | [theme.md](theme.md) |
| `keybinding.kdl` | Key bindings and the modes they live in | [keybinding.md](keybinding.md) |
| `profile/<name>.kdl` | A saved layout: tabs, panes, commands, and the starting input mode, opened with `koshi --profile <name>` | [profile.md](profile.md) |

Command-line reference: [cli.md](cli.md).

## Where the files go

The two top-level files sit in the config directory. Themes and profiles use
their own subdirectories.

| Platform | Config directory |
|---|---|
| Linux | `~/.config/koshi` |
| macOS | `~/Library/Application Support/koshi` |
| Windows | `%APPDATA%\koshi\config` |

Koshi has no config-path override. Linux still follows `XDG_CONFIG_HOME`, and
Windows follows an absolute `APPDATA`.

So a full config directory looks like:

```
<config dir>/
    koshi.kdl
    keybinding.kdl
    themes/
        midnight.kdl
        solarized.kdl
    profile/
        dev.kdl
        writing.kdl
```

`koshi.kdl` selects one theme with `theme "<name>"`.

[`themes-example/`](../themes-example/) contains 25 themes ready to copy.

## Versions and migration

Every file must declare one top-level `version` with one integer argument,
starting at 1, and no child block:

```kdl
version 3
```

`koshi config check` validates every present known file without changing it.
Missing versions, bad KDL, bad values, unknown keys, and unsupported versions
fail the check. Errors from all files are reported together. Each file names
every problem it has, in file order, joined by `; `. A file whose KDL does not
parse names that one problem. A file that declares a `version` newer than this
koshi supports names only that problem: `version 3` then `bogus 1` gives
``line 1, column 1: config schema version 3 is newer than this koshi supports
(2)``. A file whose `version` is missing, repeated, carries a block, or is not
one integer from `1` to `4294967295` names that problem together with every
problem the file has under the current schema, as a normal start logs them.

A session server and a router run config migration before they read the
files. `koshi config migrate` runs the same migration on request. It applies
each registered version step in order. A file that cannot be read, bad KDL, an
unusable version, a missing step, or a step that adds a schema problem stops
migration before any file is written. Before it writes, migration takes the
lock file `.migration.lock` in the config directory. A start with every file
already current takes no lock. A lock file that cannot be opened or locked
also stops migration before any file is written. A session server or a router
whose migration fails prints the error on standard error and carries on with
the files as they are; the next start migrates them again. A session server
also writes the error to its log at warn level when `koshi.kdl` turns logging
on. A running session asks the installed build which resume formats it reads
before its restart; that question changes no file, and the new session server
that replaces the session migrates the files as it starts.

Current schema version is `3`. Version `1` and `2` files migrate to version
`3`. The step from `2` to `3` renames the action
`core:decline-selected-download` to `core:deny-selected-download`. Version `3`
files are reported as current and stay unchanged. For example,
`version 1` in `koshi.kdl` becomes `version 3` when the updated server starts.
Migration does not repair bad fields: an unknown key or a bad value stays in
the migrated file, the server skips it, and `koshi config check` still
rejects it.

Changed files use atomic replacement, one file at a time. Config symlinks stay;
their regular-file targets change. A write error lists earlier completed files
and marks the failed file as possibly changed.

## When a file has a mistake

- **`koshi.kdl` and themes are field-partial.** A bad field keeps its default;
  other valid fields still apply. Koshi logs each skipped field.
- **Keybindings and profiles are all-or-nothing.** Any error drops the whole
  file.
- **Every problem names its line and column.** In each file, problems come in
  file order, each with the line and column of the node at fault. Two
  misplaced `size` nodes in one profile give ``line 2, column 14: sizing
  applies only to children of `horizontal` or `vertical` `` and the same
  message at `line 2, column 23`. Two `bogus` keys in the `pane` block of
  `koshi.kdl` give ``line 3, column 5: ignored unknown key `pane.bogus`; did
  you mean `pane.gap`?`` and the same message at `line 4, column 5`. A problem
  that refuses the whole file names its line and column too: an empty
  `koshi.kdl` gives ``line 1, column 1: file must declare `version` ``. A
  refused `koshi.kdl` or theme names every problem it has, the refusals and the
  skipped fields alike. A file that declares a newer `version` names only that
  problem.
- **Unknown keys name the nearest valid key.** `min-col 2` inside `pane`
  results in ``unknown key `pane.min-col`; did you mean `pane.min-cols`?``.
  `koshi config check` treats that typo as an error even though normal startup
  can keep the other field-partial settings.
- **A missing or invalid theme** uses built-in `default` colors and logs why.
- **A file that changes while koshi runs is read again.** If the new text has
  a mistake that refuses the file, the settings already running stay, and a
  toast names the line and column. See
  [`koshi.kdl`](koshi.md) under "Changes apply while koshi runs".
