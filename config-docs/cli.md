# koshi command line

This page lists commands that work now. Run `koshi <command> --help` for every
flag and accepted value.

A command that asks a question, such as one that ends with `[y/N]`, prints the
question and the lines that explain it on standard error, then reads the answer
from standard input.

## Starting koshi

| Command | Result |
|---|---|
| `koshi` | Open one session, tab, and shell pane |
| `koshi --profile <NAME>` | Open `profile/<NAME>.kdl` |
| `koshi --headless` | Open a session with no terminal attached, print its id, and return to the shell |
| `koshi --remote <SERVER>` | Start a session on a saved server and open it |
| `koshi --headless --remote <SERVER>` | Start a session on a saved server, attach nothing, and print its id |
| `koshi --headless --allow-other-users` | Open that session so the other users of this machine may reach it (macOS and Linux only) |
| `koshi update` | Check for and install the latest release |
| `koshi restart-servers` | Restart the router and every running session into the koshi program on disk; every pane keeps running |

`koshi update` installs the release the way koshi was installed. It reads the
file that the path of the running koshi names, with every symbolic link
followed:

1. If the file sits in a Homebrew keg, such as
   `/opt/homebrew/Cellar/koshi/0.6.0/bin/koshi`, `koshi update` runs
   `brew upgrade gohyuhan/koshi/koshi` with the `brew` of that Homebrew. It
   asks GitHub nothing first: `brew` decides whether the formula has a newer
   version. A koshi from a formula pinned to one version, such as
   `koshi@0.5.0`, is not upgraded. The command names `brew install
   gohyuhan/koshi/koshi`, which moves to the newest koshi.
2. If the file sits in a Scoop app folder, such as
   `C:\Users\user\scoop\apps\koshi\0.5.0\koshi.exe`, `koshi update`
   downloads the newest release archive, checks its SHA-256 checksum, and
   replaces the file in place. Scoop still lists the version it installed.
   `scoop update koshi` skips koshi while any koshi from that install runs.
3. Every other release binary, such as one that `install.sh` or `install.ps1`
   placed, is replaced in place as for Scoop. If the path is a symbolic link,
   the file it names is replaced, and the link stays.
4. A koshi built from source downloads nothing. A build is a release build only
   when the release workflow built it.

The SHA-256 checksum that `koshi update`, `install.sh` on Linux and
`install.ps1` check comes from `checksums.txt` of the same GitHub release. A
missing `checksums.txt`, no row or several rows for the archive, or another
checksum stops the install before anything in the archive runs. The check finds
an archive that changed on the way, such as a download that stopped part way.
It does not find a release whose archive and `checksums.txt` were both
replaced. Every way to install or update koshi downloads from the GitHub
account `gohyuhan`: its releases, its Homebrew tap and its Scoop bucket. Each
download is as safe as that account and the permissions to change it.

When `koshi update` replaces the file in place, it first writes the new release
beside it: `<name>.koshi-update-<process id>` on Linux and macOS, such as
`koshi.koshi-update-5000`, and `koshi-staged-<process id>.exe` on Windows. Then
it renames that copy into place. `install.sh` and `install.ps1` name their
copies the same way. An update or install that is killed between the two steps
leaves its copy. The next `koshi update` deletes each such copy first. On
Windows, it also deletes each `koshi-update-<process id>.exe` copy that
`koshi update` of koshi 0.5.0 left. A copy stays while a process with the
process id in its name runs. `koshi update` of koshi 0.5.0 or older deletes no
such copy.

Before the rename, `koshi update` runs that copy with `--version`. If it does
not print `koshi <release version>` within 70 seconds, the update stops with
`koshi: update failed: ...`. The copy is deleted, and the installed koshi stays
as it was. What the new release writes on standard error shows above that line.
Example: a release that needs a newer glibc than the system has does not start,
and the update stops before it replaces anything.

If only root can write the folder, such as a root-owned `/usr/local/bin`,
`koshi update` writes the copy as root, in one `sudo` command. That command
also deletes the copies that ended updates left in the folder. Then
`koshi update` runs the check as the user, and renames the copy as root, in a
second `sudo` command. If `sudo` keeps no credentials between commands, it asks
for the password at each command. If the check or the rename fails, also when
`sudo` refuses the second command, `koshi update` deletes a copy that is still
there with `sudo rm -f`, which can ask for the password once more. If the copy
stays, the error names it and the `sudo rm -f` command that deletes it.

On Linux, `install.sh` installs into `/usr/local/bin` the same way: it writes
`koshi.koshi-update-<process id of its shell>`, runs it with `--version`, then
renames that copy to `koshi`. It reads the version from the first line on
standard output, and what the copy writes on standard error shows on the
terminal. If only root can write the folder, `install.sh` runs the copy, the
mode change, and the rename through `sudo`, and the check as the user. If the
copy does not print `koshi <release version>`, or a step fails, `install.sh`
deletes its copy, and the installed `koshi` stays as it was. If Ctrl+C stops
the script, `install.sh` deletes its copy too, and the installed `koshi` is the
old release or the complete new one.

On Windows, the replacement renames the running `koshi.exe` to `koshi.old`, or
to `koshi.1.old`, `koshi.2.old` and onward while a koshi still runs from an
older backup. `install.ps1` does the same: it first moves the new `koshi.exe` to
`koshi-staged-<process id>.exe` beside the installed one, runs it with
`--version`, and stops when it does not print `koshi <release version>`. Each
interactive launch removes the backups that no koshi runs from. `koshi update`
of koshi 0.5.0 or older stops with `Access is denied` while a koshi still runs
from `koshi.old`. Rename that file to the next free backup name, such as
`koshi.1.old`, and run the update again.

`koshi update` and `install.ps1` hold a lock on the file `koshi.lock` beside
`koshi.exe` while they replace it. If another install holds that lock, each one
waits until it is free, and `koshi update` prints `koshi: waiting while another
koshi install holds <path>`. An interactive launch removes backups only while it
holds that lock. If an install holds the lock, the launch leaves the backups in
place. `koshi update` of koshi 0.5.0 or older, and a launch of one, take no
lock.

After every update, whether or not it installed a release, `koshi update`
restarts each running session, then the background process that tracks sessions.
It skips a server whose program file says it already runs the version that
`<program> --version` now prints, and prints `<session id> already runs koshi
0.6.0; its panes keep running`. It skips a session that runs from another
program file, and names it, such as `koshi: <session id> runs koshi 0.5.0 from
/opt/koshi/koshi, a program file this koshi does not replace; it keeps running
koshi 0.5.0`. A koshi built from source restarts every running server into the
koshi at its path. Each one has 20 seconds to answer the restart request and 20
seconds to come back on the new release. A session that takes the request has 5
seconds more to answer it. One that does not come back is reported as not
confirmed, and the update goes on. A server comes back when a new process
answers with the new release. An answer from the process that took the request
does not count, even when it names the new release. A session that does not
take the request in time does not restart. A session that took the request and
gave no answer may still restart, and its line says so. A router that does not
answer its first message in time is not asked to restart, and its line says so.
A router that took the request and gave no answer may still restart, and the
update waits 20 seconds for it to come back on the new release, as for a router
that answered. A session keeps its panes, the programs
running in them and their scrollback. A client from the installed build can
reattach to that session. The installed build migrates `version 1` and `version 2`
KDL files to `version 3` when a running session asks it which resume formats it reads, before
that session restarts. A session server or router migrates them again when it
starts. A file with an unknown key or a bad value migrates and keeps that
setting in its text. If a file cannot be read, holds KDL that does not parse, or
declares an unusable version, or the lock file `.migration.lock` in the config
directory cannot be opened or locked, migration writes no file and prints the
error on standard error. When `koshi.kdl` turns logging on, a session server
also writes the error to its session's log file, and a router to
`koshi-log-router.log`. The session still restarts and the router still
starts, each with the files as they are, and the next start migrates them again.
`koshi config check` reports each file problem. It does not report a lock
problem. A file that does not parse applies no settings, as before the update.

Live session handoff is available for sessions started by koshi 0.3.0, 0.4.0,
0.5.0-pr.1, 0.5.0-pr.2, 0.5.0, 0.6.0-pr.1, 0.6.0-pr.2, 0.6.0, 0.7.0-pr.1,
0.7.0-pr.2, 0.7.0-pr.3, 0.7.0-pr.4, 0.7.0-pr.5, or 0.7.0. A session started
by koshi 0.2.0 or one of its pre-releases has no restart handoff, and an update
that koshi 0.2.0 runs leaves that session on koshi 0.2.0. `koshi update` and
`koshi restart-servers` from the installed build name such a session and ask
whether to end it, as the `koshi restart-servers` paragraphs below state. A
koshi 0.1.0 window serves its session from its own terminal. It keeps its
build until that terminal closes.

While the router restarts, it first finishes the lookups and session starts it
already holds. A new `koshi join` or a new session start that reaches it in
that time waits for the new router: up to 30 seconds, and longer while `koshi
update` holds its lock file `update.lock`. Then the command asks again. If the
router has not come back by then, the command fails with `the router is
restarting into a new build; run the command again`.

A client attached while the update runs comes back to its session by itself. If
the restarted session does not speak that client's protocol version, the client
waits for the router to restart too: up to 30 seconds, and longer while
`koshi update` holds the lock file `update.lock` in the runtime directory as it
restarts servers. Then it runs
`koshi join <session id>` in the same terminal, with the koshi at the path the
client was started from. That attach comes back as the same client, on the same
tab with the same focus, zoom, scroll positions, selections, lock mode and
floating panes, while the session still holds the client's record and its tab.
The session holds the record of a client that has not come back until 60 seconds
after it restarts. While `koshi update` or `koshi restart-servers` holds
`update.lock`, the 60 seconds start when that command releases the lock. A
client from koshi 0.5.0-pr.2 or 0.5.0 comes back as a new client. The restarted
session holds no record of a client from koshi 0.5.0 or older. A client from
koshi 0.5.0-pr.1 or earlier prints the attach command instead.

A client of a session on another machine does the same with `koshi join
--remote` once the koshi at the path it was started from is another program
file: when the server or the session speaks only newer protocol versions, and
when a newer koshi wrote the saved servers
([`remote-reconnect`](koshi.md#remote-reconnect)). Update koshi on both
machines. While the path still holds the old koshi, the client prints the
refusal, then the attach command.

A terminal of koshi 0.7.0 or older that is attached to another machine does not
do this. It ends when its link drops after the update, and the session and its
panes keep running. It prints the command that opens the session again, such as
`koshi attach --remote desk session-3f2a1c94-8e7b-4d15-9a02-6c5138ef7b40`.
Koshi 0.8.0 runs that command as `koshi join`. Update the machine that runs the
session first, then the machine you sit at, then run the command.

If the restarted session refuses a client for another reason, the client prints
that refusal, then the attach command, such as
`the session restarted and refused this client: IPC unavailable: <reason>`.
For a session named `workspace`, start the installed build and run
`koshi join workspace`.

An update run by koshi 0.4.0 or 0.5.0-pr.1 cannot confirm the restarts.
Koshi 0.4.0 cannot read the session and router files that the installed build
writes, and 0.5.0-pr.1 does not speak the installed build's protocol versions.
For each session and for the router, it prints that the restart was not
confirmed, or that it still reports its own version. Those sessions and the
router did restart into the installed build, and their panes keep running.
`koshi server-version` prints the build each one runs.

The router converts the remote listener's certificate, remote access record, and grants.
Koshi converts saved servers on their first read. For example, a saved server
keeps its secret and certificate fingerprint, the one address it had becomes
its list of addresses, and an existing grant keeps its scope and expiry. A saved server that holds no fingerprint, such as one an
older koshi saved before it ever connected, is not dialled until
`koshi join --invite` takes a code of that machine.

A session whose saved state is partly damaged still comes back. A pane whose
screen could not be read comes back blank with a notice, and its program keeps
running. When the layout could not be read, each program comes back in a tab of
its own. When nothing could be brought back, the session starts one new shell
with a notice, and every program it ran is ended. The new shell shows `[koshi]
The session could not be restored after the restart. This is a new shell; the
previous panes are unavailable.`, and every client that attaches gets the error
notification `The session could not be restored after the restart. A new shell
started.`. If the new shell clears its screen at startup, the notification
still reports the failed restore. A client from the installed build can attach
in each of these cases.

`koshi update` names every session that did not move on standard error, and that
session keeps the old build until you end it and start it again. A session
refuses the restart when a pane's program stopped reading its input, when a pane
has no terminal to carry, when this machine cannot run the new binary, or when
the new binary does not read the resume file this build writes. A session
running a koshi with no restart at all, one that still reports the old version
after the restart, one that answers nothing within 20 seconds, and one that took
the request and gave no answer are all reported the same way.

`koshi restart-servers` restarts each running session, then the router, into the
koshi program on disk, as `koshi update` does for a koshi built from source. Use
it after koshi is installed another way, such as by a package manager. Each
server must come back on the version of the koshi that runs the command. The
command prints one line per server, such as
`session-3f2a1c94-8e7b-4d15-9a02-6c5138ef7b40 restarted into koshi 0.5.0; its
panes keep running`. If any server does not come back on that version, it exits
1 with `not every running koshi server now runs koshi 0.5.0; see the lines
above`. A router that runs from another program file, and is not newer than the
koshi that runs the command, is replaced: koshi ends it and starts a router of
its own, such as `koshi ended the running router (process 5000), which ran koshi
0.7.0 from /opt/koshi/koshi, and started a router on koshi 0.8.0; every session
keeps running`. A router that cannot start the new koshi keeps serving its own build.
When `koshi.kdl` turns logging on, it writes the cause to
`koshi-log-router.log` in the log directory at warn level.

A session or router that koshi 0.3.0 or 0.4.0 started does not restart by
itself when a package manager replaces its program file. A koshi command that
reaches such a server prints the failure, then `. The user who started it runs:
koshi restart-servers`. `koshi restart-servers` asks such a session to restart
into the program file it started from, in the request format of its release.
It ends such a router as the router paragraph below states, and starts a router
of the koshi that runs the command at once.

`koshi update` and `koshi restart-servers` also look for sessions in the
runtime directories that koshi 0.1.0 and 0.2.0 used: `$XDG_RUNTIME_DIR/koshi`
and `~/.local/share/koshi/run` on Linux, and
`~/Library/Application Support/koshi/run` on macOS. When `XDG_RUNTIME_DIR` is
unset or not an absolute path, the command looks in `/run/user/<uid>/koshi`
instead, the directory that a systemd login gives these releases. A session
that one of these releases started under another `XDG_RUNTIME_DIR` is found
when the command runs with that same value. On Windows, these releases used
the runtime directory of this koshi. A session started by koshi 0.2.0 or
one of its pre-releases cannot restart. When every other session was asked,
the command names each such session and asks once:

```text
koshi 0.6.0 cannot move session-3f2a1c94-8e7b-4d15-9a02-6c5138ef7b40, which koshi 0.2.0 started. End it and the programs in its panes? [y/N]
```

If the answer is `y` or `yes`, in any letter case, each session ends as `koshi
kill-session` ends it, together with the programs in its panes. Each one prints
`session-<uuid> ran koshi 0.2.0; koshi ended it and the programs in its panes`.
If the command runs in a pane of one of these sessions, that session ends after
the others, and the terminal of that pane closes with it. Every other answer,
and the end of standard input, keeps each session and its panes on koshi 0.2.0,
and prints `koshi: session-<uuid> keeps running koshi 0.2.0, and so do its
panes; run koshi restart-servers again to end it`. Then `koshi restart-servers`
exits 1.

A koshi 0.1.0 window serves its session from its own terminal and cannot
restart. For each open 0.1.0 window, the command prints a line that names the
window, leaves the window running, and exits 1. The window keeps its build until
its terminal closes. Koshi lists no session for the endpoint file that a closed
0.1.0 window left behind, and the router removes such a file from its runtime
directory.

`koshi list-sessions` does not list the sessions in a runtime directory of koshi
0.1.0 or 0.2.0. For each such directory where a session runs, it prints one line
on standard error, such as `koshi: 1 session that an older koshi started runs
from /home/user/.local/share/koshi/run, which this koshi does not list; run
koshi restart-servers to move it or end it`. For each such directory where a
koshi 0.1.0 window is open, it prints one more line, such as `koshi: 1 koshi
0.1.0 window runs from /home/user/.local/share/koshi/run; this koshi cannot
talk to it, and it ends when its terminal closes`.

A running session or router also restarts by itself when the koshi program it
started from now holds another koshi version. Each new connection, such as one
from `koshi join` or `koshi list-sessions`, makes the server compare its program file
with the file it started from. If the file changed, the server runs `<program>
--version`, which has 70 seconds to print `koshi <version>`. A file that prints
the running version, or prints no version, is not run again at a connection
until it changes again. If the server refuses a command for its protocol
version, it runs `<program> --version` again, unless the last run of the same
file printed the running version. Example: sessions run koshi 0.5.0, and a package manager installs 0.6.0
at the same path. The next `koshi list-sessions` makes the session restart into 0.6.0,
and its panes keep running. The program file is the path koshi was started as,
with its symbolic links kept. A package manager that points a link such as
`/usr/local/bin/koshi` at the new version's file changes that program file too,
and the router and every session restart into the new version. A session refuses
this restart for the reasons that `koshi update` names, keeps running its build,
and writes the reason to its log when `koshi.kdl` turns logging on. A session or
router whose restart failed runs `<program> --version` again at the first new
connection that arrives 30 seconds or more after the failure, even when the file
did not change, and restarts if the version still differs.

Each server writes a program file beside its endpoint file in the runtime
directory: `session-<uuid>.program` for a session, and `router.program` for the
router. It holds the server's process id, its koshi version, and its program
file, such as
`{"process_id":5000,"build_version":"0.5.0","program_path":"/usr/local/bin/koshi"}`.
The server writes it before it serves any connection, and removes it when it
stops serving. A program file counts only when it names the process that the
endpoint file names, and that process started before the file was written or
in the same second.

If a session of yours refuses the protocol version of a koshi command, the
command reads that session's program file. The command waits for the session to
restart only when the session may still restart into this koshi: it runs an
older koshi from the same program file, or from a program file that koshi cannot
compare with its own, or its program file is missing or cannot be read. The
command then waits up to 3 seconds for the restart to start, then up to 30
seconds for the session to come back, and then asks again. A command with a time
limit stops waiting at that limit, such as `koshi list-sessions`, which stops
waiting 5 seconds after it starts. A command does not wait for the session of
another user.

If the session does not come back, or the command does not wait, the command
prints the refusal, then `; `, then what the program file says. On koshi 0.6.0,
for the session `session-3f2a1c94-8e7b-4d15-9a02-6c5138ef7b40`:

| Program file | Text after the refusal |
|---|---|
| Newer koshi 0.7.0 | `It runs koshi 0.7.0 from /usr/local/bin/koshi, which is newer than this koshi 0.6.0. Use /usr/local/bin/koshi for it.` |
| Older koshi 0.5.0, same program file | `It runs koshi 0.5.0 and has not restarted into this koshi 0.6.0 yet. It tries again at each command from this koshi, and its log says what stopped it.` |
| Older koshi 0.5.0, a program file that exists but that koshi cannot compare with its own | `It runs koshi 0.5.0 from /opt/koshi/koshi and has not restarted into this koshi 0.6.0 yet. It tries again at each command from this koshi, and its log says what stopped it.` |
| Older koshi 0.5.0, the same version or a version that is not semver, a program file that no longer exists | `It runs koshi 0.5.0 from /opt/koshi/koshi, which no longer exists. To recover, end it with: koshi kill-session session-3f2a1c94-8e7b-4d15-9a02-6c5138ef7b40` |
| Older koshi 0.5.0, another program file | `It runs koshi 0.5.0 from /opt/koshi/koshi, a program file this koshi does not replace. Use that koshi for it, or end it with: koshi kill-session session-3f2a1c94-8e7b-4d15-9a02-6c5138ef7b40` |
| The same version 0.6.0, or a version that is not semver, same program file | `It runs another build of koshi 0.6.0 from /usr/local/bin/koshi, the program file of this koshi. To recover, end it with: koshi kill-session session-3f2a1c94-8e7b-4d15-9a02-6c5138ef7b40` |
| The same version 0.6.0, or a version that is not semver, another program file | `It runs koshi 0.6.0 from /opt/koshi/koshi. Use that koshi for it, or end it with: koshi kill-session session-3f2a1c94-8e7b-4d15-9a02-6c5138ef7b40` |
| No program file | `It runs a koshi older than 0.6.0 that cannot restart into it. To recover, end it with: koshi kill-session session-3f2a1c94-8e7b-4d15-9a02-6c5138ef7b40` |
| A program file that cannot be read | `koshi cannot tell which koshi it runs (<reason>). To recover, end it with: koshi kill-session session-3f2a1c94-8e7b-4d15-9a02-6c5138ef7b40` |

If the router refuses the protocol version, the command reads `router.program`
the same way. When the router may still restart, the command waits up to 3
seconds for a new router, then asks again. While a `koshi update` restarts the
servers, the wait goes on until that update ends. The text after the refusal ends with
`run: koshi restart-servers` where a session's ends with the `koshi
kill-session` command.

If the router has no request of the kind a command sends, the command does the
same: it reads `router.program`, waits as above when the router may still
restart, and asks again. The text ends the same way. Example, for `koshi
invite` of koshi 0.8.0 and a router that another install started:

```text
koshi: this router has no request kind named OpenConfiguredRemotePort. It runs koshi 0.7.0 from /opt/koshi/koshi, a program file this koshi does not replace. Use that koshi for it, or run: koshi restart-servers
```

In the opposite case an older koshi sends a request that a newer router no longer
has. The router then names the koshi to use. Example, for `koshi share open` of
koshi 0.7.0 and a router of koshi 0.8.0:

```text
this router has no request kind named EnableRemote. It runs koshi 0.8.0 from /usr/local/bin/koshi, which is newer than the koshi that asked. Use that koshi for it
```

`koshi update` and `koshi restart-servers` wait for a session as stated above,
for at most 20 seconds per session, and do not wait for the router. `koshi
server-version` and `koshi doctor` do not wait.

`koshi update` and `koshi restart-servers` never end a session that refuses
their protocol version. A session whose program file says it runs the installed
version, newer than the running koshi, counts as restarted. Every other one is
named with the text from its program file, such as `koshi:
session-3f2a1c94-8e7b-4d15-9a02-6c5138ef7b40 runs a koshi version this one
cannot talk to: <reason>. It runs a koshi older than 0.6.0 that cannot restart
into it. To recover, end it with: koshi kill-session
session-3f2a1c94-8e7b-4d15-9a02-6c5138ef7b40`. After a session restarts, a
Hello it refuses for its protocol version reads as the version its program file
holds. A router whose program file names a version newer than the running koshi
keeps running: the installed version counts as restarted, and any other newer
version prints `koshi: the running router runs koshi 0.7.0 from
/usr/local/bin/koshi, which is newer than this koshi 0.6.0; it keeps running;
every session keeps running`. Every other router that refuses their protocol
version is ended if koshi confirms its process, as `koshi kill-session`
confirms the process of a session. Only the router's own process ends. Every
session keeps running, and koshi starts a router of the koshi that runs the
command at once, such as `koshi ended the running router (process 5000), which
ran a koshi version this one cannot talk to, and started a router on koshi
0.6.0; every session keeps running`. If that start fails, the next koshi
command starts a router. If koshi cannot confirm the process, it leaves that
process running and prints the command that ends it, such as `kill 5000`.

`--headless` prints `[SESSION ID]: session-<uuid>` and exits. Nothing is drawn.
Attach to it later with `koshi join session-<uuid>`.

`--allow-other-users` goes only with `--headless`. The session it starts serves
the other users of this machine for its whole life, whatever `koshi.kdl` says.
It works on macOS and Linux only. On Windows koshi refuses it with exit code 2
and `koshi: invalid arguments: --allow-other-users works on macOS and Linux
only; on Windows only you reach your sessions`, and starts no session.
`--allow-other-users` with `--remote` is refused with exit code 2.

### The environment of a new session

`koshi` and `koshi --headless` start the session with the environment of that
command. What a koshi pane added is left out: the `KOSHI` identity variables,
the stand-in viewer tools in `PATH` and `BROWSER`, and the viewer socket paths.
Example: `AWS_PROFILE=dev koshi --headless` gives each pane of the session
`AWS_PROFILE=dev`, whichever command started the router.

A new session takes at most 3 MiB of names and values. Over that, koshi starts
no session and says how many bytes the environment holds.

### Starting a session on another machine

A device whose invite reaches every session starts a session on the server, also
when no session runs there. The server needs no terminal and no person.

```text
koshi --remote desk                      # start a session on desk and open it
koshi --headless --remote desk           # print [SESSION ID]: session-<uuid>
koshi --remote desk --profile web        # open desk's profile/web.kdl
```

`desk` is found as `koshi join --remote desk` finds it. `koshi --remote desk`
needs a terminal. Without one, it sends nothing and names
`koshi --headless --remote desk`. `--profile` reads the profile of the server,
with the name rule and the fallback of a session started there.

The session starts in the home folder of the account that runs the server. If
that folder cannot be opened, the start is refused and names the folder.

On macOS and Linux, the session has the environment of a login of that account.
koshi runs the account's login shell once for each start and waits 5 seconds at
most. If the shell gives no environment, the session has the environment of the
server's router, and a notification in the session names the shell. On Windows
the session reads the environment from the registry. No variable of your machine
goes to the server. Example: `SSH_AUTH_SOCK` comes from the server's login shell
alone.

`koshi join --remote desk` and `koshi join --invite` start a session in two
cases:

- `desk` runs no session. The command asks `desk runs no session. Start one?
  [Y/n]`. Enter means yes. `n` and the end of input start nothing. Without a
  terminal, it asks nothing and names `koshi --headless --remote desk`.
- You pick the last row, `new session on desk`, of the numbered list. The list
  shows when `desk` runs two sessions or more. With one session, the command
  opens it.

A join that names a session starts nothing. If a session of `desk` does not
answer, the command does not say that `desk` runs none, and does not ask. A bare
`koshi join` that finds no session names `koshi --remote <server>` for each
server that answered.

If the connection drops before the answer, koshi connects again and sends the
same start. The server starts one session for it. If the server stays away, the
command exits 4, says that the session can have started, and names
`koshi join --remote desk`. A session that started and ended before the second
try is started again.

The start continues when the connection drops. A session that is ready stays
when the invite is revoked or ends. A revoke ends a start that is not ready. A
device whose invite reaches one session gets `this machine can open one session
on desk and cannot start one`.

The `started_by` column of `koshi list-sessions` and `koshi inspect session`
names the device that started a session from another machine. It is `-` for a
session started on that machine. Devices with a one-session invite, and other
users of the machine, see `-`.

## Configuration

| Command | Result |
|---|---|
| `koshi config path` | Print the config directory for this platform |
| `koshi config explain <KEY>` | Show one file-qualified key's file, default, and meaning |
| `koshi config check` | Validate every present config file without changing it |
| `koshi config migrate` | Move every file on an older schema to the newest supported version |

Explain keys include their file kind: `koshi.pane.min-cols`,
`keybinding.chord-timeout-ms`, `theme.colors.accent`, and `profile.version`.
An unknown key exits 2 and suggests the nearest known key.

`check` and `migrate` scan `koshi.kdl`, `keybinding.kdl`, `themes/*.kdl`, and
`profile/*.kdl`. Current schema version is `3`. Version `1` and `2` files
migrate to version `3`. Version `3` files stay unchanged. Migration does not repair bad
fields: `version 1` followed by `made-up-key "x"` becomes `version 3` followed
by `made-up-key "x"`, and `check` still rejects it. A session server and a
router run this migration before they read config; the command also lets you
run it directly. `koshi resume-support` leaves the files as they are.

Each path must be a regular file or a symlink to one. `check` reports every
read and schema error. `migrate` reports every read, KDL, and version error
before it writes anything. Migration keeps the symlink and updates its target.

Migration replaces files one at a time. If a write fails, the error lists files
already migrated and says the failing file may also contain migrated data.

## Choosing a target

Inside a koshi pane, an omitted target means that pane's session and current
view. Outside koshi, explicit `--session`, `--tab`, `--pane`, or `--client`
flags choose the owner. With no explicit target, exactly one running session
may be used; zero or several sessions fail.

Example: one running session + `koshi new-tab` results in a tab in that
session. Two running sessions + the same command fails with `Several sessions
are running. Name one with --session <name-or-id> or --client <client-id>`. The
refusal names the flags of that command that choose a session: `koshi lock`
names `--client <client-id>`, and `koshi close-pane` names `--pane <pane-id>`.

`--client` names one viewer of a session, and a viewer-scoped command changes
only that viewer's screen. Example: terminals `client-1a2b…` and `client-3c4d…`
both watch the same tab. `koshi toggle-pane-fullscreen --client client-3c4d…`
zooms the focused pane on `client-3c4d…` alone, and `client-1a2b…` keeps its
panes tiled. A pane command typed inside a pane of the same session still acts
on that pane: `koshi pin-pane --client client-3c4d…` typed in floating pane
`htop` pins `htop` on `client-3c4d…`, whatever pane `client-3c4d…` focuses. A
session started by koshi 0.3.0 cannot carry the named viewer, so against one
the command refuses instead of zooming the wrong viewer.

Session and tab flags that say `NAME_OR_ID` accept either their generated name
or printed id. A value that reads as an id is always the id — it never falls
back to a name lookup. A name several targets share is refused, and the error
lists every matching id. Pane and client flags use printed ids.

An id that no running session holds is refused with `no running session has
tab tab-3f2a…`. With `--session`, and inside a pane, an id that the session
does not hold is refused with the id and the session, such as ``tab tab-3f2a…
is not in session `work` `` or ``client client-1a2b… is not attached to session
`work` ``. Both refusals exit 1.

A session that another user of this machine started also takes the form `<user
id>/<session id>`, as `koshi list-sessions` prints it in its `owner` column.
Example: `koshi join 1001/session-3f2a…` looks for that session only in the
folders of the shared directory that user `1001` owns, and reads no file of
yours. Text with a `/` in any other form, such as `1001/quiet-lake`, is refused
with exit code 2 and ``expected `<user id>/session-<uuid>`, such as
`1001/session-<uuid>` ``. Your own user id is refused with exit code 2:
``1000/session-3f2a… names a session of yours. Name it by its id alone:
`session-3f2a…` ``. A session that the folders of that user do not advertise
exits 3 and names the whole form, such as `1001/session-3f2a…`. On Windows no
folder of another user exists, and every such form exits 3.

### The client a command acts for

A command that names no client with `--client` acts for one attached terminal,
its acting client. koshi takes the first terminal of this list that is
attached:

1. In a koshi pane, the terminal that typed in that pane last.
2. In a koshi pane, the terminal that opened that pane.
3. The session's only terminal.

If the list gives no terminal and several terminals are attached, the command
fails, and the error names the flags that choose one. A program that a pane
runs acts for the same terminal as a command typed in that pane.

Example: alice and bob both view tab `one`, and alice opened its pane. Bob types
`koshi next-tab` in the pane: bob's screen moves to tab `two`, and alice's
screen stays on `one`. Bob types `koshi detach`, and bob's terminal leaves.

A session with no terminal attached also takes commands, from this machine and
with `--remote <SERVER>`:

- `new-tab`, `new-pane` and `run` need no terminal. The new pane takes its size
  from the pane area of the last terminal that left. A session that no terminal
  joined counts an `80x22` pane area.
- The next terminal with no saved view opens on the tab that `new-tab` made.
- `new-pane` and `run` without `--pane` or `--tab` split the pane focused last
  in the tab that the next terminal opens on.
- A command that names its target by id or name, such as `close-tab --tab` or
  `input --pane`, acts on it.
- A command that only changes a screen, such as `next-tab` or `lock`, fails with
  `no client is attached to the session` and `the command acts on an attached
  terminal; attach one first`.

Example: a script starts session `amber-fox` with `koshi --headless`. It runs
`koshi new-tab --session amber-fox`, then `koshi run --session amber-fox --
cargo test`. The first terminal that joins `amber-fox` opens on the new tab,
with the tests beside the shell.

## Created ids

Create commands print ids on stdout in creation order:

```text
koshi new-pane
[PANE ID]: pane-<uuid>

koshi new-tab
[TAB ID]: tab-<uuid>
[PANE ID]: pane-<uuid>

koshi --headless
[SESSION ID]: session-<uuid>
```

`koshi run -- htop` prints one pane id. Commands that create nothing print no
id line.

## Sessions and discovery

| Command | Result |
|---|---|
| `koshi list-sessions` | List session ids and names, here and on every saved server that answers; start the router when this machine needs one and none runs |
| `koshi join [NAME_OR_ID]` | Attach this terminal to that session |
| `koshi detach [CLIENT_OR_SESSION]` | Detach one terminal; the session keeps running |
| `koshi detach --all [NAME_OR_ID]` | Detach every terminal of that session |
| `koshi kill-session [NAME_OR_ID]` | End that session, or the only running one |
| `koshi list-tabs [--session <NAME_OR_ID>]` | List tab ids, names, and owning sessions |
| `koshi list-panes [--session <NAME_OR_ID>]` | List pane, tab, floating pane, and session ids, names and folders, and why each pane waits |
| `koshi list-clients [--session <NAME_OR_ID>]` | List client ids, numbers, labels, and owning sessions |
| `koshi inspect session <NAME_OR_ID>` | Show one session's full record |
| `koshi inspect tab <NAME_OR_ID>` | Show one tab's full record |
| `koshi inspect pane <PANE_ID>` | Show one pane's full record |
| `koshi inspect client <CLIENT_ID>` | Show one client's full record |

Every list and inspect command accepts `--format table` or `--format json`.
Table is the default.

Both formats print the same text for an id, a time, and a state:

- An id prints in the form a target flag takes: `pane-0192f0c1-…`, so a
  `--pane` flag takes the `pane_id` that `--format json` prints.
- A time prints as RFC 3339 UTC text, rounded down to the whole second:
  `2025-01-01T00:00:00Z`. A year before 0 or after 9999 prints with a sign
  and at least five digits: `-00001-12-31T23:59:59Z`, `+10000-01-01T00:00:00Z`.
- A state prints as the word the table prints: `running`, `host`,
  `not running`. A client's input mode prints as its keymap name, such as
  `normal` or `pane-placement`.

In a table, an absent value prints as `-` and a list of ids prints as its
count. In JSON, an absent value is `null`, a list of ids is the whole list,
and a size, a rectangle, or a cell is an object of numbers:
`"viewport_size": {"column_count": 120, "row_count": 40}`. `koshi inspect
client --format json` writes `pane_area` as `null` for no report,
`"starving"`, or a size object, `origin` as `"local"` or `"remote"`, and
`terminal_focus` as `"focused"`, `"unfocused"` or `"unreported"`. The table
prints the same two words in the `origin` and `terminal_focus` rows.

`koshi list-clients` and `koshi inspect client` print each client's `number`
and `label` after its id. No two clients attached to one session have the
same number. The session gives each new client the lowest number from `1` up
that no attached client holds. Example: if clients `1` and `3` are attached,
the next client gets `2`, and the client after it gets `4`. If a terminal
reconnects with its saved view, it gets its old number and its old label back
while no attached client holds each one. Example: `bob-2` drops and dials
again after `bob` has left, and it is still `bob-2`. Clients of two different sessions can have the same
number. The label is the name the session gave the client at attach:

1. A client of the account that runs the session, on this machine, is `host`.
2. A client on another machine is the identity of the grant whose token it
   used, such as `bob`, cleaned as
   [Letting one device in with a code](#letting-one-device-in-with-a-code) describes.
3. Every other client gets a generated name, such as `C-swift-otter`. A
   client whose grant identity cleans to nothing gets one too.

If an attached client already holds the label, the new client gets `-2`, then
`-3`, and so on: a second terminal of the session's account is `host-2`. Two
labels that differ only in characters that show no glyph, such as the zero
width space U+200B, count as the same label. Example: with `bob` attached, a
client whose grant identity is `bob` followed by U+200B gets that identity
followed by `-2`, which shows as `bob-2`.
`--format json` writes the same values: `"client_number": 2` and
`"label": "bob"`.

```text
id                                           number  label  session  session_name
client-0192f7d0-6c1e-7a51-9d4e-000000000001  1       host   …        work
client-0192f7d0-6c1e-7a51-9d4e-000000000002  2       bob    …        work
```

`koshi list-panes` lists the tiled panes of each session in tab order, then
its floating panes in the order they were created, each floating pane's panes
in layout order. The `name` and `folder` columns give the pane's
[name and folder](koshi.md#pane-name-and-folder); `--format json` writes
`"name"` and `"folder"`, and `koshi inspect pane` prints the same two. The
`floating_pane` column names the floating pane that holds the pane, as
`floating-pane-<uuid>`. Every pane of one floating pane prints the same id. A
floating pane prints `-` in the `tab` and `tab_name` columns, and a tiled pane
prints `-` in the `floating_pane` column. `--format json` writes
`"floating_pane_id"`, with `null` for a tiled pane, and `"tab_id": null` and
`"tab_name": null` for a floating pane. `koshi inspect pane` prints the same
`tab` and `floating_pane` fields. A floating pane that docks into a tab and
floats again is a new floating pane with a new id. No flag takes a floating pane
id. A `--pane` flag finds a floating pane's session from outside koshi too:
`koshi close-pane --pane pane-…` closes that pane inside its floating pane.

The `attention` column names the most important reason a pane waits for a
person: `bell`, `notify`, `command-finished`, `program-blocked`,
`program-done` or `program-failed` ([koshi.md](koshi.md#attention)). A pane that waits for
nobody prints `-`. `--format json` writes `"attention": null` for that pane,
and else the same kind with the time of the first signal:
`"attention": {"reason_kind": "notify", "raised_at": "2025-01-01T00:00:00Z"}`.

The `program_status` column prints the pane's root program status record, the
record a program reports with `OSC 7501` and no `id`: its state, then its
blocked kind, its progress and its app name when the record holds them, such
as `working 40% cargo`, `blocked question codex` or `done`. A pane with no
root record prints `-`. `--format json` writes `"program_status": null` for
that pane, and else
`"program_status": {"program_status_state": "blocked", "blocked_kind": "question", "progress_percent": null, "app_name": "codex"}`.
The listing never prints a record's title or message.

Example: `htop` and `top` share one floating pane, `vim` and `codex` are
tiled, `htop` rang a bell, and `codex` waits for an answer.

```text
id      name   folder      tab    tab_name  floating_pane       session    session_name  attention        program_status
pane-…  vim    ~/code/api  tab-…  editor    -                   session-…  work          -                -
pane-…  codex  ~/code/api  tab-…  editor    -                   session-…  work          program-blocked  blocked question codex
pane-…  htop   ~           -      -         floating-pane-01a…  session-…  work          bell             -
pane-…  top    ~           -      -         floating-pane-01a…  session-…  work          -                -
```

`koshi list-sessions` names each session's machine in its `server` column:
`local` for a session on this machine, else the saved server it runs on. Its
`owner` column names the user id of another user whose folder of the shared
directory advertises the session, such as `1001`, and `-` for every other
session. `--format json` carries the same value as `owner_user_id`, and `null`
for every other session. Its `started_by` column names the device that started
the session from another machine, and `-` for every other session. A bare
`koshi list-sessions` sweeps every saved server and appends what answered;
`koshi list-sessions --remote <server>` lists that one server's sessions alone.
A server whose connection failed, and a server that did not answer in time,
are named on standard error and their sessions are left out. On macOS, a local
session whose process runs but accepts no connection is named the same way, for
example `koshi: session session-3f2a1c94-8e7b-4d15-9a02-6c5138ef7b40 did not
answer: IPC unavailable: process 5000 runs but accepts no connection`.

Up to 16 sessions on this machine are asked at the same time, and the listing
stops waiting for them 5 seconds after it starts. A session that has not answered by
then is named on standard error and left out. So is a session that is
restarting into a new build, for example `koshi: session
session-3f2a1c94-8e7b-4d15-9a02-6c5138ef7b40 did not answer: IPC unavailable:
session session-3f2a1c94-8e7b-4d15-9a02-6c5138ef7b40 is restarting; ask again
in a moment`. The sessions that answered still print, and the command exits 4.

If a directory that holds sessions cannot be read, standard error names it,
for example `koshi: some sessions were not asked: /tmp/koshi/1002 could not be
read: Input/output error (os error 5)`. The command then exits 4. This applies
to your own runtime directory and to the shared directory of other users'
sessions. A folder that another user closed to you, such as one at mode `0700`,
is not a failure: it holds no session that you can reach. The shared directory
is not read past 65,536 entries or 256 user folders. One that holds more is
named the same way, for example `koshi: some sessions were not asked:
/tmp/koshi could not be read: it holds more than 256 user folders`, and only
the sessions read before the limit are listed.

`kill-session` takes the session id, `<user id>/<session id>`, or its exact
generated name; an id goes straight to that session with no lookup. With no
argument, it works only when exactly one session is running. An unknown name or
id exits 3, and the refusal of a name lists the sessions that run: `koshi:
session ghost is not running. Running sessions: amber-fox, blue-owl`.

`kill-session` ends a session of yours whatever koshi version it runs:

1. Koshi lists every process that runs under the session process. Then it
   sends the session a request to end. The session has 5 seconds to take the
   request, and 5 seconds more to answer it.
2. If the session quits, koshi ends each listed process that still runs. An
   example is a `sleep 600 &` that a pane shell started in a process group of
   its own. Koshi prints `the session quit; koshi ended 1 process it left
   running`. On Windows, the session's panes run under a process of their
   own. In step 1, koshi also lists that process and every process under it.
   When the session quits, these processes have 2 seconds to end. Then koshi
   ends each one that still runs. If the process that holds the panes still
   runs, koshi also ends every process under it at that moment.
3. If the session does not quit, koshi ends the session process and every
   process under it. This includes a session that runs a koshi version this
   one cannot talk to, and a session that does not answer. Koshi prints, for
   example, `the session did not quit (IPC unavailable: the session did not
   answer in time); koshi ended its process 5000 and 3 processes under it`.

The count that koshi prints holds only the processes that koshi ended. A
process that ends before koshi ends it is not counted. For example, on
Windows, a pane runs `ping`, and the process that holds the panes ends with
`ping` within the 2 seconds: koshi ends nothing and prints nothing. On
Windows, a listed process that ends with the process that holds its pane,
after koshi ended that process, is counted.

On Linux and macOS, koshi sends each process `SIGHUP`, `SIGTERM` and
`SIGCONT`, and `SIGKILL` once 2 seconds pass if the process still runs. On Windows,
koshi ends each process at once, and also ends the process that holds the
session's panes.

Koshi ends a process only when it runs as you and started under the session
process, and no process between the two runs as another user. For example, a
pane runs a `root` process that starts `vim` as you: koshi leaves `vim`
running. On Linux and macOS, a process under the session process can also be
one that runs in the POSIX session of a pane. A POSIX session is the set of
processes that share one terminal, and a process stays in it after its parent
ends. For example, a script in a pane starts `sleep 600 &` and ends: the
`sleep` gets a new parent, and koshi still ends it. If the new parent is
process 1, or another process that the session process runs under, its user
does not matter. On Linux and macOS, koshi does not end a process that a
closed pane left running. For example, a pane shell starts `nohup sleep 600 &`
and exits, and the pane closes: koshi leaves that `sleep` running. On Windows,
a program that a pane starts is in a job of the process that holds the panes.
It ends when that process ends, also after its pane closed.

Koshi never ends another koshi process, such as a router or a session
that a pane started, or a process under one. Koshi ends the session process
only when that process runs the `koshi` program and started before the session
wrote its endpoint file. If koshi cannot confirm this, the session does not
quit, and a process with that id runs, the command exits 1. It names the
process and the command that ends it, for example `koshi cannot confirm that
process 5000 is session-…, and leaves it running. If it is, end it with: kill
5000`. While it runs, `kill-session`
ignores Ctrl+C and a terminal that closes.

A session that another user started gets the request to end alone. If that
session does not answer, the command exits 4.

`koshi join` run outside koshi opens that session in this terminal. Run inside a
koshi pane, it moves this terminal to the named session instead. The terminal
joins that session first, and shows it at its first frame. Until then the screen
shows the session you are in, and your keys go to it. A move that takes more
than half a second says so in a notification. A move to another session while
one runs takes its place. To stay, run `koshi join` with the session that is on
the screen, or open it in the session list: the move is cancelled. `koshi detach` ends the move too. If the
session cannot be joined, or does not show a frame within 30 seconds, you stay
where you are and a warning says why, reason first, such as `The session did not
answer within 30 seconds. You are still in this session, and session work did
not open. To see the sessions that run, press Alt+o.` The last sentence names the
next step that fits the failure. The [session list](keybinding.md#session-list) moves the
terminal too, and asks no question. An upload, a download or a
question that the left session still had is named in a warning on the new screen.

`koshi join --remote desk [SESSION]` run inside a koshi pane moves this terminal
to a session of the saved server `desk`. The terminal first asks you, with
`Allow` and `Deny`, and connects to nothing before `Allow`. The question
names the pane, its session and the server. Answer it in the notification center
with `y` or `n`, or click the answer. One such question waits at a time, and
after `Deny` the terminal says once that it stays, and asks no further one until
it detaches or moves. The
server is looked up in the saved servers of the terminal, and the command in the
pane answers the same for every name. If the terminal has no server of that name,
a warning on its screen says so. With no `SESSION`, the terminal moves to the
only session of the server. With no
argument it lists the sessions running for this user and the sessions on every
saved server that answered, numbers them, and reads your answer. A session that
another user of this machine started shows as `<user id>/<session id>`, and a
session on a saved server carries `(remote: <server>)`:

```text
koshi join
1) amber-fox session-3f2a…
2) quiet-heron session-91c4… (remote: work)
attach to which session? [1-2]
```

A listing of exactly one session, on this machine, is attached without asking.
Every other listing asks, one session on a saved server included, whose prompt
reads `attach to which session? [1]`.

`detach` leaves the session running with its panes untouched. Bare `koshi
detach` works only inside a koshi pane and detaches that terminal. Outside one,
name the target: `koshi detach session-3f2a…` takes a client id, a session id,
`<user id>/<session id>`, or a session name. `--all` detaches every terminal of
one session. A terminal that has not come back since its session restarted is
refused with `client <id> is reconnecting`. `--all` is refused the same way
while one terminal of the session has not come back, and detaches none.

A session left with no terminal keeps running unless `auto-close-session` is on
in `koshi.kdl`, which ends it once the last terminal leaves.

## Panes

| Command | Main flags | Result |
|---|---|---|
| `koshi new-pane` | `--direction`, `--stacked`, `--floating`, `--pane`, `--tab`, `--session`, `--client` | Open a shell pane |
| `koshi run -- <COMMAND>...` | Same placement flags as `new-pane` | Open a pane running the command |
| `koshi close-pane` | `--pane`, `--force`, `--all` | Close a pane, or with `--all` every pane of its floating pane |
| `koshi resize-pane` | `--direction`, `--size`, `--pane`, `--client` | Move one border up to a signed cell count |
| `koshi move-pane` | `--direction` and `--pane`, or `--pane`, `--x`, `--y` and `--client` | Swap a pane with its visible neighbor in its tab or floating pane in one step, or move a floating pane |
| `koshi place-pane` | `--pane`, `--tab` and `--direction` or `--stack-onto`, `--client` | Insert a pane at one side of a tab's tiled layout, or into a stack |
| `koshi undock-pane` | `--pane`, `--x`, `--y`, `--client` | Float a tiled pane, or move a pane out of its floating pane, where it is drawn |
| `koshi dock-pane` | `--pane`, `--tab` and `--direction` or `--stack-onto`, `--all`, `--client` | Put a pane of a floating pane, or with `--all` every pane of it, into a tab's tiled layout |
| `koshi pin-pane`, `koshi unpin-pane` | `--pane`, `--client` | Pin or unpin a floating pane on one screen |
| `koshi minimize-pane`, `koshi restore-pane` | `--pane` or `--all`, `--client` | Minimize or restore floating panes on one screen |
| `koshi scroll-pane` | `--lines`, `--pane`, `--client` | Scroll one client's view of a pane by signed line count |
| `koshi focus-pane` | `--pane`, `--next-floating` or `--previous-floating`, `--client` | Focus a pane |
| `koshi toggle-pane-fullscreen` | `--client <CLIENT_ID>` | Toggle the focused pane's fullscreen view |
| `koshi input "<TEXT>"` | `--pane`, `--no-enter` | Type text; Enter follows unless held back |

Directions: `right`, `down`, `left`, `up`. A positive resize grows toward the
direction; a negative resize shrinks from that side. A pane at the tab edge on
that side moves its opposite border the same way instead. The border moves up
to `--size` cells, as far as minimum sizes allow. In a tab of two 40-column
panes, `resize-pane --direction left --size 100` on the right pane grows it by
36 columns, and the left pane keeps its 4-column minimum. A border that cannot
move one cell is refused, and nothing changes:

```text
koshi: below minimum size
  pane-0192f0c1-… cannot grow left here: the pane next to it has no room to give.
```

The pane that gives the cells has no room to give when it is at its minimum
size or hidden for lack of room. A shrink is refused as `<pane> cannot shrink
from the left here: it has no room to give`. A border that the layout holds in
place is refused as `invalid in the current state`, with `<pane> cannot grow
left here: the layout holds this border in place`. The layout holds a border
in two cases: the pane that takes the cells holds its minimum size with cells a
third pane lends it; or the pane that takes the cells is hidden for lack of
room. A resize moves a pane off the `preferred` size a profile gives it: in an
80-column tab whose left pane has `preferred 20`, `resize-pane --direction
right --size 5` on the left pane moves the border from column 20 to column 25.

Inside a floating pane, `resize-pane` moves a border between two of its panes,
as in a tab of the same size. A pane with no border on that side moves the
floating pane's edge instead, and so does every resize while the client zooms
a pane of that floating pane; the zoom stays. Example: in floating pane
`[vim | htop]`, `resize-pane --direction left --pane <htop>` moves the border
between the two panes, and `resize-pane --direction right --pane <htop>` makes
the floating pane wider.

When a floating pane's edge moves, `--client` names the client whose view
keeps the edge opposite the moved border in place. With no `--client`, the
[acting client](#the-client-a-command-acts-for) does. A floating pane grows only up to that
client's pane area edge on the moved side: a 40-column pane at column 20 of 80
columns, grown right by 30, becomes 60 columns wide. A pane that client pinned
keeps its pinned cell. A border that moves inside a tab or a floating pane
ends the fullscreen view there of the client `--client` names. Outside koshi without `--pane` or `--client`, it
ends the fullscreen view of the session's only attached client, as that
client's own key does. A positive `scroll-pane --lines` moves toward history.

`focus-pane --pane` on a tiled pane in another tab moves the client onto that
tab, then focuses the pane, in one command. The pane needs room in that tab at
the size the tab takes with the client on it. If it has no room, the command
fails with `Pane is suppressed. There is not enough space to show it.`, and the
client stays on its tab. If the client has that tab zoomed, the zoom moves onto
the pane. Example: terminal `client-1a2b…` views tab `main`, and pane
`pane-7f…` runs in tab `agents`. `koshi focus-pane --pane pane-7f… --client
client-1a2b…` moves `client-1a2b…` onto `agents` with `pane-7f…` focused. Every
other terminal stays on its tab.

`focus-pane --pane` also takes a floating pane, minimized or not. That pane
then shows above the client's other floating panes and takes the client's keys.
A client that cannot draw floating panes refuses it with `<pane> cannot be
drawn on this client`. `scroll-pane --pane` and `move-pane --direction` on a
pane inside a floating pane that the client minimized are refused with `<pane>
is minimized. Restore it first.`.

Without `--pane`, `close-pane`, `resize-pane`, `scroll-pane` and `input` act on
one pane. Inside a koshi pane, the command acts on that pane. Outside koshi, the
command acts on the pane that takes the client's keys: its focused floating
pane, else its focused pane in its tab.

A pane inside a floating pane takes every pane command as a pane of a tab of
the same size takes it. `new-pane` splits it or stacks onto it inside the
floating pane, and the floating pane keeps its size; a split with no room is
refused with `not enough space for a new pane in this floating pane
(<cols>x<rows>)`. A tiled split with no room names every terminal whose own
area is too small: `not enough space for a new pane in this terminal
(<cols>x<rows>)` for the terminal that sent the command, and `not enough space
for a new pane in the terminal of client <number> (<label>, <cols>x<rows>)` for
each other one. `close-pane` closes the one
pane, and the floating pane closes with its last pane. `close-pane --all`
closes every pane of the floating pane, and refuses a tiled pane with `<pane>
is not in a floating pane`. `move-pane --direction` and the
`core:focus-pane-left`, `-down`, `-up` and `-right` actions reach the panes of
the same floating pane only.
`toggle-pane-fullscreen` zooms the pane over the floating pane's box on one
client's screen.

Example: in floating pane `[htop]`, `koshi new-pane --direction right` gives
`[htop | zsh]` in the same box, and `koshi close-pane --all` then closes both.

Example: with a floating `htop` focused over a shell, `koshi close-pane` run
outside koshi closes `htop`, and the keys return to the shell.

Example: `koshi input --pane pane-… --no-enter "git status"` leaves
`git status` at that pane's prompt without running it.

Without `--pane` or `--tab`, `new-pane` and `run` split one pane. Inside a koshi
pane, they split that pane. Outside koshi, they split the pane that takes the
keys of the client `--client` names, else of the session's only attached
client. With several attached clients and no `--client`, the command fails
with `several clients are attached; pass --pane <pane-id> or --tab <name-or-id>
or --client <client-id>`. `new-pane --floating` names `--client <client-id>`
alone.

The client that `--client` names shows and focuses the new pane. If that client
views another tab, it moves onto the tab of the new pane first. Without
`--client`, the [acting client](#the-client-a-command-acts-for) of a command that
runs in a koshi pane does this. Outside koshi
without `--client`, `--pane` or `--tab`, the session's only attached client
focuses the new pane, as its own key does. Outside koshi with `--pane` or
`--tab` and no `--client`, the new pane takes no client's focus on a tab that a
client already views. On a tab that no client views, the session's only
attached client moves onto the tab and focuses the new pane.

Example: terminal `client-1a2b…` views tab `logs`, and terminal `client-3c4d…`
views tab `build`. `koshi new-pane --direction right --client client-3c4d…`,
typed outside koshi, splits the pane that `client-3c4d…` focuses in `build`.
`client-3c4d…` then focuses the new pane, and `client-1a2b…` stays on `logs`.

### Keys and the pane your screen shows

Keys, pastes and keybindings go only to the pane that takes your input on the
screen you see. Another client can close that pane, `koshi focus-pane --client
<id>` can move your focus, and the program in the pane can exit. If one of
these moves your input after your screen last showed it, koshi drops what you
typed against the old screen. It shows the warning `Keys not sent: your view
changed as you typed. Type them again.`, and drops that follow each other show
as one warning with a count. A keybinding typed against the old screen does not
run, and shows `<action>: your view changed as you typed`, such as
`core:close-pane: your view changed as you typed`. A move that your own keys or
clicks make drops nothing.

koshi judges each key and paste against the newest screen that koshi wrote to
your terminal before it read the key. A paste that arrives in several pieces
is judged against the screen of its first piece. A keybinding of several keys,
such as `<C-p> x`, is judged against the screen of its first key. koshi never
waits for your terminal to answer. A key that koshi reads after it wrote the
new screen goes to the new pane, also when you typed it before your terminal
drew that screen, or before you noticed the change.

Example: you type `ls` in pane 3, and another client closes pane 3 before your
screen shows the change. Your input moves to pane 4, and the `ls` is dropped.
After your screen shows pane 4 taking your input, the next key you type goes
to pane 4.

### Floating panes

`koshi new-pane --floating` and `koshi run --floating -- <COMMAND>...` open a
pane that floats above the tiled panes and belongs to no tab. The client that
`--client` names, else the [acting client](#the-client-a-command-acts-for), shows
it and gives it its input. Every other client holds it
minimized. A client that cannot draw floating panes also holds it minimized,
and its input stays where it was: its pane area is smaller than `5x5`, or its
tab shows `Terminal too small — enlarge window` in place of every pane.

- `--cols` and `--rows` set its size: a cell count such as `80`, or a percent
  of the pane area such as `60%`. Each needs the other. Without them the pane
  takes 60% of each axis. A percent and the cut count the smallest pane area
  of the clients that show the floating pane, and of every attached client
  while none shows it. A client that can move its view counts only while each of
  those clients can
  ([Pane sizes with several terminals](#pane-sizes-with-several-terminals)).
  Each axis is cut to 90% of that pane area, rounded down:
  `--cols 100% --rows 100%` on an `80x22` pane area gives `72x19`. A client with
  a pane area smaller than `5x5` does not count. Example: a `120x42` terminal
  shows a `60%` floating pane and an `80x24` terminal holds it minimized: the
  floating pane is `72x24`. Once the `80x24` terminal shows it too, it is
  `48x13`, and it fits inside both. The size counts the whole box: the titlebar
  strip on its top row, then the pane with its border and its title in the top
  border. A `40x12` box gives the program `38x9` cells.
- `--x` and `--y` set its top-left cell, counted from the top-left corner of
  the pane area. Each needs the other.
- `--pinned` pins it on the client that shows it.
- `--floating` is refused with `--direction`, `--stacked`, `--pane` and
  `--tab`.

Example: `koshi run --floating --cols 80 --rows 60% --x 4 --y 2 -- htop` opens
`htop` in a floating pane 80 columns wide and 60% of the pane area high, with
its top-left cell at column 4, row 2.

`koshi undock-pane` floats a tiled or stacked pane up where the client draws
it: the pane keeps its top-left cell and its size, each axis cut to 90% as
above. A stack member that the client draws collapsed, on its header, keeps
the top-left cell and the size it opens into in its stack. `--x` and `--y`
move its top-left cell. The client shows it and gives
it its input, unless it cannot draw floating panes, as above. Every other
client whose input is on the pane does the same, at the top-left cell where
that client draws the pane. Every other client holds it minimized. The other
panes of its tab fill the space it leaves. The last tiled pane of the
session's only tab is refused with `the last pane of the last tab cannot be
undocked; a session needs one tiled pane`, and a 13th floating pane with `a
session holds at most 12 floating panes`.

Example: tab `#1` holds `A | B` in an `80x22` pane area. `koshi undock-pane
--pane <B>` leaves `A` alone in the tab, and `B` floats at `(40, 0)` with the
size `40x19`. In an `80x22` tab that holds only the stack `[vim, htop]` with
`vim` open, `koshi undock-pane --pane <htop>` floats `htop` at `(0, 1)` with
the size `72x19`.

`koshi undock-pane` on a pane of a floating pane of 2 or more panes moves the
pane into a new floating pane, at the box where the client draws it, grown up
by one row for the titlebar strip. The floating pane it leaves keeps its other
panes and the size it asks for. A pane alone in its floating pane is refused
with `<pane-id> is already alone in its floating pane`. Example: the floating
pane `[vim | htop]` is drawn at `(16, 4)` with the size `48x13`. `koshi
undock-pane --pane <htop>` floats `htop` at `(40, 4)` with the size `24x13`,
and `[vim]` stays at the size `48x13`.

`koshi dock-pane` puts a pane of a floating pane into a tab's tiled layout.
Only that pane leaves its floating pane: a floating pane of 2 or more panes
keeps its other panes and the size it asks for. If its panes held it larger
than that size, it shrinks to the larger of that size and the room its other
panes need. `--tab` names the tab, and `--direction` the side of the whole tab where the pane
lands, `right` when omitted. Without `--tab`, the pane docks into the first
tab of this list:

1. The tab the `--client` client views.
2. The tab of the tiled pane the command runs in.
3. The tab the [acting client](#the-client-a-command-acts-for) views.

Example: tabs `one` and `two`, and one client that views
`two`. `koshi dock-pane` typed in a floating pane docks it into `two`.

`--stack-onto <PANE_ID>` puts the pane into the stack of that tiled pane as its
last member instead. A tiled pane in no stack forms a new stack with it. A
tiled pane moves to that place, as `place-pane` moves it. The client moves to
the destination tab, and the docked pane takes its input: every floating pane
the client shows is minimized. A tab with no room refuses with `tab <name> has
no room for another pane`. `koshi place-pane --stack-onto <PANE_ID>` puts any
pane, tiled or floating, into that stack.

A pane that `dock-pane` or `place-pane` moves takes along every other client
whose input is on it: that client moves to the pane's tab and keeps typing in
it, and every floating pane it shows is minimized. Every other client keeps
its tab, its input and its floating panes.

Each client shows open, in each stack, the member it focused last there. A
client that focused no member of a stack sees the stack's active member. A
pane that joins a stack opens for another client only when that client
focused it more recently than every other member of the stack. Example: two
clients view the stack `[vim, htop]`, one focused on `vim`, one on `htop`. The
first runs `koshi place-pane --pane <logs> --stack-onto <vim>`: it sees `logs`
open and focused, and the second still sees `htop`.

Example: tab `#1` holds `[S1, S2]` stacked, and `F` floats. `koshi dock-pane
--pane <F> --stack-onto <S2>` gives the stack `[S1, S2, F]`, with `F` open on
the screen of the client that docked it.

`koshi dock-pane --all` docks every pane of the floating pane that holds the
pane, as one subtree, and the floating pane leaves the session. The subtree
keeps its splits and its split weights. If no pane of the subtree, or of the
tab's row or column it docks into, is resized or has a minimum or a preferred
size, a subtree split in the direction of the dock joins that row or column,
and every pane keeps its exact share. Else the split stays nested, and each
resize keeps its cell count: `[vim | htop]` resized from `24/24` to `32/16`
docks into 40 columns as `28/12`. `--stack-onto` adds its panes to the stack
in layout order. The client,
and every other client whose input is on one of its panes, moves to the tab. A
client whose input was on a docked pane keeps that pane; the client, when its
input was on no docked pane, takes the pane it focused last in the floating
pane. Every client that moves, and every client that focuses a pane in the
tab, keeps the member it shows in each stack of the floating pane. Every
other client gets no focus in the tab, and sees each stack's own open member
when it opens the tab. With `--stack-onto`, a client that does not move keeps
its focus and the member it shows in the target stack. A tiled pane is refused with `<pane-id> is not in a floating pane`, and
a tab with no room with `tab <name> has no room for <n> more panes`. Example:
tab `#1` holds `A | B` in an `80x22` pane area, and its only client views it.
`koshi dock-pane --all` typed in `vim` of the floating pane `[vim | htop]`
gives `A | B | vim | htop`, each pane 20 columns wide.

`koshi move-pane --pane <PANE_ID> --x <COLUMN> --y <ROW>` moves a floating pane
on one client's screen. A pinned pane is refused with `<pane> is pinned. Unpin
it to move it.`. `koshi move-pane --direction` on a pane inside a floating pane
swaps it with its neighbor there.

`pin-pane`, `unpin-pane`, `minimize-pane` and `restore-pane` change one
client's screen. Without `--pane`, they act on the pane they run in, or from
outside koshi on the client's focused floating pane. `minimize-pane --all`
minimizes every floating pane the client shows. `restore-pane --all` restores
every floating pane the client minimized, and focuses the last one.

Example: terminals `client-1a2b…` and `client-3c4d…` both show `htop` floating.
`koshi minimize-pane --all --client client-3c4d…` minimizes it on
`client-3c4d…` alone.

`koshi focus-pane --next-floating` shows and focuses the floating pane after
the focused one, in the order the floating panes were created, and wraps
past the last to the first. `--previous-floating` goes the other way. With no
floating pane in the session, both are refused with `the session holds no
floating pane`.

## Tabs

| Command | Main flags | Result |
|---|---|---|
| `koshi new-tab` | `--session <NAME_OR_ID>`, `--client <CLIENT_ID>` | Open a tab with one shell pane |
| `koshi close-tab` | `--tab <NAME_OR_ID>`, `--session <NAME_OR_ID>`, `--force` | Close a tab |
| `koshi next-tab` | `--client` | Focus the next tab |
| `koshi previous-tab` | `--client` | Focus the previous tab |
| `koshi focus-tab` | `--index` or `--tab <NAME_OR_ID>`, optional `--client` | Focus one tab |
| `koshi move-tab` | `--index`, optional `--tab <NAME_OR_ID>` | Move one tab to a zero-based index |

`--index` counts from 0. An index past the last tab is refused, and the command
exits 1. The error names the session and the indexes it takes. Example: session
`work` has 3 tabs. `koshi focus-tab --index 9` and `koshi move-tab --index 9`
both print `no target matched`, then ``Session `work` has 3 tabs. --index takes
0 to 2.``.

A tab on the tab bar shows its number, then the title and the folder of the pane
that your terminal has in that tab, such as ` 2 vim ~/api `. That is the pane
you last focused there, else the first pane of the tab. When the tabs do not
fit, koshi leaves out the folders, then cuts the titles down to 8 cells, then
scrolls the bar. A `●` marks a tab with a pane that waits for you, also beside
the `◀` or `▶` of a side that hides such a tab. The generated name of a tab, such
as `swift-otter`, shows when the pointer is on the tab and in
`koshi list-tabs`. Commands take the generated name.

`--client` on `new-tab` names the terminal that switches onto the new tab.
Without it, the [acting client](#the-client-a-command-acts-for) switches.

Example: terminals `client-1a2b…` and `client-3c4d…` both watch session
`amber-fox`. `koshi new-tab --client client-3c4d…` opens a tab and moves
`client-3c4d…` onto it; `client-1a2b…` keeps the tab it was on.

## Input lock

| Command | Result |
|---|---|
| `koshi lock [--client <CLIENT_ID>]` | Send keys straight to the pane |
| `koshi unlock [--client <CLIENT_ID>]` | Restore koshi shortcuts |
| `koshi toggle-lock [--client <CLIENT_ID>]` | Toggle locked input |

## Actions and shortcuts

| Command | Result |
|---|---|
| `koshi actions list [--format table\|json]` | List supported actions |
| `koshi actions explain <ACTION> [--format table\|json]` | Explain one action |
| `koshi actions run <ACTION> [--client <CLIENT_ID>]` | Run one action as a key bound to it runs it |
| `koshi keys list [--mode <MODE>] [--scope default\|user] [--format table\|json]` | List effective shortcuts |
| `koshi keys describe "<KEY_SEQUENCE>"` | Explain one shortcut, or each shortcut it starts |
| `koshi keys conflicts` | Report clashes, dead shortcuts, and warnings |
| `koshi keys validate <PATH>` | Check a shortcut file without applying it |

`actions list` prints the `cli_invocation` column (`cli_invocation` in JSON):
the command that runs the action from a shell. An action whose command needs
arguments names its own verb, such as `koshi focus-tab` for `core:focus-tab`.
Every other action names `koshi actions run`, such as `koshi actions run
core:toggle-notification-center`.

`actions run` takes a bare name (`next-tab`) or a full name
(`core:next-tab`), and runs that action in a running session, as a key bound
to it runs it:

- An action that sends the session a command sends the same command. `koshi
  actions run next-tab` focuses the next tab, as `koshi next-tab` does.
  `--client` names the client the command acts for. `koshi actions run quit
  --client client-3c4d…` detaches `client-3c4d…`, and the session keeps
  running.
- An action that changes one client's own screen, such as
  `core:toggle-notification-center`, runs in that client. The session sends the
  request to the client, and the command exits 0 once the client ran the
  action. If the Client does not answer within 5 seconds, the command prints
  `invalid in the current state`, then `client <id> did not answer within 5 s.
  The action runs if that client reads the request.`, and exits 1.
- An action that applies only in one input mode is refused in every other mode,
  and changes nothing. In normal mode, `koshi actions run
  select-pane-target-left` prints `invalid in the current state`, then
  `core:select-pane-target-left runs only in pane-placement mode, and the
  client is in normal mode.`, and exits 1. An action that closes a mode that is
  not open exits 0 and changes nothing.
- The session list actions, such as `core:toggle-session-list`, run from
  `actions run` only in a session of this machine and of your account.
  Elsewhere `koshi actions run toggle-session-list` prints `command not
  permitted`, then `core:toggle-session-list shows the servers of this
  terminal. It runs only from this terminal's own keys in this session.`, and
  exits 1.
- The notification center actions `core:toggle-notification-center`,
  `core:close-notification-center`, `core:clear-notifications`,
  `core:undo-notification-clear`, `core:select-newer-notification`,
  `core:select-older-notification`, `core:dismiss-selected-notification` and
  `core:open-selected-notification` also run from `actions run` only in a
  session of this machine and of your account. Elsewhere `koshi actions run
  toggle-notification-center` prints `command not permitted`, then
  `core:toggle-notification-center shows the questions and notices of this
  terminal. It runs only from this terminal's own keys in this session.`, and
  exits 1.
- `core:open-selected-session-list-row` and `core:start-session-from-list` move
  the terminal. The client refuses them from `actions run` in every mode.
- `core:upload-clipboard-image`, `core:upload-pasted-files` and
  `core:save-selected-download` read or write files on the client's machine.
  The client refuses them from `actions run` in every mode, and only its own
  keys and clicks run them: `koshi actions run upload-clipboard-image` prints
  `command not permitted`, then `core:upload-clipboard-image reads or writes
  files on this machine. It runs only from this terminal's own keys.`, and
  exits 1.
- `core:accept-selected-question`, `core:deny-selected-question`,
  `core:deny-selected-download`, `core:paste-pasted-text`, `core:send-enter`
  and `core:cancel-enter` answer a question for the person at the client. The
  client refuses them from `actions run` in every mode: `koshi actions run
  accept-selected-question` prints `command not permitted`, then
  `core:accept-selected-question answers a question for the person at this
  terminal. It runs only from this terminal's own keys.`, and exits 1.
- An action whose command needs arguments exits 2 and names the verb that
  takes them: `koshi actions run focus-tab` prints `koshi: invalid arguments:
  core:focus-tab takes arguments; run koshi focus-tab`.
- A name that is not an action exits 2 with `unknown action: frob`, as
  `actions explain` does.

`actions run` takes `--remote`, as the other action verbs do.

`keys list --mode` takes the name of one built-in mode, such as `normal` or
`locked`. Another name exits 2 and lists the mode names. `--scope user` lists
the shortcuts in your `keybinding.kdl`. `--scope default` lists the built-in
shortcuts. It also lists each built-in shortcut that your file rebinds or
removes, with the source `defaults (unbound)`.

`keys describe` explains each row that `keys list` prints for the key, and for
each longer key that starts with it. For example, `koshi keys describe "<C-t>"`
explains `<C-t> n` (`core:new-tab`) and `<C-t> x` (`core:close-tab`).

The `continuous` field (`is_continuous` in JSON) is `true` when the action
repeats from its prefix: after the shortcut fires, its prefix stays open, and
the last key alone fires the action again (`keybinding.md`, *Repeating keys*).
For example, `koshi keys describe "<C-p> <Left>"` explains
`core:focus-pane-left` with `continuous: true`, and `<C-p> <Left> <Left>`
focuses left twice.

If your `keybinding.kdl` rebinds or removes a built-in shortcut, `keys
describe` also explains that built-in shortcut, with the source
`defaults (unbound)`. Its `displaced_by` field names what replaced it:
`user bind` or `user remove`. For example, with `remove "<A-f>"` in the
`normal` block, `koshi keys describe "<A-f>"` explains
`core:toggle-pane-fullscreen` with `displaced_by: user remove`, and exits 0.
Each other shortcut shows `displaced_by: -` in a table and `null` in JSON. A
key that has no row and starts none exits 2.

`keys conflicts` checks the `keybinding.kdl` in the config directory, and
`keys validate` checks the file at `PATH`. Each one checks the file the way a
client checks its own `keybinding.kdl` when it attaches. Each one prints the
whole answer, then exits 0 when a client applies the file and 2 when a client
refuses it. A client refuses a file that it cannot read, a file that does not
parse, and a file with a `fatal` finding. It then uses the built-in shortcuts.

For example, a `keybinding.kdl` that holds `version 3` on line 1 and
`unlock_alternative "<A-u>"` on line 2 makes `koshi keys conflicts` print this
answer and exit 2:

```text
file: ignored (line 2, column 1: unknown key `unlock_alternative`; did you mean `unlock-alternative`?)
verdict: reject
```

With no `keybinding.kdl`, `koshi keys conflicts` prints `verdict: apply` and
exits 0.

## Remote access

| Command | Result |
|---|---|
| `koshi invite [NAME] [--session <SESSION>] [--expires <DURATION>] [--qr]` | Print one code that lets one device in |
| `koshi invite [NAME] --tailscale <DEVICE> [--session <SESSION>] [--expires <DURATION>]` | Let one device of your tailnet in, with no code |
| `koshi invite --cancel` | Cancel every invite that no device has used |
| `koshi invite --list [--session <SESSION>] [--format table\|json]` | List the grants this machine has made |
| `koshi invite --revoke <NAME> [--session <SESSION>]` | Stop the access that a name has |
| `koshi join --invite [--remote <ADDRESS>]` | Take a code, save the machine that made it, and open its sessions |
| `koshi join --remote <SERVER> [SESSION]` | Open a session on the saved server `SERVER` names, or on a device of your tailnet that invited this one |
| `koshi list-sessions --remote <SERVER>` | List the sessions on that server. `list-tabs`, `list-panes`, `list-clients` and `inspect` take `--remote` too |
| `koshi detach <ID> --remote <SERVER>` | Detach a client of that server |
| `koshi kill-session [SESSION] --remote <SERVER>` | End a session on that server |
| `koshi server-version --remote <SERVER>` | List the koshi build that each koshi server of that machine runs |
| `koshi remote list [--format table\|json]` | List the servers this machine has saved |
| `koshi remote edit <SERVER>` | Change one saved server's name or addresses |
| `koshi remote forget <SERVER>` | Drop one saved server |
| `koshi forward [-L <SPEC>]... [-R <SPEC>]... --remote <SERVER>` | Forward ports between this machine and the saved server while the command runs |
| `koshi forward [-L <SPEC>]... [-R <SPEC>]...` | In a pane: ask the terminal that last typed there to carry each forward |
| `koshi forward open <PORT\|URL\|PANE_ID> [--remote <SERVER>]` | Forward one port of the server to the same port of this machine |
| `koshi forward list [--remote <SERVER>]` | List the forwards |
| `koshi forward close <FORWARD_ID>\|--all [--remote <SERVER>]` | End one forward, or all of them |
| `koshi forward ssh-agent --remote <SERVER>` | Share this terminal's ssh agent with panes on the saved server while the command runs |
| `koshi folder <SERVER> [--close\|--keep <FOLDER>]` | Show the files of a saved server under `~/koshi/<SERVER>`, unmount them, or copy the waiting edits into `<FOLDER>` |
| `koshi open <PATH or URL>... [--client <CLIENT_ID>]` | In a pane: open files, folders and links on the terminal that last typed there |
| `koshi paste` | In a pane: print the clipboard text of the terminal that last typed there |

`koshi invite` runs on the machine holding the sessions. The rest run on the
machine connecting to it.

Example: `desk` holds the sessions, and `laptop` connects to it.

1. On `desk`, run `koshi invite` and copy the code it prints.
2. On `laptop`, run `koshi join --invite` and paste the code. The sessions of
   `desk` open.
3. After that, `koshi join --remote desk` on `laptop` opens them again.

### Letting one device in with a code

```text
koshi invite
Anyone with this code can run anything you can on desk, also when no session runs there.
koshi-invite/1:Pw3…
On the other machine, run `koshi join --invite` and paste this code.
It works once, for 10 minutes. Cancel it with `koshi invite --cancel`.
The device then keeps access for 1d, or until `koshi invite --revoke` stops it. `koshi invite --list` names it.
For a device of your own, add `--expires never`: its access then has no end.
```

The code is one long word on standard output. Every other line is on standard
error, so `koshi invite | pbcopy` copies the code alone.

With `--qr`, koshi also draws the code as a QR code on standard error, below
the other lines. The camera of a phone reads it. The QR code holds the exact
text of the code and lets a device in as the code does. Show it to that device
only.

- On a terminal that shows pictures through the Kitty, iTerm2 or Sixel
  protocol, the QR code is a picture: black dots on white, three position
  marks with rounded corners and round centers, and the koshi logo in the middle. It holds the code
  at error correction level H, so a camera reads it through the logo. Its
  modules are 4 to 10 pixels, as large as the terminal holds with one row left
  for the cursor. koshi asks the terminal which protocol it shows and how large
  its cells are, and waits at most 300 ms for the answer.
- On every other terminal, in a tmux pane (`TMUX` is set), or when the
  picture does not fit at 4 pixels a module, the QR code is text, as the points
  below state.
- The text drawing is black on white by the 256-color indexes 16 and 231. The
  theme of the terminal does not change it. koshi keeps these colors when
  `NO_COLOR` is set. A camera needs dark modules on a light background. A
  terminal that shows 16 colors only can draw it in other colors.
- The text drawing needs one column for each module and one row for two modules.
  A code for one address needs a terminal of 49x26. The longest code needs
  121x62.
- If the terminal is smaller, koshi draws no part of the QR code, and one line
  names the size it needs, such as `no QR code: it needs a terminal of 49x26,
  and this one is 80x24. The code above still works.`
- If standard error is not a terminal, koshi draws no QR code, and one line says
  so.

The code holds the addresses of this machine, the port, the certificate
fingerprint, this machine's host name and a one-time secret. The one-time secret
opens no session. It only lets one device make its grant. This machine stores the
sha256 of the secret, and never the secret.

| Argument | Meaning |
|---|---|
| `NAME` | The name `koshi invite --list` shows for the device. Without it, koshi uses the host name of the device |
| `--session <SESSION>` | The one session the device reaches. Without it, the device reaches every session on this machine, the sessions started after it joined included |
| `--expires <DURATION>` | How long the device keeps access, counted from the moment it joins. The default is `24h` |

`--session` takes a session id or a display name of one of your own sessions. A
name that matches two running sessions is refused, and the error lists every
matching id. A session that another user of this machine started is not found and
exits 3, such as `koshi: session 1001/session-3f2a… is not running`.

`--expires` takes a count and one unit letter — `30s`, `15m`, `24h`, `7d` — or
the word `never`. The count is read as written, so `+1h` and `007h` are both
taken as the number they spell. Access lasts at most `36500d`, 100 years of 365
days. A longer length, such as `36501d`, is refused with `access lasts at most
36500d; use never for access that does not end`.

If a grant that still works already shows the name, the device gets a number, such
as `laptop-2`. A long name is cut first, so that the name and its number fit in 32
terminal cells. A host name keeps its ASCII letters, digits, `.`, `-` and `_`, up
to 32 characters, and each run of other characters becomes one `-`.

A code works once. It ends after 10 minutes by the clock of this machine, and
after 10 minutes of router run time at the latest when that clock moves back. A
code still works after the router restarts. At most 16 invites wait at once, those
for Tailscale devices included. The next `koshi invite` is refused and names
`koshi invite --cancel`.

`koshi invite --cancel` cancels every invite that no device has used, and prints
how many there were, such as `2 invites were cancelled.` The number includes
invites that ended unused. A device that joined keeps its access.

A device that joined has full access to every session it reaches. Typing into a
shell of one of those sessions acts as the user who runs the session, the same as
sitting at that machine and typing there. Give a code to somebody only when you
would give them that account.

A client of the device gets the name of its grant as its label in every session,
such as `laptop`. The label is the name with each run of spaces, tabs and line
breaks folded into one space. Control characters, text direction marks,
interlinear annotation marks, the noncharacters U+FFFE and U+FFFF, and tag
characters are removed. Spaces before the first shown character and after the last
shown character are removed. A shown character is a character with a glyph: the
zero width space U+200B, the zero width joiner U+200D, the byte order mark
U+FEFF, the Hangul filler U+3164 and the other Unicode default-ignorable
characters are not shown characters. The result is cut to 32 cells and 512
bytes. Example: the name `Bob<TAB>Smith` gives the label `Bob Smith`.

### Letting a Tailscale device in with no code

When both machines are in one tailnet, `koshi invite --tailscale` makes an invite
for one device by its name. Nobody copies a code:

```text
koshi invite --tailscale laptop
This invite is for laptop, a device of bob@example.com. It can run anything you can on desk, also when no session runs there.
On laptop, run `koshi join --remote desk` within 10 minutes. Cancel the invite with `koshi invite --cancel`.
The device then keeps access for 1d, or until `koshi invite --revoke` stops it. `koshi invite --list` names it.
For a device of your own, add `--expires never`: its access then has no end.
```

`DEVICE` is one of these:

- The machine name of a device with the same owner as this machine, such as
  `laptop`.
- The whole name of any device, such as `laptop.example-tailnet.ts.net`. A device
  of another owner, a device with a tag, and a machine name that several devices
  have need it.
- The Tailscale address of a device with the same owner as this machine, such as
  `100.101.102.104`.

`NAME`, `--session` and `--expires` work as for a code. Without `NAME`, the grant
takes the machine name of the device.

The device asks this machine for its invite over the network. This machine asks
its own Tailscale which device the connection comes from, and gives the invite to
the named device only. The connection must arrive at a Tailscale address of this
machine. A connection over the local network gets no invite. koshi runs `tailscale
status --json` once for the command, and once each time a device asks while an
invite for a Tailscale device waits or was used in the last 24 hours. With no such
invite, a device that asks starts no program.

The invite works once, and ends as a code does. A second `koshi invite
--tailscale` for the same device replaces the first one while no device used it.

The port must be open on a Tailscale address of this machine, or on every address,
such as `0.0.0.0:7654`. For another address, the command names the
`remote-listen` values that work, and makes no invite.

koshi finds the device before it asks about the port. When it finds none, the
port stays as it is and no invite is made:

| What is wrong | What the command prints |
|---|---|
| No device has that name | `` No Tailscale device is named laptop. `tailscale status` lists the devices. To let the device in with a code instead, run `koshi invite` `` |
| The device has another owner, or a tag | `` laptop (eve@example.com) and desk do not have the same owner in Tailscale. To let it in, give its whole name: `--tailscale laptop.other-tailnet.ts.net` `` |
| Several devices have that machine name | `` several Tailscale devices are named laptop. To let it in, give its whole name: `--tailscale laptop.example-tailnet.ts.net` or `--tailscale laptop.other-tailnet.ts.net` `` |
| The name is this machine | `desk is this machine` |
| Tailscale runs in userspace mode | `` Tailscale on desk runs in userspace mode, so koshi cannot see which device connects. To let the device in with a code instead, run `koshi invite` `` |

A Tailscale that is not installed, not connected, or gives no answer in 5 seconds
is named too, with the same way out.

On `laptop`, one command does the rest. It finds `desk` in the tailnet, takes the
invite, saves `desk` and opens its sessions
([Joining a Tailscale device](#joining-a-tailscale-device)).

### Seeing and stopping access

`koshi invite --list` lists every grant this machine has made. `koshi invite
--list --session quiet-lake` lists every grant that reaches the session
`quiet-lake`: the grants scoped to that session, and the grants that reach every
session on this machine.

| Column | Meaning |
|---|---|
| `identity` | The name of the device |
| `scope` | `host` when the grant reaches every session on this machine, else the id of the one session it reaches |
| `issued` | When the device joined |
| `expires` | When the grant stops working on its own |
| `last_used` | When the device last reached a session through this grant. The time is written to the store right after the connection opens |
| `revoked` | When `koshi invite --revoke` stopped the grant |

A time prints as RFC 3339 UTC text, such as `2025-01-01T00:00:00Z`, in the
table and in JSON. An absent value prints as `-` in a table and `null` in JSON.
`--format json` writes `scope` as `"host"` or the session id.

A grant that was revoked or ran out 30 days ago or longer no longer shows. The
next `koshi invite`, `koshi invite --revoke`, or admitted remote connection removes
it from the store. A grant revoked on 1 March shows until 31 March.

`koshi invite --revoke alice` stops every grant alice holds: the one that reaches
every session, and each one that reaches a single session. It ends the
connections those grants opened, at once, attached to a session or not. It also
ends every `koshi download` offer that waits for one of alice's terminals whose
link dropped ([Moving files](#moving-files)). A grant that runs out on its own
ends those offers too and stops a new connection from opening, but never
interrupts a terminal that is attached.

`koshi invite --revoke alice --session quiet-lake` stops the grant scoped to that
session. A host-wide grant reaches `quiet-lake` too, and no revoke stops a
host-wide grant for one session alone, so when alice holds one this asks before
it stops anything:

```text
alice also holds a host-wide grant, which reaches quiet-lake.
stopping the grant on quiet-lake alone leaves alice reaching it through the
host-wide one.
stopping both leaves alice reaching no session on this machine, not just
quiet-lake.
stop both the grant on that session and alice's host-wide grant? [y/N]
```

A yes stops both. A no stops neither and prints `nothing was revoked.`. Grants
alice holds on other sessions are untouched either way.

Two koshi programs never change the grants at the same time. A command waits up to
5 seconds while another koshi changes them, then stops with:

```text
Another koshi is changing the remote access tokens. Try again.
```

### The remote port

`koshi invite` opens the port that remote clients connect to before it makes a
code. The router reads the `remote-listen` line of `koshi.kdl` at that moment. When
there is no such line and no port is open, koshi asks one question first, with this
machine's host name in it:

```text
Let other machines connect to desk on port 7654? [Y/n]
```

Enter, `y` and `yes` open port 7654 on every IPv4 address of this machine. If
that port cannot be opened, koshi takes a free one and says so. The router then
adds the address as a `remote-listen` line at the end of `koshi.kdl`, so the port
opens again each time koshi starts:

```text
saved `remote-listen "0.0.0.0:7654"` in /home/user/.config/koshi/koshi.kdl, so the port opens each time koshi starts.
```

Any other answer, spaces included, leaves the port closed and makes no invite:

```text
koshi: the port stays closed. Run `koshi invite` to open it. No invite was made.
```

With no terminal to ask in, such as in a script, the port stays closed and the
message names the line to add to `koshi.kdl`. If the router cannot write that
file, the port stays open until the router ends, and the message names the reason
and the line to add.

If `koshi.kdl` names an address, the port opens on it with no question. If the
port is open on another address, it moves to the one the file names. No restart
is needed, and connections that are open stay open. A line with port 0, such as
`remote-listen "0.0.0.0:0"`, takes a free port, and an open port on that address
stays where it is. A port that closed because its address went away opens again on
the same port number. If another program holds that number, `koshi invite` takes a
free port.

If a port is open and the line is gone from `koshi.kdl`, the port stays open with
no question. The line is not written back, and the message names the line to add
and the command that closes the port. The router adds a line only when it opens or
moves a port, and never changes a line that is there.

If the line gives no IP address and port, or `koshi.kdl` cannot be read or
parsed, nothing opens and nothing moves. The message names the file and what is
wrong. A port that is open stays open, and the code is made for that port.

A router can read another `koshi.kdl` than the `koshi` command you run, because
it reads the file of the environment that started it. Only the router's file
gives the address of the port. A `remote-listen` line in the command's file does
nothing. When the two files differ, `koshi invite` names both on standard error,
before the question.
Two paths that lead to one file through a symbolic link count as one file. Two
hard links to one file count as two files: when koshi saves `koshi.kdl`, it
replaces the file under one name, and the other name keeps the old text. When
the paths differ and the file system does not say within 1 second where they
lead, they count as two files.
Example, for a router that reads `/home/user/.config/koshi/koshi.kdl` and a
command that runs with `XDG_CONFIG_HOME=/home/user/work`:

```text
koshi: the running router reads /home/user/.config/koshi/koshi.kdl, not /home/user/work/koshi/koshi.kdl, and only the router's file sets the remote port
```

A router with no session and no open port ends after 30 seconds, also while the
question waits. Your yes then starts a new router, which reads the file of your
command. If that is another file than the one koshi named, a second line says so:

```text
koshi: the running router now reads /home/user/work/koshi/koshi.kdl
```

To change the port, edit `remote-listen` in the router's file, then run `koshi
invite`. When you need no new code, run `koshi invite --cancel` after it, or
let the code end after 10 minutes.

A port the router cannot open prints the router's own reason, and whether
remote access is on:

```text
koshi: remote access stays off, and the port did not open: the remote listener could not open 192.0.2.20:7654: Address already in use (os error 48). Run `koshi invite` once that is fixed. No invite was made.
```

When a port that is open cannot move, it stays open where it was. The message
says `the port did not move` and names the address that is still open, and the
code is made for that address.

In one case the router closes the old port before it opens the new one: the port
number stays the same and the two addresses overlap, such as `0.0.0.0:7654` and
`127.0.0.1:7654`. If the new address then cannot be opened, the router opens the
old one again. If another program took the port in between, no port is open. The
message then says `the port did not open` and names both failures. Run `koshi
invite` again once the port is free.

When the line names one address, such as a Tailscale address, the port follows that
address while the router runs. If this machine does not have the address, the port
waits. It opens when the network that has the address turns on, and closes when that
network turns off. You run no command, and the port number stays the same. While the
address is absent, `koshi invite` prints:

```text
koshi: remote access is on, and the port did not open: 192.0.2.20 is not an address of this machine now. Turn on the network that has it. Run `koshi invite` once that is fixed. No invite was made.
```

Before a closed port opens by itself, the router reads `koshi.kdl` again. The port
opens only when the `remote-listen` line still names its address. When the line is
gone, names another address, or cannot be read, the port stays closed.

The router keeps running while the port is open or waits for its address, with no
session running too.

The `remote-listen` line decides the addresses in the code:

- `0.0.0.0:7654` gives each IPv4 address of this machine, and `[::]:7654` gives
  each IPv6 address. Both also give `<host name>.local`, such as `desk.local`.
  Koshi lists the addresses of each network interface that is up. It leaves out
  loopback and link-local addresses. A code holds at most 16 addresses. If some do
  not fit, a line says how many.
- One address of this machine gives that address.
- A loopback address or an IPv6 link-local address gives no code. The message says
  that no other machine can use one, and names a `remote-listen` value that works.
  The port opens, and a device that joined before still connects to it.

An IPv4-mapped IPv6 address counts as its IPv4 form: `[::ffff:192.0.2.20]:7654`
gives the same code as `192.0.2.20:7654`. If this machine has no network address,
koshi prints the reason, makes no code and exits 1.

### Joining with a code

`koshi join --invite` asks for the code and does not show it:

```text
koshi join --invite
Paste the code from `koshi invite`:
Saved desk. Opening its sessions.
```

Spaces and line breaks in a pasted code are dropped. A code never goes on the
command line, where the other accounts of the machine can read it: `koshi join
koshi-invite/1:Pw3…` is refused, and the refusal does not repeat the code. With
standard input that is not a terminal, the command reads the code from it, saves
the server, and names the command that opens its sessions:

```text
koshi join --invite < code.txt
Saved desk. Run `koshi join --remote desk` to open its sessions.
```

The server is saved under the host name in the code. If another saved server has
that name, the new one gets a number, and a line says so: `Another saved server is
named desk, so this one is desk-2.` A machine that is already saved keeps its name.
Once that machine lets this one in, the saved server gets the addresses of the code
too, and every other saved server with the same certificate becomes part of it with
its addresses, up to 16 in all. The other one is then no longer saved, and its name
no longer works. koshi says so before it connects:

```text
desk-home is the same machine as desk. Once desk lets this machine in, desk-home becomes part of desk and is no longer saved. Use desk in its place.
Saved desk. Run `koshi join --remote desk` to open its sessions.
```

A refused code changes no saved server. Each code keeps its own addresses until
that machine answers it. When it refuses one code and takes another, the saved
server gets no address that only the refused code has, except the one where that
machine answered.

`--remote <ADDRESS>` beside `--invite` gives one more address where that machine
answers, as `host:port`. Use it when none of the addresses in the code reaches the
machine, such as behind a router that forwards a port: `koshi join --invite
--remote desk.example.com:7654`.

The device makes its own lasting secret and gives that machine the sha256 of it.
No person sees or copies the secret. A device that
joins again with a new code gets a new secret, and its earlier grant ends.

If that machine does not answer, this one keeps the code. The next connection to
the server finishes the join, and so does `koshi join --invite` with the same code.
With another code, this machine keeps both, up to 16, and joins with the first one
that machine takes:

```text
koshi: IPC unavailable: desk could not be reached: 192.0.2.20:7654 timed out; desk.local:7654 timed out. check that the machine is up and that both machines share a network, a VPN or Tailscale, or that one address is public. if that machine runs a firewall, allow koshi in it
  this machine keeps the code: `koshi join --remote desk` finishes the join once desk answers. A code works for 10 minutes
```

Every refusal names the next step:

| Case | Message |
|---|---|
| The code was cancelled, or was never made there | ``desk does not know this code. Run `koshi invite` on desk again.`` |
| 10 minutes passed | ``this code ended. Run `koshi invite` on desk again.`` |
| Another device used it | ``phone used this code. Run `koshi invite` on desk again.`` |
| The access it gave was revoked or ran out | ``the access that this code gave has ended. Run `koshi invite` on desk again.`` |
| Your own machine made it | ``this code is from this machine; run `koshi join` to open its sessions`` |

A refused code removes a server that this code saved. A server that was saved
before keeps the secret it had.

If that machine already gave this one access and only its answer was lost, a
code that is unknown, ended or used by another device is not refused. The join
finishes, and this machine keeps that access.

### Joining a Tailscale device

After `koshi invite --tailscale laptop` on `desk`, run this on `laptop`:

```text
koshi join --remote desk
Saved desk. Opening its sessions.
```

`SERVER` is the machine name, the whole name or the Tailscale address of the
device, as for `--tailscale`. A port other than 7654 goes behind it:
`desk:41234`. `koshi invite --tailscale` prints the exact command.

koshi looks for `SERVER` in this order:

1. A saved server with that name or address. koshi does not run Tailscale.
2. A device of the tailnet. koshi runs `tailscale status --json` once. If a saved
   server has an address and the port of that device, koshi connects to that saved
   server, whatever its name is. An address of a code that still waits for its
   answer counts too, and koshi finishes that join.
3. If the device is not saved, koshi asks it for the invite. Then it joins as with a
   code. The server is saved under the machine name of the device.

A session can be named too: `koshi join --remote desk web` opens `web` after the
join. With no terminal, koshi saves the server and prints the command with the
session: ``Saved desk. Run `koshi join --remote desk web` to open that session.``

The join saves every address that `desk` gives. Later joins do not need Tailscale
when another saved address of `desk` answers.

When `desk` no longer lets `laptop` in, for example because the access ran out,
run `koshi invite --tailscale laptop` on `desk` again. The same `koshi join --remote
desk` then takes the new invite. `desk` must present the certificate that
`laptop` saved. If no invite waits, the message gives both reasons:

```text
koshi: the server 100.101.102.103:7654 did not admit the connection: the token expired, was revoked, or was never granted on that machine. `koshi invite --list` on that machine shows when each grant expires or was revoked. To get access again, run `koshi invite` there, then `koshi join --invite` on this machine
  desk has no invite for laptop. Run `koshi invite --tailscale laptop` on desk, then `koshi join --remote desk` here.
```

koshi asks for a new invite only when `desk` refuses the access of `laptop`. If
`desk` is full, or cannot check the access, the message says so, and `laptop` keeps
the access that it has:

```text
koshi: this server holds as many remote connections as it can; try again when one of them ends (server 100.101.102.103:7654)
```

`desk` holds at most 128 remote connections, and at most 32 of them for one
invite. Attach, transfer, forward, file service and waiting connections all
count. A connection over the 32 of its invite gets this message, and `laptop`
keeps the access that it has:

```text
koshi: this server holds 32 remote connections for this invite; try again when one of them ends (server 100.101.102.103:7654)
```

Only `koshi join` takes an invite. Every other command with `--remote` needs a
saved server.

The first connection to a device that is not saved has no saved certificate to
compare. koshi sends no secret on it, and closes it with nothing sent when it does
not leave from a Tailscale address of this machine. The code must name the
certificate that the device presented. Every later connection compares the saved
certificate.

| Case | Message |
|---|---|
| No saved server and no device has that name | `` No saved server and no Tailscale device is named desk. Run `koshi remote list` or `tailscale status`. `` |
| The device has another owner, or a tag | `` desk (eve@example.com) and this machine do not have the same owner in Tailscale. To join it, give its whole name: `koshi join --remote desk.other-tailnet.ts.net` `` |
| The name is this machine | `` laptop is this machine. Run `koshi join` to open its sessions. `` |
| Tailscale is not connected | `` desk is not saved, and Tailscale is not running. To join with a code instead, run `koshi invite` on that machine, then `koshi join --invite` on this one `` |
| No invite waits for this machine | `` desk has no invite for laptop. Run `koshi invite --tailscale laptop` on desk, then `koshi join --remote desk` here. `` |
| This machine used the invite, and has no saved secret of it | `` laptop used its invite already. To join again, run `koshi invite --tailscale laptop` on desk. If that use was not yours, `koshi invite --list` on desk names the device, and `koshi invite --revoke` stops its access `` |
| `desk` runs an older koshi | `the koshi on desk cannot read the request for an invite: it runs an older release than this koshi 0.8.0. update koshi on desk` |

When Tailscale is not installed, a server that is not saved gets the refusal below.

### Connecting to another machine

`--remote` names a saved server, by its name or by one of its addresses.
Everything after that — how a session is named, how a missing name is resolved,
what is refused — runs against that machine unchanged:

```text
koshi join --remote work web
```

`koshi join --remote` draws one line on standard error while it connects,
when standard error is a terminal. The line reads `connecting to work…` while
the TCP connection and the TLS handshake run, `authenticating…` while the
server checks the secret, and `attaching…` while the session joins this
terminal. Each text replaces the one before it, and the line is erased when
the attach ends.

The first join to a saved server shows a notification with `Allow` and `Deny`:

```text
Let work act on this machine? It can open links and files, forward its ports, and ask for your clipboard and ssh agent. Change it later in koshi.kdl.
```

The session is usable while the question waits. The answer goes into
`koshi.kdl` on this machine
([koshi.md](koshi.md#the-question-at-the-first-join)).

A server that is not saved is refused, and nothing is dialled. `koshi join` first
looks for it [in the tailnet](#joining-a-tailscale-device):

```text
koshi: invalid arguments: laptop.local:7654 is not saved. Run `koshi invite` on that machine, then `koshi join --invite` on this one.
```

Both machines speak TLS 1.3 only, and a peer that offers
TLS 1.2 alone is refused during the handshake. The key exchange is
`X25519MLKEM768` only: X25519 combined with ML-KEM-768, a post-quantum key
exchange. A peer that offers only `X25519` is refused during the handshake:
``desk.local:7654 refused koshi's TLS key exchange. koshi connects only with the X25519MLKEM768 key exchange, and every koshi server offers it. check that desk.local:7654 is an address of that machine, with the port that `koshi doctor` prints there``.

The fingerprint is the sha256 of the server's certificate, written as `sha256:`
followed by 64 lowercase hex characters. A code carries it, `koshi remote list`
prints it, and `koshi doctor` prints it on the machine that serves. koshi compares
the fingerprint during the TLS handshake, before the secret is sent. If the server
presents another certificate, the connection is refused, the secret is not sent,
and the refusal names the address and both fingerprints:

```text
koshi: IPC unavailable: the certificate laptop.local:7654 presented is not the expected one: expected sha256:3f6a0c2e9b8d4f17a5c3e1d0b9f8a7c6d5e4f3a2b1c0d9e8f7a6b5c4d3e2f1a0, presented sha256:0b1c2d3e4f5a6b7c8d9e0f1a2b3c4d5e6f7a8b9c0d1e2f3a4b5c6d7e8f9a0b1c. the secret was not sent. if that machine was installed again, run `koshi remote forget work` here and `koshi invite` there, then `koshi join --invite` here
```

A serving machine closes a connection before its TLS handshake finishes when
its koshi restarts or stops, when 64 other connections wait to present a
secret, and when the address the connection comes from opened 10 connections
in 60 seconds that were not admitted. Every address of one IPv6 /64 network
counts as one address. When a connection arrives while 64 wait, the machine
closes the oldest waiting connection of the address that holds the most of
them, and the new connection waits in its place. A connection of a koshi release that
speaks no common remote protocol version counts apart: the machine closes the
address after more than 60 of them in 60 seconds. For such a connection, koshi
reads no secret. When a secret is accepted, its
connection leaves that count, and so does every connection from that address
that sent nothing, such as the ones a server with several addresses does not
use. The connection leaves the count too when the machine accepts the secret
and then refuses the connection, because it holds as many remote connections as
it can, because it holds 32 for the same invite, or because its koshi is about
to restart. A connection that presented a
wrong secret stays counted for the 60 seconds. The connecting side cannot tell
these cases apart, nor tell them from another program on that port that closes the
connection. The refusal names all of them:

```text
koshi: IPC unavailable: the connection to laptop.local:7654 closed during the TLS handshake. a koshi server closes a connection this way when it restarts or stops, when 64 others wait to present a secret and the address it comes from holds the most of them, and when the address it comes from opened, in 60 seconds, 10 that were not admitted or more than 60 from another koshi release with no valid secret. dial again in 60 seconds. if it keeps happening, run `koshi doctor` on that machine to check that koshi serves that port
```

The store lives on the connecting machine and is readable only by its owner.
`koshi remote list` prints the name, addresses, fingerprint and last-used time of
each saved server, and when the access to it ends. It never prints a secret. A
server whose join waits for its answer reads `join not finished` in the
`last_used` column. The `access_ends` column holds the time on the clock of this
machine, `never` for access with no end, or `-` when no connection has opened with
the saved secret. With `--format json`, `server_addresses` is an array of strings,
`access_ends_at` holds the text of the `access_ends` column or `null`, and
`is_join_pending` is `true` for a server whose join waits. A saved server with no
name prints `-`, and every message names it by its first address.

A server holds 1 to 16 addresses, such as one for the home network and one for a
VPN. Each connection to a saved server starts with the address that answered last
time. The next address starts when an address fails, or when it has not
answered within 250 milliseconds. With more than five addresses that wait is
shorter, so every address starts within 1 second. The connection uses the first
address that presents the saved certificate, and closes the others. Only that
address gets the secret. When no address answers, the error names each address
with its reason:

```text
koshi: IPC unavailable: work could not be reached: 192.0.2.20:7654 timed out; 100.101.102.103:7654 refused the connection. check that the machine is up and that both machines share a network, a VPN or Tailscale, or that one address is public. if that machine runs a firewall, allow koshi in it. run `koshi invite` on that machine if remote access is not enabled there
```

`koshi remote edit <SERVER>` asks for the name and the addresses, with the saved
values in brackets. An empty answer keeps the value in brackets. The addresses
typed replace every address in brackets. It then dials the server once to check
that one address presents the saved certificate and admits the saved secret:

```text
$ koshi remote edit work
press Enter to keep the value in brackets. Ctrl-C stops without saving.
name [work]:
addresses, separated by commas [laptop.local:7654]: 192.0.2.20:7654, 100.101.102.103:7654
checking 192.0.2.20:7654, 100.101.102.103:7654 …
100.101.102.103:7654 answered.
updated work at 192.0.2.20:7654, 100.101.102.103:7654.
```

With one address, the `answered` line is left out. A server whose join waits for
its answer is not dialled, and the join still waits. An address that the answer
leaves out leaves its waiting codes too, so the join does not bring it back. An
address given twice, a 17th address, and an address that is not `host:port` are
refused, and the question is asked again. Two machines can have the same address on
two networks, such as `192.168.1.10:7654` at home and at the office. An address of
another saved server is refused only when that server has the same certificate or
none.

If the server does not pass the check, the last question is whether to save the
change anyway:

```text
checking laptop.local:7655 …
koshi: IPC unavailable: laptop.local:7655 refused the connection: nothing is listening on that port. if remote access is not enabled on that machine, run `koshi invite` there to open the port
save the change anyway? [y/N]: y
updated work at laptop.local:7655.
```

Answering anything else prints `nothing was saved.` and writes nothing.

An answer with the shape of a secret is never printed back. The shape of a secret
is 64 lowercase hex characters, with or without spaces around them. Of the other
refused answers, only three are printed back: a name with the `host:port` shape, a
name or an address that another saved server already holds, and an address
given twice. A name with the shape of a secret is refused:

```text
name: f00df00df00df00df00df00df00df00df00df00df00df00df00df00df00df00d
koshi: invalid arguments: a saved name must not be 64 hex characters, the shape of a secret. Pick a plain name.
name:
```

A secret given where a saved server is named, at `--remote` or as the `SERVER`
of `koshi remote edit` or `forget`, is refused when no saved server answers to it,
and the refusal does not repeat it either:

```text
koshi: invalid arguments: No saved server is named by the 64 hex characters given, the shape of a secret, and a secret is never given here. Run `koshi remote list`.
```

A name with the shape of a secret that koshi 0.5.0 saved is dropped by the
first command that opens the saved servers. The server stays saved: `koshi
remote list` prints `-` for its name, and every message names it by its
first address.

Nothing is written until every answer has settled. Ctrl-C at any question, and
input that ends before an answer arrives, leave the saved server unchanged.

The store is read again at the moment the record is written, and the read and
the write are held against every other `koshi` by a lock on
`remote/servers.lock` beside the store. A server another `koshi` saved while
the questions were open is still saved, and a name or an address that another
record took meanwhile is refused with nothing written. Every command that
changes a saved server takes that lock, `koshi join` included, which stamps the
record it dialled. A lock another `koshi` still holds after five seconds reads
as `koshi: IPC unavailable: Another koshi is changing the saved servers. Try
again.`. The operating system releases the lock if the `koshi` holding it dies.
The lock is never held while a question waits for an answer.

An edit reads the record it changes again at that same moment. A record whose
name, addresses, secret or fingerprint another `koshi` changed while the
questions were open is refused, and the older values are not written:

```text
koshi: invalid arguments: work changed while the questions were open, so nothing was saved; run `koshi remote edit work` again
```

The added time, the last-used time and the address that answered last are not
compared. Another `koshi` that only dialled this server does not stop the edit.
The edit carries the added time that the record on disk holds. When the check
did not pass, it carries the other two as well.

A saved server that holds no certificate fingerprint is never dialled. The sweep that a bare `koshi list-sessions` and a bare
`koshi join` make over every saved server leaves it out, and names it on one
stderr line:

```text
koshi: desk holds no certificate fingerprint, so it is not dialled. Run `koshi invite` on that machine, then `koshi join --invite` on this one.
```

`--remote desk` is refused with the same sentence. A code of a machine at one of
its addresses gives it the fingerprint, and it keeps its name.

Bare `koshi join` lists the sessions on every reachable saved server beside
this machine's own, each row naming the server it belongs to. The remote check
waits two seconds in total, not two seconds per server. A server not heard from
inside that wait is left out, and one line names it:

```text
koshi: work did not answer. Its sessions are not listed.
```

A server whose connection fails inside that wait is left out too. Its line
carries the sentence that `koshi join --remote work` prints for the same
failure, which names what to do. The failure can be a refusal, a certificate
that is not the expected one, a port where nothing listens, or a connection
closed during the TLS handshake:

```text
koshi: work: the server 192.0.2.10:7654 did not admit the connection: the token expired, was revoked, or was never granted on that machine. `koshi invite --list` on that machine shows when each grant expires or was revoked. To get access again, run `koshi invite` there, then `koshi join --invite` on this machine. Its sessions are not listed.
```

The serving machine sends the same refusal for each of these causes, and the
sentence names every one. A serving machine that runs koshi 0.5.0 or older
sends a refusal that does not say whether it read the request. For that
machine the sentence also names koshi 0.3.0 and 0.4.0, which cannot read it,
and ends with `if that machine runs koshi 0.3.0 or 0.4.0, update koshi there`.

A machine that runs koshi 0.3.0 or 0.4.0 cannot read what this koshi answers, and
refuses the saved secret in its own words. A new secret does not help. Update koshi
on that machine.

These commands take `--remote`:

- bare `koshi` and `koshi --headless`, which start a session;
- `join`, `download`, `upload` and `forward`;
- the listings `list-sessions`, `list-tabs`, `list-panes`, `list-clients` and
  `inspect`;
- `detach`, `kill-session` and `server-version`;
- the action verbs: the verbs that open, close, resize, focus, and type into
  panes and tabs, and the lock verbs.

Every other verb, such as `koshi invite --remote work`, is refused:

```text
koshi: invalid arguments: --remote works with `join`, the `list-*` commands, `inspect`, `detach`, `kill-session`, `server-version`, `download`, `upload`, `forward`, the action verbs, and alone to start a session, such as `koshi --remote <server>`
```

`koshi doctor` checks the machine it runs on, and the refusal says so:

```text
koshi: invalid arguments: `koshi doctor` checks the machine it runs on; to check another machine, run it there
```

A listing, `detach`, `kill-session`, `server-version` and an action verb send
one request over one connection. The server finds the session, the tab, the pane
or the client by the rules of a command typed there, runs the command, and
answers. The number of its sessions adds no round trip. On a link of 180 ms the
command takes about 3 round trips: 0.6 seconds.

Every id that a refusal asks for is in a listing that takes the same
`--remote`:

```text
koshi detach --remote work
koshi: invalid arguments: koshi detach --remote needs an id; `koshi list-clients --remote work` prints them
```

A failure on the server prints the text of that machine after the server's name,
and the command exits with the code it has there:

```text
koshi close-tab --session ghost --remote work
koshi: work: session ghost is not running. Running sessions: amber-fox, blue-owl
```

An invite with `--session` gives a device one session. With that access, each
command reaches that session alone. A command that names another session, or a
tab, a pane or a client of one, gets the answer for a session that does not run.
`server-version` then prints the row of that session, with no row for the
router.

If the connection ends after the request left and before its answer came, the
command is not sent again. A command that changes something says that it can have
run, and exits 4:

```text
koshi: IPC unavailable: work gave no answer (ipc peer disconnected). The command may have run there, so check before you run it again.
```

`--remote` takes a session id or name. A session named `<user id>/<session id>`
is a session in the shared directory of this machine, and `--remote` refuses it
with exit code 2 before it dials anything, such as `koshi: invalid arguments:
--remote takes a session id or name, not `1001/session-3f2a…`, which names a
folder of this machine's shared directory`.

### Which machine a terminal is on, and when its access ends

On a session of a saved server, the tab bar starts with the name of the server:
` desk / quiet-lake `. On a session of this machine it starts with the session
name alone. A server with no name shows its first address. A server name longer
than 24 cells ends in `…`. When both names take more than half of the space that the
row has left of its buttons, the server name stands alone: in 40 columns the bar
starts with ` desk `.

The server says how long the access still lasts each time a terminal connects. One
card warns when a tenth of that access is left. Access of 24 hours warns 2 hours
and 24 minutes before its end, and access with no end never warns:

```text
Access to desk ends in 2h 24m. After that, a lost link does not come back. To keep access, run `koshi invite` on desk, then `koshi join --invite` here. `koshi invite --expires never` gives access with no end.
```

A terminal that is connected when its access ends keeps working until its link
drops. Then `desk` refuses it. From the end on, `desk` starts nothing new for
it: a new forward, a dropped file and a download are refused, and the forwards
that started before the end keep working. The new code replaces the old access, and a connected
terminal moves to it on its own. The card counts the time on this machine, so the
clocks of the two machines can differ. With access to one session, the card names
`koshi invite --session quiet-lake`.

A revoke is not an end of this kind: `koshi invite --revoke` closes the connection
at once, with no card.

### Inviting from a pane

Inside a koshi pane, the session paints that pane to every client viewing its tab,
a client on another machine included. `koshi invite` prints a code that lets a
device in, so every form of it, run inside a koshi pane, is refused while any
client is attached to that pane's session from another machine:

```text
koshi: command not permitted
  someone is attached to this session from another machine, and they see this
  pane. Run `koshi invite` from a terminal outside koshi.
```

The command asks that one session who is attached to it. It asks before it
resolves `--session` and before it asks the router anything. A session that cannot
answer is refused the same way, and the refusal carries the failure it hit:

```text
koshi: command not permitted
  this session could not say who is attached to it, so whether anyone sees
  this pane from another machine is unknown: <reason>. Run `koshi invite` from
  a terminal outside koshi.
```

A session answer that does not decode, such as a client row with no
`origin`, is a session that cannot answer, and the second refusal names the
decode failure.

Both refusals exit 1 and print nothing on standard output. No grant is revoked or
listed, no code is made or cancelled, and the token store is neither read nor
written.

`KOSHI` in the environment is what marks a koshi pane. A run outside every koshi
pane always reaches the router, whoever is attached to whatever session. To invite
while somebody is attached to your pane's session from another machine, run the
command from a terminal outside koshi, or detach them first.

### Forwarding a port

A forward lets a program on one machine reach a port of the other one.
`koshi forward -L 5173 --remote desk` in a shell of your laptop makes
`http://localhost:5173` of the laptop reach port 5173 of `desk`. The command
prints one line per forward and keeps running:

```text
localhost:5173 → desk
```

`-L` listens on this machine and connects from the server. `-R` listens on the
server and connects from this machine. You may give several of each. A `<SPEC>`
reads as ssh reads it:

| `<SPEC>` | Listens on | Connects to |
|---|---|---|
| `5173` | `localhost:5173` | `localhost:5173` |
| `3000:5173` | `localhost:3000` | `localhost:5173` |
| `8080:db.example.com:80` | `localhost:8080` | `db.example.com:80`, as the other machine finds it |
| `0.0.0.0:3000:localhost:5173` | port 3000 of each address of the machine, so other machines reach it | `localhost:5173` |
| `0:5173` | a free port, which the printed line names | `localhost:5173` |
| `/tmp/docker.sock:/var/run/docker.sock` | the Unix socket `/tmp/docker.sock` | `/var/run/docker.sock` |
| `\\.\pipe\app:5173` | a named pipe, on Windows | `localhost:5173` |

The access that `koshi forward` uses must open the whole server. When the
connection drops, the command dials again and each forward stays. Ctrl+C,
`kill` and a terminal that closes end the command and its forwards. If
`koshi forward close` ends the last forward of the command, the command prints
`koshi forward: every forward of this command ended` and ends. If the server no
longer admits the secret, as after `koshi invite --revoke`, the command prints
the refusal, ends its forwards, and dials no more. The forwards
of a machine that is gone, such as one that lost its power, read `away` in the
list. They end after 24 hours, or when the same machine starts them again.

`koshi forward open` forwards one port to the same port of this machine. It takes
a port, a link such as `http://localhost:5173/app`, or a pane id from
`koshi list-panes`. For a pane, it forwards the port that a program in the pane
listens on. If the pane listens on several, the command names them and forwards
none.

A link that a pane asks to open, or that you Ctrl+click, forwards the
`localhost` port it names when nothing forwards it yet. If that port is in use
on this machine, the forward listens on one of the 19 ports after it, and the
link opens with that port. A port inside a query value of the link, such as a
`redirect_uri`, keeps its number.

`koshi forward list` prints one line per forward: its id, `active` or `away`, and
its two ends. `koshi forward close 3` ends forward 3, and `koshi forward close
--all` ends every one that you may end:

```text
3  active  localhost:5173 → localhost:5173
4  active  0.0.0.0:3000 → localhost:3000  open to other machines
```

`koshi forward -L` does not take a port that another program holds. The message
names the machine that holds it:

```text
koshi: localhost:5173 is in use on this machine. To listen on another port, run `koshi forward -L 5174:5173`.
```

A terminal can forward each port by itself that a program in a pane listens on:
set `auto-forward-ports #true` for the server
([koshi.md](koshi.md#remote-server)).

### Forwarding a port from a pane

In a pane of a session on another machine, `koshi forward` asks the terminal
that last typed in the pane to carry each forward. `-L` listens on the machine of
that terminal and connects to the session machine. `-R` listens on the session
machine and connects to the machine of that terminal. Example:
`koshi forward -L 5173` lets the browser of that terminal open
`http://localhost:5173`.

The `remote-server` block of that terminal must have `allow-remote-actions
#true` ([koshi.md](koshi.md#remote-server)). The terminal then decides for each
forward:

| Forward | What the terminal does |
|---|---|
| `-L` on a loopback address, such as `-L 5173` | starts it |
| `-L` on another address, such as `-L 0.0.0.0:5173` | asks, with `Allow once` and `Deny` |
| `-L` on a Unix socket or a named pipe | asks, with `Allow once` and `Deny` |
| `-R` to a port that `allow-forward-targets` lists | starts it |
| `-R` to another port, such as `-R 3000` | asks, with `Allow once`, `Always` and `Deny` |
| `-R` to the ssh agent of its machine | refuses it; for a Unix socket, after you allow it |
| `-R` to another Unix socket or named pipe | asks, with `Allow once` and `Deny` |

The question names the pane, the server and the exact target. `Allow once` starts
this forward alone. `Always` starts it and adds the target to
`allow-forward-targets` in the `koshi.kdl` of that terminal. `Deny`, 30 seconds
with no answer, and a dropped connection refuse the forward, and the command
prints why:

```text
koshi: laptop did not start the forward: the person at that terminal denied the forward
```

`laptop` is the name of the terminal that got the request. When its port is in
use, the message reads `laptop did not start the forward: localhost:5173 is in
use on that machine. To listen on another port, run `koshi forward -L
5174:5173`.`

A forward never connects to the ssh agent. The agent is the socket or pipe that
`SSH_AUTH_SOCK` names, and every other one that answers as an ssh agent does,
such as the ones of 1Password and Secretive. The terminal sends nothing to a
socket or a pipe before you allow its forward:

1. It asks you about the socket or the pipe.
2. After `Allow once`, it asks the socket for its list of keys. It reads the
   first 5 bytes of the answer and waits 1 second at most.
3. If the socket answers as an ssh agent does, the forward is refused. If it
   answers something else or closes the connection, the forward starts.
4. If no answer arrives, a second question ends with
   `koshi could not tell whether this is an ssh agent`. After `Allow once` on
   that question, the terminal asks the socket again. The forward starts unless
   the socket answers as an ssh agent does.

`koshi forward` in the pane waits for both questions. An agent behind a TCP port
is not checked. To share the agent, run `koshi forward ssh-agent` as the next
section describes. A forward to a socket connects to the path that its symbolic
links lead to when you run the command, and the question shows that path. A
socket path that the terminal cannot read, a socket in a session folder, and the
ssh agent are refused after you allow the forward. A path that the terminal
cannot read shows in the question as the pane gave it. The pane gets the same
question whether or not the path exists on your machine.

When `allow-remote-actions` turns off, the terminal ends every forward that panes
started, and the open connections close.

### Sharing your ssh agent

Run `koshi forward ssh-agent --remote desk` on the terminal that holds the ssh
agent. The viewer's `remote-server "desk"` block must have
`allow-remote-actions #true`. While the command runs, each connection to a
pane's `SSH_AUTH_SOCK` on `desk` connects to the agent of this terminal. A pane
on `desk` uses this terminal's agent with no question while the command runs.
A connection that uses the running command alone ends when the command stops.
A connection whose variable `share-sockets` lists stays open. The viewer checks
the command every 250 ms. The command prints `this machine's ssh agent is
shared with desk while this command runs` and stays running until Ctrl+C, `kill`
or the close of its terminal ends it.

The viewer config of `desk` can share the agent without the command. Put
`share-sockets "SSH_AUTH_SOCK"` in the `remote-server "desk"` block of
[`koshi.kdl`](koshi.md#remote-server), with `allow-remote-actions #true`. With
neither the command nor the setting, the session asks `pane …a1b2 on desk asks
to use your ssh agent (SSH_AUTH_SOCK).` on the receiving terminal. The first
connection waits for `Allow once`, `Always for desk` or `Deny`. `Always for
desk` writes the variable into `share-sockets` for that server; a failed write
posts `share-sockets was not saved: <detail>` and leaves the config unchanged.
[`koshi.kdl`](koshi.md#viewer-socket-variables) describes the fixed path that
panes see and the refusal a denied connection gets. No key bytes leave this
terminal. Each new connection selects the agent of the pane's last typist;
existing connections keep their selected agent.

The command needs a saved server. With no server saved as `desk`, it is refused
with ``koshi: invalid arguments: No saved server is named desk. Run `koshi
remote list`. ``.

### Copies made in a pane

With `pane-clipboard-writes { allow #true }`, the default, in the `koshi.kdl`
of the machine holding the session, a copy that a program in a pane makes
reaches the clipboard of the terminal that made it:

- an `OSC 52` copy goes to the terminal of the pane's operator. The operator
  is the terminal whose key, pasted text, mouse button press or key-binding
  write last reached the pane. A wheel turn and a pointer move do not count.
  With no operator, the copy goes to the only terminal attached to the
  session. With several attached terminals and no operator, no terminal gets
  it;
- on Linux and macOS, a copy made with `pbcopy`, `xclip`, `xsel` or `wl-copy`
  goes to that same terminal, on this machine or on another one. The real tool
  also runs with the same arguments and input, so a program in the pane gets
  the text it just wrote.

Example: `printf hi | xclip -selection clipboard` in a pane where you typed
last puts `hi` on your laptop's clipboard. Another terminal that watches the
pane keeps its clipboard. `allow #false` turns copies off, and a clipboard tool
then changes only the clipboard of the session's machine.

When your laptop is a Mac, koshi writes the Mac's clipboard itself, and a terminal
app that blocks `OSC 52` does not block the copy. `pane-clipboard-writes
{ allow #false }` in the `koshi.kdl` of the session's machine turns these copies
off for every terminal. `allow-clipboard-writes #false` in the `remote-server
"desk"` block of your laptop turns off the copies of that server
([koshi.md](koshi.md#remote-server)).
[`koshi.kdl`](koshi.md#pane-clipboard-writes) lists every copy it covers and
every copy it does not.

### Reads made in a pane

`koshi paste` in a pane prints the clipboard text of the pane's receiving
terminal. It fails with `koshi paste needs a koshi pane` outside a pane. The
session finds the receiving terminal with the same rules as `koshi open` in
[Opening files and links](#opening-files-and-links).

The receiving terminal reads its clipboard only after you allow the read. When
its clipboard holds the text that the session last copied to it, it answers
without a question. Otherwise it shows an `Allow once` or `Deny` question for
the pane. The question waits 30 seconds, and the whole request has 90 seconds.
The question goes when the program that asked ends.

A read through the `pbpaste`, `wl-paste`, `xclip -o` or `xsel -o` stand-in uses
`koshi paste`. A read through a stand-in succeeds only for the clipboard
selection. When the receiving terminal refuses the read, is gone, does not
answer in time, or cannot read its clipboard, the stand-in prints the text of
the last copy in the pane's session instead, when that copy was UTF-8 text to
the clipboard and fits in one reply. The session keeps that text only in
memory and drops it on a restart. `koshi paste` itself prints the refusal and
exits with code 1. For other refusals, the stand-in prints the refusal with
the tool name and exits with code 1. It does not run the real tool.

Example: `xclip -o` in a pane where you typed last prints your laptop's
clipboard text after you choose `Allow once`. If the laptop is closed, `xclip
-o` prints the text of the last copy in the session. `xclip -o -selection
primary` prints `the receiving terminal cannot read the requested selection`
and exits with code 1.

### Moving files

Three verbs copy files and folders between two machines. The
[`file-transfer`](koshi.md#file-transfer) block of `koshi.kdl` sets where the
copies land and when koshi asks first.

`koshi download <path>...` in a pane offers files of the machine that holds
the session to one terminal attached to that session. That terminal saves the
copies in its download folder. Each saved file carries the download mark of the
OS ([koshi.md](koshi.md#file-transfer)).

1. Each path must be a file or a folder. A relative path starts in the
   folder the command runs in.
2. `--client <id>` names the terminal that receives. Without it, the
   terminal that last typed in the pane receives. Keys, pasted text, and a
   key binding that writes to the pane count as typing. A mouse report or a
   scroll does not count. Example: alice typed `make` in pane 3 and bob only
   scrolled it: the download goes to alice. If no terminal typed in the pane,
   the only terminal that can receive receives.
3. A terminal of the account that runs the session gets no copy. The verb
   prints `report.pdf is already on this machine: /home/user/report.pdf`
   and exits 0.
4. The terminal that receives asks first: `desk sends report.pdf (2.1 MB) to
   /home/user/Downloads`, with Save and Deny
   ([keybinding.md](keybinding.md)). While it asks, the verb prints
   `waiting for alice (laptop) to accept report.pdf` on standard error when
   standard error is a terminal.
5. The verb prints one line per saved entry,
   `saved as report.pdf in the download folder of alice (laptop)`, and
   exits 0. A deny prints `alice (laptop) denied report.pdf` and exits
   1.
6. If the link of the receiving terminal drops, the verb prints
   `alice (laptop) disconnected; waiting for it to join again` on standard
   error, and the offer waits for that terminal. When it joins again, the
   verb prints `alice (laptop) joined again`, the terminal asks again, and a
   copy that had started continues from the bytes it holds. If the terminal
   leaves the session, does not join again within 24 hours, or its grant
   expires or is revoked (`koshi invite --revoke`), the verb prints
   `alice (laptop) left the session before report.pdf was saved` and exits 1.

`koshi download <path>...` outside every pane needs `--remote`.

`koshi download --remote <server> <remote path>... [--to <folder>]
[--replace]` copies files and folders of the server into this machine's
download folder, or into `--to`. It runs in any shell. Each saved file carries
the download mark of the OS ([koshi.md](koshi.md#file-transfer)).

1. A relative remote path starts in the home folder of the account that runs
   the server's sessions. A path that ends in no name, such as `.` or
   `docs/..`, is refused before the request: `docs/.. ends in no file or
   folder name. Name the file or folder itself, such as docs/report.pdf.`.
   Each top-level entry that the server lists carries the last name of its
   path, or the numbered name of a repeated one. A list with any other name
   ends the run before the first byte: `the session sent files that were not
   asked for: .bash_profile`.
2. An entry of the same name in the destination folder is refused before the
   first byte: `/home/user/Downloads/db.dump exists. Add --replace to replace
   it.`. `--replace` replaces it. A folder is replaced whole.
3. Each file arrives in `.<name>.koshi-partial` beside its destination, under
   the name the server lists for it: of two files named `report.pdf`, the
   second arrives as `report (2).pdf`. If a run stops, the next run of the
   same command reads the list first, finds the partial copy of each listed
   file, and sends the bytes it holds. The copy continues from there when
   those bytes match the server's file.
4. A run holds each top-level name it saves until it ends. A second run that
   saves one of those names into the same folder is refused:
   `/home/user/Downloads/.db.dump.koshi-partial is being written by another
   koshi download`.
5. Two entries where one has the partial name of the other are refused before
   the first byte: `.a.koshi-partial is the name koshi gives the copy of a
   while it downloads. Download them in two runs.`.
6. The verb prints the path of each saved entry, one per line.

`koshi upload --remote <server> <local path>...` copies files and folders of
this machine into the uploads folder of the server, and prints the path of
each copy there, one per line. It takes no destination. `koshi upload` with no
`--remote` is refused:
`koshi upload needs --remote; to send a file into a pane, drop it on the
window`.

Both `--remote` verbs need a token that reaches every session of the server.
A token for one session is refused:
`this token reaches one session; koshi download --remote needs a token for
the whole machine`. A server that runs no session is refused with exit code 3:
`` desk runs no session; `koshi --remote desk` starts one ``.

If the connection drops, the verb prints `koshi download: the connection to the
session ended. koshi dials again.` on standard error, and connects again in the same
run to continue the copy. The first new dial goes out 1 second after the drop.
Each dial that fails, and each connection that drops again before a new byte
moved, doubles the pause before the next dial, up to 8 seconds: 1, 2, 4, 8,
then 8 seconds. A dial that cannot reach the server, or finds it restarting,
counts as a failed dial. When the next pause would end 120 seconds or more
after the drop, the verb stops and exits 1 with the last failure. A connection
that moved new bytes before it dropped starts the count again. A refusal ends
the verb at once, and so does a first dial that cannot reach the server.

A new connection takes the copy over from the connection that dropped, also
when the session has not seen that drop yet: the session stops the dropped
connection, and the copy continues from the bytes the destination holds. If
an upload finished on the session before the drop reached `koshi upload`, the
new connection sends no byte, and the verb prints the paths that upload
created.

One copy holds at most 65,536 files and folders, and the list of their names
takes at most 15,396,864 bytes of JSON. A larger copy is refused before the
first byte: `The list of the files and folders takes more than 15396864 bytes,
the most one transfer sends. Send fewer files, or files with shorter names.`.
The same limits apply to a paste or a drop of files on the window.

Progress goes to standard error only when standard error is a terminal:
`report.pdf → alice (laptop): 45% · 2.1 MB/s`. Standard output gets only the
lines above. A refusal or a failure exits 1 with its reason.

### The session folder

The session folder shows the files of a saved server at `~/koshi/<server>` on
your own machine. Every app opens, edits and saves them there. Example: on your
laptop, `~/koshi/desk/home/user/report.md` is `/home/user/report.md` of
`desk`.

`koshi folder <server>` mounts the folder and prints its path. If edits wait in
the folder, it also prints how many on stderr:
`31 edits wait for desk. Each terminal attached to desk shows a card for them.`
`koshi folder <server> --close` unmounts it. The system refuses the unmount while an app
holds a file of the folder open. A Ctrl+click on a file path
([koshi.md](koshi.md#opening-a-link-a-file-or-a-folder-with-ctrlclick)) mounts the folder by
itself.

- Your access must open the whole server. A token for one session gives no
  folder.
- Your machine runs Linux or macOS. Linux needs the `fuse3` package, and
  `koshi doctor` checks for it. A Windows machine shows no session folder.
- On macOS, the first app that reads the folder asks: `"Terminal" would like to
  access files on a network volume`. Click `Allow`. After `Don't Allow`, that
  app gets `Operation not permitted` for every file of the folder. To change
  the answer, open System Settings, then Privacy & Security, then Files and
  Folders, and turn on Network Volumes for the app.
- Only programs of your own account on your machine read the folder.
- The folder unmounts after `session-folder-idle-minutes`
  ([koshi.md](koshi.md#remote-server)) with no terminal of your machine attached
  to the server.
- While the server runs a koshi release that cannot connect with yours, the
  folder dials it again every 60 seconds.

The folder shows the permissions that your account on the server has. A file that
the account can read and not write shows no write permission, and an app that
opens it to change it gets `Permission denied` at once. Example: `/etc/hosts`
belongs to `root`, so it opens only for reading. The same holds for a folder: in
one that the account cannot change, an app cannot make, delete or rename an
entry. A program that makes a new read-only file, such as
`git` or `cp`, writes all of its bytes: the permission counts when a file opens,
not while it is open.

The folder shows the real mode and the real modification time of each entry, and
`chmod` and `touch` change them on the server. `cp -p`, `tar` and `git` keep
modes and times as they do on a local disk. Example: a script with mode `755` on
the server shows mode `755` in the folder, so `git status` reports no change.
These rules hold:

- Your machine starts no program of the folder. `./run.sh` in the folder gives
  `Permission denied`. Run the script in a pane of the server.
- Every entry shows your own user and group. `chown` to another user or group
  gives `Operation not permitted`.
- A hard link gives `Operation not supported`. A symbolic link works.
- A mode change that adds a set-user-id, set-group-id or sticky bit is refused.
- A server on Windows has no execute bits and no group or other bits. A mode
  with no write bit makes the file read-only there.
- On macOS, a time before 1970 shows as 1970-01-01. The server has the exact
  time.

A save goes to the server when the app closes or syncs the file. An edit that
the server does not take stays on your machine, and each attached terminal shows
a card that asks what to do:

| The card says | Answers |
|---|---|
| your machine or koshi stopped before the edit was sent, or the server could not save it | `Send`, `Discard`, `Show` |
| the file changed on the server since you opened it | `Save mine as <name>`, `Overwrite <server>`, `Discard mine` |
| the file is gone from the server | `Create it again`, `Discard mine`, `Keep it on this machine` |
| the server can never save the edit, such as one that is too large | `Keep it on this machine`, `Discard`, `Show` |
| the edit that your machine kept does not read | `Keep`, `Discard` |
| you deleted the file on your machine, and koshi stopped before the server deleted it | `Keep the file`, `Send the deletion` |

If 2 or more files wait with the first question, one card asks about all of
them: `30 saved files are not on desk yet.`

- `Send all`, or `y`, sends each of them. A file that changed or went on the
  server is not overwritten, and gets its own card. An edit that was saved again
  after the card counted it stays, and gets a new card.
- `Look at each`, or `n`, shows one card per file.

No answer discards more than one edit. A deletion always has its own card.
If two terminals answer, the first answer counts, and the other one reads
`Another terminal answered the question about <file>.`.

A card too narrow for the full words shows `Look`, `Mine`, `Both`, `Send` or
`Keep`.

`Keep it on this machine` saves your whole version in the download folder, as a
file that only your account can read.
`Show` names the parts that you changed, and the card comes back. `Keep`
leaves the edit where it is. In the notification center, `y` gives the first
answer, and `n` gives the last answer that loses no file. Only a click discards
an edit, overwrites a file that changed on the server, or sends a deletion.

While an app has unsaved changes in the file, every answer except `Send`,
`Show` and `Keep` changes nothing, and the card comes back. Close the file in
the app, then answer again. If the app saves the file again before you answer, a
new card asks about the newer save, and an answer to the older card changes
nothing.

If the server ends your access, no card can send the waiting edits.
`koshi folder <server> --keep <folder>` copies each of them into `<folder>` and
prints the paths. The edits keep waiting. The notification that your access
ended names this command, and so does the error of `koshi folder <server>`. A
file takes its name in `<folder>` only when it is whole. A stopped command can
leave a file whose name starts with `.koshi-partial-`. Run it while the folder of that server
is not mounted. While it is mounted, open the files under `~/koshi/<server>`.

Some apps save a new file and rename it over the old one. While the server is
connected, the rename waits until the server has the new file. If the old file
changed on the server since the app read it, the rename takes effect in the
folder at once, and the card above asks what to do.

One message in each attached terminal says where your files stand, and a newer
one takes its place: `report.pdf → desk · saved` after a save, `12 files → desk
· saved` after a `git commit`, and `3 edits wait for d.esk` while the server
cannot be reached. Saves that follow each other within 10 seconds are counted
together.

#### While the server cannot be reached

The folder works from what your machine holds. Example: you read `notes.md` and
your train enters a tunnel. `notes.md` still opens, lists and saves at once.

1. A file that you read before opens with the bytes that you read. A folder that
   you listed before lists the same entries. Your machine holds up to 1 GiB of
   read bytes for each server, and drops the ones used longest ago first. A
   larger file comes from the server each time you read it.
2. A save of such a file, a new file, and the rename, the deletion, the mode and
   the time of a file take effect in the folder at once. Your machine keeps them,
   also when it restarts.
3. When the server is back, koshi sends them in order. Several changes of one
   name are sent as one. Example: an app writes `notes.md.tmp` and renames it to
   `notes.md`. The server gets the new bytes of `notes.md` and no
   `notes.md.tmp`.
4. If another person changed or deleted the same file on the server, no version
   is lost, and the card above asks what to do. The same holds for a new file
   whose name the server got too.
5. If you deleted a file that changed on the server, the file stays there and
   shows in the folder again. A message says so: `desk kept notes.md, which you
   deleted: it changed there`.

The same holds after a restart of your machine with no network. The router of
your machine mounts, when it starts, the folder of each server that has a
waiting edit. The router starts with the first `koshi` command that needs it,
and at login after `koshi autostart on`. The folder then shows the names that
your machine holds bytes or a waiting edit for, and such a list is not the whole
folder:

- On Linux, a list shows those names and then fails with `Host is down`.
  Example: `ls` prints the names and the error, and `rsync --delete` from the
  folder deletes nothing.
- On macOS, a folder that your machine holds no whole list of does not open:
  `Permission denied`. A file that your machine holds opens by its path. So
  does a path that an editor or the terminal remembers. Browsing to it does not
  work until the server is back.

A folder that your machine holds nothing of never shows as empty.

On macOS, a link that stops with no error can be found only by the first read
that needs the server. That one read of a folder with no whole list fails with
`Host is down`. The programs of macOS, such as `/usr/bin/rsync`, take a failed
read for the end of the folder. Do not mirror the session folder with
`rsync --delete` on macOS.

These fail with `Host is down` until the server is back: the bytes of a file that
your machine never read, a new folder, a new link, and the rename or the deletion
of a folder. The rename of a file whose bytes your machine does not hold fails
too.

A link can go silent: it passes nothing and closes nothing. The first save or
read that needs the server then waits about 3 seconds, or longer on a link with
a long round trip. After that, each one answers at once. Example: `:wq` in vim
ends after about 3 seconds, and the server gets the file when it is back. If the
link closes and the server does not answer, the first one can wait up to 10
seconds.

#### Many small files

A file of at most 256 KiB is a small file. When an app reads a second small file
of a folder, koshi fetches the other small files of that folder together, up to
2 MiB. While the app goes on, each fetch takes twice as many bytes, up to 16 MiB,
and covers the next folders too. It ends when the app reads something else. When
an app looks into a third folder of one parent folder, each at most 2 seconds
after the one before it, koshi lists that parent with its subfolders, up to
10 000 entries. The server adds subfolders for 1 second at most, and each other
folder is listed when an app first uses it. Example: `grep -r TODO` over 1 800
files in 100 folders asks the server about 10 times for file contents.

The first `git status` in the folder reads every file of the repository: `git`
compares the time and the number of each file with the ones that it noted, and
the server and your machine give one file different numbers. The same happens
each time you change between `git` on the server and `git` in the folder. In a
large repository, make `git` compare only the time in whole seconds and the
length:

```sh
git config core.checkStat minimal
```

koshi does not change your `git` configuration.

#### Files that change while they are open

A file that a program on the server holds open and writes, such as
`build.log`, shows its new bytes to an app that uses the file. On macOS, a file
that an app only empties or cuts goes to the server about 1 second later.

The folder cannot show an entry whose name is not valid text, or, from a server
that runs Linux or macOS, a name with a backslash. The other entries of that
folder show. When a program lists such a folder, each attached terminal gets
one message: `desk's /home/user/proj holds 3 names that this machine cannot
show: a\.b, c\d, e\f`. koshi names each folder once while the session folder is
mounted, and 20 folders at most.

If the server refused the last save of a file, such as for a full disk, an app
that saves and syncs the file again gets the reason as an error, once. On macOS,
the close gives it too. The new edit is sent all the same. A rename of the file
fails with that reason while the refused edit waits for your answer.

#### What the folder does not do

- **Locks stay on your machine.** Two apps on your machine that lock a file see
  each other. An app on the server, or on another machine, does not see the lock.
  Do not write one database, such as a SQLite file, from two machines at a time.
- **No hard links.** An app that makes one gets `Operation not supported`.
- **No extended attributes.** Tags, Finder comments and the like do not reach the
  server. macOS keeps them in a file `._<name>`. A new `._<name>` stays on your
  Mac, as the next item states.
- **Finder's own files stay on your Mac.** On macOS, a new `._<name>`,
  `.DS_Store` or `.metadata_never_index` stays on your Mac, and the folder
  forgets it when it closes. If the server has a file of that name, such as a
  `.DS_Store` that git tracks, the folder shows the server's file, and your
  saves go to the server. On Linux, every file goes to the server, whatever its
  name. `desktop.ini` and `Thumbs.db` go to the server on every system.
- **Heavy `git` work belongs in a pane.** Each file that `git` reads or writes
  crosses the network. `git status`, `diff` and small commits are fine in the
  folder. Run a clone, a rebase or a build in a pane of the server.
- **Programs do not start from the folder.** Run them in a pane of the server.

## Versions

| Command | Result |
|---|---|
| `koshi version [--format table\|json]` | Print the build of the koshi program you just ran |
| `koshi server-version [--session <NAME_OR_ID>] [--format table\|json]` | Print the build each running koshi server runs |

`koshi version` prints the same line as `koshi --version`.

```text
koshi version
koshi 0.7.0
```

These two answers differ while an update rolls out. `koshi update` installs a
new binary, up to 16 session servers replace their own images at the same
time, and then the router restarts into it. Until every swap lands, the program
your shell runs is a newer build than the process answering it:

```text
koshi server-version
kind     session                                       version
router   -                                             0.7.0
session  session-3f2a1c94-8e7b-4d15-9a02-6c5138ef7b40  0.7.0
session  session-91c4de07-2b53-41a8-bf6e-70d9a2c81f35  0.3.0
```

The version column reads:

| Cell | Meaning |
|---|---|
| a build, like `0.4.0` | The server answered and named it |
| `unknown` | The server answered and is too old to name its build |
| `not running` | Nothing is listening there |
| `unreachable` | The server could not be asked, the session is restarting, the router did not answer within 5 seconds, or a session did not answer within 5 seconds after the router was checked; the reason prints on standard error |

`--format json` writes each row's `state`: `"running"` with the build in
`version`, `"not running"`, or `"unreachable"` with the reason in `detail`. A
server too old to name its build is `"running"` with `"version": null`.

A server that could not be asked does not stop the rest of the answer: the
other rows still print, and the command exits 4. Up to 16 sessions are asked
at the same time. Sessions of other users that the shared directory holds past its
listing limit earn no row: standard error names how many, and the command
exits 4. A directory of sessions that cannot be read earns no row either:
standard error names it, and the command exits 4. Everything answering exits 0,
including a machine running nothing at all.

`--session` reports that one session and leaves out the router. It takes the
session id or its exact generated name. A name must match exactly one running
session.

## Starting koshi with the machine

koshi does not start with the machine until you run `koshi autostart on` on it.

| Command | Result |
|---|---|
| `koshi autostart on [--yes]` | Say what is registered and when koshi starts, ask once, then register |
| `koshi autostart off` | Remove the registration. Running sessions and the router keep running |
| `koshi autostart status` | Ask the system whether koshi is registered, for which program, and when it starts |

| System | What `on` registers | When koshi starts |
|---|---|---|
| Linux with systemd | the user unit `koshi-router.service`, and lingering for your account | with the machine, before anyone logs in |
| macOS | the LaunchAgent `io.github.gohyuhan.koshi.router` in `~/Library/LaunchAgents` | when you log in |
| Windows | a task of the Task Scheduler for your account | when you log in |
| Linux with no systemd | nothing; the message names the command that your init system must run | - |

On macOS and Windows, no other machine can connect after a restart until you log
in. `on` opens no port: `koshi invite` opens it.

The system starts the router of koshi. If a router runs already, the new program
waits and takes over when that router ends. If the router fails or is killed,
it starts again. After 3 ends in 5 minutes, it stays stopped. With no session
and no remote port, the router ends, and it starts again at the next start of
the system or at the next koshi command.

On Linux, lingering also starts your other user units with the machine. `off`
turns lingering off only if `on` turned it on and you are logged in on the
machine. With lingering off again, logging out ends the sessions of the router
that systemd started. If you are not logged in, such as in a pane that you reach
from another machine, `off` leaves lingering on, because turning it off then ends
the running sessions, and names `loginctl disable-linger`.

On Windows, a standard account can be refused. koshi then asks for an
administrator once.

The registration names a path that stays the same after an update: the `opt`
link of Homebrew, the `current` folder of Scoop, and your own path for any other
install. If you move the program, run `koshi autostart on` again.
`koshi doctor` fails when the registration names a program that is gone or is
another koshi.

`on` copies `PATH`, `LANG`, `LC_ALL`, `LC_CTYPE`, `XDG_CONFIG_HOME`,
`XDG_DATA_HOME`, `XDG_STATE_HOME` and `KOSHI_RUNTIME_DIR` into the unit or the
LaunchAgent.

`koshi autostart` is refused with `--remote`, as root, and in a pane that someone
watches from another machine. A path that holds a control character, such as a
newline, is refused. On Windows a path that holds `%` or `$(` is refused.

Run `koshi autostart off` before you uninstall koshi.

## Checking the installation

| Command | Result |
|---|---|
| `koshi doctor [--format table\|json]` | Check this machine's koshi installation |

```text
koshi doctor
check               verdict  reason                                                                                                                              help
config              ok       3 config files validated                                                                                                            -
shell               ok       a new pane runs /bin/zsh                                                                                                            -
terminal            warn     TERM is not set                                                                                                                     set TERM before running koshi, for example TERM=xterm-256color
runtime directory   ok       /tmp/koshi-1000 is ready; koshi names it after your user id                                                                         -
log directory       ok       /home/you/.local/state/koshi/logs is writable and logging is off                                                                    -
session log file    ok       not inside a koshi pane; each session writes koshi-log-<session-id>.log in the log directory, and koshi list-sessions names the id  -
router log file     ok       the router writes /home/you/.local/state/koshi/logs/koshi-log-router.log                                                            -
router              ok       no koshi is running                                                                                                                 -
session directory   ok       sessions are advertised in /tmp/koshi-1000 (mode 700), which only you may reach                                                     -
remote access       ok       koshi.kdl names no remote listen address, and this machine holds 0 standing grants                                                  -
remote listener     ok       no router runs, so nothing is listening                                                                                             -
remote connections  ok       no router runs, so nothing from another machine is connected                                                                        -
autostart           ok       koshi is not registered to start with this machine                                                                                  -
uploads             ok       14 folders, 312 MB; each is deleted 30 days after it arrived; 2 unfinished (12 MB), each deleted 1 day after it started unless an upload is sending to it  -
terminal focus      ok       no client is attached                                                                                                               -
```

The verdict column reads:

| Cell | Meaning |
|---|---|
| `ok` | The check found what it looks for |
| `warn` | The check found something that still works and is worth reading |
| `fail` | The check found something koshi cannot work through |

The whole answer prints either way: a run holding a `fail` row exits 1, and a
run of only `ok` and `warn` rows exits 0.

The checks run in this order:

| Check | What it reads |
|---|---|
| `config` | Every config file in the config directory, validated the way `koshi config check` validates it |
| `shell` | `koshi.kdl`'s `terminal.default-shell`, else `SHELL` on Linux and macOS and `COMSPEC` on Windows, and whether the program it names exists |
| `terminal` | `TERM` and `COLORTERM` |
| `runtime directory` | The runtime directory: which directory it is, that it can be read, that it is private, and which rule produced its path |
| `log directory` | The log directory: that a file can be written there, and whether `koshi.kdl` turns logging on |
| `session log file` | Inside a pane, the log file of that pane's session, read from `KOSHI_SESSION_ID`; outside one, the `koshi-log-<session-id>.log` name |
| `router log file` | The log file of the router, `koshi-log-router.log` in the log directory |
| `router` | Whether a router answers on its control socket within 5 seconds, and whether this machine needs a router while none runs |
| `session directory` | Where sessions are advertised, and who may reach that directory |
| `remote access` | `koshi.kdl`'s remote listen address, and how many access grants still stand |
| `remote listener` | The address of the running router's remote port, whether the port is open or why it is closed, the fingerprint of the certificate it presents, and whether `koshi.kdl` names that address now |
| `remote connections` | How many open connections the running router holds from another machine |
| `autostart` | The program that the `koshi autostart` registration names: it fails when that program is gone or is another koshi, and warns when the system cannot say |
| `uploads` | How many finished and unfinished uploads the uploads folder of this machine holds, their sizes, and `koshi.kdl`'s `file-transfer.upload-cleanup-days` |
| `session folder` | On Linux only: whether `PATH` holds the `fusermount3` program of the `fuse3` package, which `koshi folder` mounts with |
| `session folder edits` | On Linux and macOS: how many edits wait in each session folder that the running router holds, such as `31 edits wait for desk`. With no router running, each saved server whose folder keeps an edit that the server does not have. One `warn` row per folder, or one `ok` row when no edit waits |
| `terminal focus` | The terminal focus each attached client last reported, and whether a client sends no focus reports |
| `viewer socket path` | The fixed socket path each `viewer-socket-variables` name gives to a new pane, and whether it fits the operating system limit |

The `router log file` and `session directory` rows report facts and rate
nothing. The `uploads` row reads `warn` when the uploads folder could not be
read, and rates nothing else. An unfinished upload follows its own rule: it is
deleted 1 day after it started, unless an upload is sending to it, whatever
`file-transfer.upload-cleanup-days` says. The `session folder` row reads
`warn` when that program is missing, and its help reads `install fuse3`. The
`terminal focus` row reads
`warn` once for each attached client whose terminal sends no focus report, and
names that client and its session. It reads `warn` once more when a session
did not answer, and names how many. It reads `ok` when every attached client
reports its focus, and when no client is attached. The
`viewer socket path` rows report one row for each variable in
`viewer-socket-variables`. Each row names the fixed socket path that a new pane
receives the variable for. It reads `warn` when the path is longer than the
system limit and the variable is left unset in new panes; its help reads
`shorten the runtime directory so panes receive the variable`. The `remote connections` row reads `warn` when the running router
did not answer, and rates nothing else. The `session log file` row reads
`warn` when `KOSHI` is set and the rest of the pane identity is missing or
malformed. The `remote access` row rates one thing: it reads `warn` when the
grants could not be read. A format `1` grant file is counted without changing
it; the router converts it when it starts. `koshi doctor` starts no koshi and
creates no directory. The `log directory` row writes one empty file in the log
directory, removes it again, and reports whether that directory can be
written.

The `router` row rates whether the running router answers. With no router, it
is `fail` when a session of yours runs: `no router runs beside 2 running
sessions, so no other machine can connect`. It is also `fail` when remote
access is on and `koshi.kdl` sets `remote-listen`: ``no router runs, so nothing
listens on 0.0.0.0:7654, the `remote-listen` address of koshi.kdl``. The help
reads `run: koshi list-sessions`, which starts the router. The `remote
listener` row is then `warn`. In every other case, `no koshi is running` is
`ok`. A router that koshi
0.2.0 to 0.4.0 started is `fail`: `the running router runs koshi 0.4.0 or
older, which this koshi cannot talk to`, and its help reads `run: koshi
restart-servers`. Any other router that is listening and does not answer is `fail`. In each of these cases the `remote
listener` and `remote connections` rows are `warn`: `the running router did
not answer, so this is not known`, and their help reads `follow the router
row's help, then run: koshi doctor`.

The `remote listener` row rates the remote listener of the running router.
It never reads `fail`. Its reasons:

| Reason | Verdict | Help |
|---|---|---|
| `the router serves 0.0.0.0:7654 with the certificate fingerprint sha256:3f6a…` | `ok` | - |
| ``remote access is off, so nothing is listening; `koshi invite` opens 0.0.0.0:7654`` | `ok` | - |
| ``the router read no remote listen address when it started, so nothing is listening; `koshi invite` opens a port`` | `ok` | - |
| `192.0.2.20 is not an address of this machine now; the port opens when it is` | `warn` | `turn on the network that has this address. Tailscale in userspace mode never gives it to the machine; then set remote-listen to 127.0.0.1:7654 and run: koshi invite` |
| `192.0.2.20 is not an address of this machine now, and the port does not follow it: Too many open files (os error 24)` | `warn` | `turn on the network that has this address, then run: koshi invite` |
| `the remote listener could not open 0.0.0.0:7654: Address already in use (os error 48)` | `warn` | `fix that, then run: koshi invite` |
| `the koshi.kdl of the router does not name 192.0.2.20:7654 now` | `warn` | `run: koshi invite` |
| `the router serves 192.0.2.20:7654 with the certificate fingerprint sha256:3f6a…; the port does not follow its address: Too many open files (os error 24)` | `warn` | `run: koshi invite` |
| `remote access is on, and nothing is listening on 0.0.0.0:7654: the router could not open it when it started`, from a koshi 0.5.0 to 0.7.0 router | `warn` | `run: koshi invite` |
| `the router serves 0.0.0.0:7654 and names no certificate fingerprint`, from a koshi 0.5.0 router | `warn` | `run: koshi restart-servers` |
| `the running router did not answer, so this is not known` | `warn` | `follow the router row's help, then run: koshi doctor` |

The fingerprint is the one a code of `koshi invite` carries and `koshi remote list`
prints on the other machine. When `koshi.kdl` names another
address than the router's, the row is `warn`. The router's address is the one its
port is open on, or the one the port opens on. The reason
names the file and both addresses, after the fingerprint while the router
serves. Example: `/home/user/.config/koshi/koshi.kdl names the remote listen
address 127.0.0.1:7654, and the running router has no remote listen address`,
with the help `run: koshi invite`. When the file
names no address any more, the help is `run: koshi restart-servers`, which
closes the port. When the line is not valid, or the file cannot be read or
parsed, the reason says what is wrong, and the help reads `fix the problem in
<the file>, then run: koshi invite`. When the router reads another
`koshi.kdl` than `koshi doctor`, the row is `warn`, and the reason ends with both
files: `the running router reads <the router's file>, not <the other file>, and
only the router's file sets the remote port`. A row with no other help then reads
``to change the remote port, edit `remote-listen` in <the router's file>, then
run: koshi invite``.

A row whose `reason` is shortened to fit the table carries the whole text in a
`detail` field, which `--format json` prints and the table leaves out. Every
other row has `"detail": null`.

### The runtime directory

koshi keeps its router socket and its session sockets in one directory per
user. On Linux and macOS that directory is `/tmp/koshi-<your user id>`, built
from your user id and nothing else. On Windows it is `run` under your
application data directory.

On Linux and macOS, each session keeps its folder of stand-in viewer tools
there: `session-<uuid>.viewer-tools`. The folder holds links for `xdg-open`,
`x-www-browser` and `www-browser`. On macOS it holds a link for `open`; on
Linux it holds an `open` link when `PATH` has no real `open`. When
`pane-clipboard-writes` allows writes, Linux holds links for `xclip`, `xsel`
and `wl-copy` whether or not their real tool is on `PATH`, and holds links for
`pbcopy`, `pbpaste` and `wl-paste` when `PATH` has their real tool. macOS holds
links for each clipboard tool that `PATH` has. The
folder goes when the session ends. A session that starts on a runtime
directory from an older release renames its old
`session-<uuid>.clipboard-tools` folder to the new name. A link named
`session-<uuid>.clipboard-tools` points at the new folder until the session
ends, so panes that started before the update keep their old `PATH` entry.

### Opening files and links

Ctrl+click a link, a file path or a folder path in the focused pane of a session
of another machine to open it on the machine of your terminal
([koshi.md](koshi.md#opening-a-link-a-file-or-a-folder-with-ctrlclick)).

`koshi open <path or url>...` in a pane opens each target on the terminal
attached to that session, in order. It exits 0 when that terminal opened every
target. Otherwise it exits 1 and prints the reason of the first failure.

1. `--client <id>` names the terminal that receives. Without it, the terminal
   that last typed in the pane receives, else the only terminal that can
   receive. A terminal of the account that runs the session opens the targets
   on that machine.
2. A file or folder is checked before the request: a path that is not a file
   or a folder fails with `/run/app.sock is not a file or a folder`. A
   `file://` link opens as its path, such as
   `file:///home/user/my%20notes.md` as `/home/user/my notes.md`. Its host
   is empty, `localhost` or the name of the session machine. Another host
   fails with `file://desk/notes.md names the machine desk; koshi open opens
   files of this machine`. Every other URL is sent as written.
3. The receiving terminal checks each target before it opens any of them
   ([koshi.md](koshi.md#open-url-schemes)). An `http` or `https` link, and
   a link whose scheme `open-url-schemes` names, open at once. Every other
   link, every file and folder, a request that names an app, a request that
   forwards a loopback port, a link that can hide where it goes, and more than
   5 targets in 10 seconds ask the person at that terminal first. A question that
   asks only to forward loopback ports goes when the terminal forwards those
   ports by itself, and the link opens. A link with a
   space, a control character or a host that starts with `-` is refused. The
   question goes when `koshi open` ends. When a file or folder can run a
   program on that terminal, a second question follows, such as `pane …a1b2 on
   desk asks to open desk's file /home/user/run.sh. Opening it can run a
   program.` ([koshi.md](koshi.md#opening-a-link-a-file-or-a-folder-with-ctrlclick)
   states what counts).
4. A refusal prints one line, such as `no attached terminal can open the
   target`, `several terminals can open the target: client-<id>, client-<id>;
   name one with --client <id>`, `the receiving terminal does not allow
   koshi to open on it; allow-remote-actions`, `the person at the receiving
   terminal denied the open`, or `the receiving terminal opens no such link:
   it has no scheme, it holds a space or a control character, or its host is
   not valid; a file opens with its path`.

On Linux and macOS, the stand-ins in the session's viewer tools folder cover
programs that look up `xdg-open`, `x-www-browser`, `www-browser` or `open` on
`PATH`. Each pane also gets `BROWSER` naming the `xdg-open` stand-in when the
pane's environment and the session's environment set no `BROWSER`. Example:
`xdg-open https://example.com` in a pane opens the page on the terminal
attached to the pane's session, not on the session machine.

A stand-in passes an option it does not read to the real tool when one is
installed, such as `xdg-open --version`. Without a real tool it prints
`open: -x is not a flag koshi can send to the laptop` and exits 1. A socket, a
FIFO and a device are refused, for example `koshi: xdg-open: /run/app.sock is
not a file or a folder`. When the pane has no receiving terminal, the stand-in
runs the real tool with its arguments unchanged. After `Deny` at the
receiving terminal, the stand-in prints the refusal and exits 1, and the real
tool does not run.

The open flow is partly supported. A program that calls the desktop of the
session machine directly, such as `firefox https://example.com` or a call to
the system's desktop API, opens a program of the session machine, not of the
terminal on the other machine. A Windows session machine has no stand-ins:
only `koshi open` sends a target to the terminal on the other machine. On a
Windows viewer, an open of a file or folder answers `the receiving terminal
cannot open a file or a folder; run koshi download to bring a copy`; URLs still
open there.

On Linux and macOS, while the router and each session server run, each one
holds a shared `flock` on the directory, and every hour sets the access time of
each file it keeps there to 30 days after the clock. Modification times do not
change. A session that other users of the machine may reach does the same for
its socket and its folder under the shared sessions directory. Example: on
1 March, `ls -lu /tmp/koshi-1000` lists `router.json` with an access date of
31 March.

`KOSHI_RUNTIME_DIR` names the directory instead, and koshi reads it only when
it holds an absolute path. A relative value is ignored. Two koshi processes
holding different values use different directories and do not find each other.

`koshi doctor` prints the directory in use and the rule that produced it.

## Debugging

| Command | Result |
|---|---|
| `koshi debug dump-state [--format table\|json]` | Print every running session's sessions, tabs, panes, and clients |
| `koshi debug dump-layout [--tab <NAME_OR_ID>] [--format table\|json]` | Print each tab's split tree, solved rectangles, panes with no room, stacks, each floating pane with its split tree and what each client draws for it, and per-client focus |
| `koshi debug events [--since <LENGTH>] [--filter <NAME>] [--format table\|json]` | Print the events each running session published most recently, oldest first |

A pane's command arguments print as `***`; the program name stays visible.
`koshi inspect pane` shows the command in full.

Example: a pane running `mysql -pHUNTER2` prints as `mysql ***`.

Each client viewing one tab solves the tab at its own pane area: its terminal
minus the top tab bar row and the bottom hint row. Two clients on one tab, one
80x24 and one 120x40, print `viewport 80x22` and `viewport 120x38`. What is
per client is the view: one client tiled and one with a pane fullscreen give
that tab two sets of rectangles. A tab no client is viewing prints its tree
and no rectangles.

### Pane sizes with several terminals

Each terminal lays out the tab at its own pane area: its terminal minus the top
tab bar row and the bottom hint row. A pane's program runs at the size every
terminal that shows the pane gives it: the per-axis minimum of those sizes. A
bigger terminal draws the rest of the pane in the theme's letterbox color. A
pane fullscreen on a big terminal still runs at the size a smaller terminal
shows it tiled.

A client that can move its view over a pane, such as an app on a phone, does
not shrink a pane for the other clients. Its size counts only while every
client that shows the pane can move its view. The same rule gives the size of a
floating pane and of a new split. A terminal that runs `koshi` cannot move its
view.

Example: `vim` runs at `178x48` in a `180x50` pane area. A phone with a `48x40`
pane area opens the same tab. `vim` stays at `178x48`, and the phone shows a
part of it. When the terminal detaches, `vim` takes `46x38`.

A resize moves a border by the same share of the split on every terminal. The
share does not depend on the terminal that sends the resize.

Example: two terminals, one 200 columns wide and one 80 columns wide, show the
same tab with two equal panes. The user grows the right pane by 55 cells on the
200-column terminal. That terminal then shows 45 and 155 columns. The
80-column terminal shows the same shares: 18 and 62 columns. Each pane's border
takes one column on each side: the program in the left pane runs at 16 columns.

`dump-layout` prints the floating panes after the tabs, in the order the
floating panes were created. Each floating pane line names the floating pane id,
its panes in layout order, the size the floating pane asks for and the size it
holds. Under it, a `tree` line and the floating pane's split tree print the
way a tab's tree prints. Then one line per attached client says what that
client draws:

- `rect <x>,<y> <cols>x<rows> layer <n>`: the client draws the floating pane
  there. Layer `0` draws first, and a higher layer draws over a lower one.
- `minimized`: the client holds the floating pane minimized. A client whose
  pane area is smaller than `5x5`, or that has no room to draw a pane, holds
  every floating pane minimized.

Each client line ends with the position that client stored: `default`,
`moved <x>,<y>`, or `pinned <x>,<y>`. A session with no floating pane prints
no floating section. `--tab` narrows the tabs only, and every floating pane
still prints: a floating pane draws over every tab.

Example: one 80x24 terminal shows a floating pane that `koshi new-pane
--floating` opened. The floating pane prints as `floating-pane-… pane pane-…
asks 60%x60% size 48x13`, its tree as the one line `pane pane-…`, and the
client line under it as `client client-… rect 16,4 48x13 layer 0 position
default`. A floating pane of two panes side by side prints its tree as
`horizontal split` over the two panes, each with `weight 1`.

Each line under a split ends with how that child is sized, in the words a
layout file uses: `weight 2`, `size 30` for 30 cells, or `size 60%`, then
`min <cells>` and `preferred <cells>` when set, then `resize <percent of
the split>` after a user resize. Example: `pane pane-…, weight 2 min 10
resize +6.25%`. A split whose
weights do not number one per child says so: `horizontal split, 3 weights for
2 children`.

`dump-layout --format json` writes the same words as fields. Each tree node
has `"node": "pane"` or `"node": "split"`, and a split has `split_direction`
(`horizontal`, `vertical` or `stacked`) and `weights`, one sizing per child in
the words above. Each client solve has `layout_mode`
(`tiled`, or `fullscreen` with `fullscreen_pane_id`). Each floating pane has
`floating_pane_id`, `pane_ids`, its panes in layout order, and `layout_tree`,
its split tree. Each client
view of a floating pane has `position` (`default`, or `moved` or `pinned`
with `stored_cell`) and `visibility` (`drawn` with `top_left_cell` and
`layer_index`, or `minimized`). `desired_size` writes each axis as `--cols`
and `--rows` take it: `"60%"` or `"80"`.

A session that started before you installed this Koshi cannot report its
layout. `dump-layout` says so and names what to do: restart that session, or
run `dump-state`, which every session answers.

`koshi debug events` prints the last 1000 events a session published. Each line
names when the record was stamped, which event it was, and the ids it named. No
line carries content: a text selection prints as `SelectionChanged` with its
client and pane ids, never as the selected text.

A session remembers events only for as long as its server process runs. A
restart starts the list empty.

Each row names the session by id and by name, so two sessions sharing a name
stay apart.

`--since` keeps the events recorded within a length of now — `30s`, `5m`, `2h`,
`7d`. A length over `18446744073709551615s` is refused with `a length is at
most 18446744073709551615s`. `--filter` keeps the events whose name contains
the text given, matched ignoring case, so `--filter pane` keeps `PaneCreated`
and `PaneFocused`. An empty `--filter` is a usage error.

Example: `koshi debug events --since 30s --filter tab` prints the tab events of
the last thirty seconds and nothing else.

A session that started before you installed this Koshi keeps no such buffer.
`events` says so and names what to do: restart that session.

A shell that emits the OSC 133 prompt markers turns each command it runs into a
pair of events: `PaneCommandStarted` when the command starts, and
`PaneCommandFinished` when it ends. Both name the pane and nothing else — never
the command line, never its output. A shell that emits no markers publishes
neither event.

Example: running `cargo test` in pane `pane-7f3a…` under such a shell results
in two rows whose `event` cells read `PaneCommandStarted` and
`PaneCommandFinished`, each with `pane-7f3a…` as its only id.
`koshi debug events --filter panecommand` keeps that pair.
