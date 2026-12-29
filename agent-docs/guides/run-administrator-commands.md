# Run administrator commands

Use `administrator_command` in a live gateway turn for non-interactive
`sudo` work on Linux or macOS (untested on macOS). Use `shell` for ordinary
commands. The tool runs outside the sandbox, with working directory `/` and
standard input from `/dev/null`. Omit `sudo` and `ssh` prefixes.

| Argument | Value |
|---|---|
| `command` | Non-empty array of strings. Absolute executable path on the target, then one literal string per argument. No shell expansion. |
| `script` | Absolute path of a readable script on the target, without arguments. Supply exactly one of `script` and `command`. |
| `machine` | Omit for the gateway. Otherwise supply one SSH destination, e.g. `sam@workshop`. ASCII letters, digits and `-_.:@[]%` only, no leading hyphen. |
| `login` | `login:<name>` of the target account’s stored password for `sudo`. Omit for passwordless operation. |
| `timeout_secs` | Optional integer 1–3600. No default deadline. Independent of `shell_timeout_secs`. |

SSH uses the gateway account’s `/usr/bin/ssh` in batch mode, strict host key
checking, no terminal or forwarding. Configure authentication separately.
The target needs `/bin/sh`, `/bin/bash` and `/usr/bin/sudo`. The account must
be able to read the executable or script, pass `sudo -k -l` for the command
and run the Bash supervisor via `sudo`. A rule for the executable alone is
insufficient. Password mode uses `-S` for the check and `-A` with a temporary
askpass executable for the supervisor. Without a login both use `-n`.
Allow execution in the target’s `${TMPDIR:-/tmp}` for askpass and for a
`script` with a shebang. The `sudo -l` check uses the temporary copy in
`script` mode.

Find a unique global password with `login` action `list`. If missing, use
`ask`, kind `password`, with `name` and a `purpose` identifying the account
and computer. Omit `site`. Direct the person to `entered_at` and wait for
confirmation of storage. Never put a password in chat or arguments. The
password must be 1–511 bytes without CR, LF or NUL.

Exact approval matches SSH destination (or local), login ID and
`times_marked` (or no login), argument vector, script path and script
digest where present. It excludes the timeout. Use `script` for a checked
copy, run by its shebang or `/bin/sh`. In `command` mode Swage checks the
version of a recognised script again before running the original path.
The target checks the executable for a shebang and can identify a script
operand of `sh`, `bash`, `dash`, `ksh` or `zsh`. Do not assume binary
contents, files read by inline code or dependencies are covered. Only
the person can select any command for the same destination and login.
A command approval grants no separate login access.

For `schedule` actions `create` and `update`, put one such object per
command and destination in `administrator_commands`. Include the same
arguments and when to call the tool in `message`. Declaration requests
permission without running the commands. Inspection can connect over SSH
before approval. Allow up to 15 seconds per check. A schedule can declare
a remote `command` without a digest if the connection times out or SSH
returns 255. That declaration can cover only a binary unless the person
allows any command. A `script` needs its digest at setup.
The schedule’s own `script` cannot make these calls. General
`administrator` in `runs_need` does not grant a concrete command.
Leave a pending call undone and respect a refusal.

Check `success`, `exit_code` (nullable), `output` (stdout then stderr) and
`partial`. Output can be incomplete even on success. `stopped` and
`timed_out` distinguish Stop from a deadline. On interruption or loss of
contact, read `termination`.

- `ended` confirms exit.
- `ending` acknowledges the interrupt without confirming exit.
- `unconfirmed` leaves execution uncertain, including SSH status 255.

Stop, timeout or control stream EOF triggers SIGINT to the process group.
Allow up to 900 seconds for the command to finish. On exit or expiry the
supervisor sends SIGTERM to the remaining group, then SIGKILL after up to
60 seconds. Before repeating interrupted or failed work, check the target,
including detached services, package state and locks.
