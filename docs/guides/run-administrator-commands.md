---
description: Let an agent use sudo on the gateway or over SSH, choose which commands to allow and check what happened after a stop
unpaired: The hosted agent reference covers this tool under Administrator commands in interfaces-and-tooling.md
---

# Run administrator commands

Ask an agent to install a package or update a computer using
`administrator_command`. It runs one command or script with `sudo`, outside
Swage’s sandbox. It can change system files and reach places your ordinary
commands cannot. The tool has been tried on Linux. The macOS version is
untested.

## Prepare the computer

1. Choose the computer. For work on the gateway, the account running Swage
   needs to be able to use `sudo`. For another computer, give the agent the
   SSH destination you use, such as `sam@workshop`. The gateway account must
   already know the host key and be able to sign in without a prompt. It’s
   the account on the other computer that needs `sudo` there.
2. Check that the computer has a trusted Python 3.9 or later at
   `/usr/bin/python3`. On Linux, its kernel must also support child
   subreaping and make `/proc/thread-self/children` readable to root.
   Swage checks the requested command with `sudo -l`, then uses `sudo` to
   start a Python supervisor so it can stop the work. **Both must be
   allowed without a terminal.** A rule allowing just the package manager
   won’t work. Permission to run arbitrary Python as root gives full
   control of the computer. Keep a restricted account restricted if that
   is more access than you want to give.

   Swage runs a private copy of a recognised script. If you give a command,
   the original command and the invocation using the copy must both pass
   the computer’s checks. A script supplied on its own uses its interpreter
   or `/bin/sh` and the check is on the copy. The temporary directory must
   allow execution for executable copies and the password helper.
   Ordinary shell commands keep the script’s original name. When the
   shell must read the file directly, as for syntax checks, one-command
   mode or restricted Bash, it sees the temporary path. Other interpreters
   and scripts supplied on their own can also see that path. This matters
   for scripts that look for files beside them.
3. Swage ignores cached `sudo` authentication. If the account can run both
   commands without a password, you can skip this step. Otherwise, check
   the `sudo` password first. It must be 1–511 bytes in UTF-8 and contain
   no carriage return, line feed or NUL character. SSH signs in separately.

   Open **Settings → Logins → Add a login**. Choose **Password**, give
   it a distinct name such as “Workshop updates” and leave **One website**
   blank.

   **Other sites and programs can receive this password too**, subject
   to the agent’s permissions. The name doesn’t restrict the login to
   that computer or to `sudo`. Choose **Only these agents** to limit
   who can use it, then **Store login**. See
   [Logins](../interfaces-and-tooling.md#logins).

You can also enter the password privately [when the agent asks for a
login](../interfaces-and-tooling.md#when-an-agent-asks-for-a-login). Keep
passwords out of messages and command arguments. Swage records both.

In **Settings → Security → What waits for your yes**, keep **Run commands
as an administrator** selected. [Removing it](../agents-and-permissions.md#what-waits-for-your-yes)
can let commands run unasked, even with private folders and running outside
Swage’s limits still on the list. **No limits** and skipping questions
bypass the list. To withhold the tool altogether, add
`administrator_command` to **Settings → Tools → Tool deny rules**.

## Ask for the work

For example, “Update the package lists on sam@workshop as administrator.
Use the Workshop updates login.” Choose work that needs no keyboard input.
For a script, put it on the target computer first and give its full path.
The account must be able to read it before using `sudo`. Swage checks the
program or script before asking you. For a remote command this can mean
an SSH connection before you answer, even when setting up a schedule.

Check the computer, login and arguments in the question. Under **How far
your yes reaches**, [choose where your answer applies](../agents-and-permissions.md#how-far-an-answer-reaches).
Under **What to allow**, choose the work it covers. Press **Allow** to
go ahead or **Don’t allow** to leave the command undone.

| Choice | What can run |
|---|---|
| **Just this once** | This call alone, even if the agent asks again in the same turn. |
| **Only this exact command** | The same path and arguments. If Swage shows a script version too, that must match. |
| **Only this version of the script** | The script at that path with those contents. Editing it means the old answer no longer covers it. |
| **Any administrator command** | Other commands and changed scripts on that computer with that login, within the scope you chose. This choice is available only for a remembered answer. |

You can also [answer in words](../agents-and-permissions.md#approval-flow)
by voice or in a linked chat.
To widen an answer, say both what and where, for example “allow any
administrator command for this conversation”. Check remembered answers
under **Settings → Security → Allowed without asking**.

Even a yes for every agent everywhere keeps the computer and login paired.
Running without a stored login is a separate choice. Swage remembers the
SSH destination as written, so check remembered answers before pointing an
SSH alias at a different computer. An exact answer doesn’t freeze the
contents of a binary or the files a program reads. The time limit can
change without a fresh question.

For regular work, ask the agent to [make a schedule](../agents-and-permissions.md#what-a-schedule-is-allowed)
and name each computer, command and login. Swage can ask about them together
at setup. The wider choice allows any command for each pair shown. It
doesn’t let the agent swap their logins. The scheduled agent runs the
commands, so include the instructions in its message.

If Swage says it stopped collecting output, the command may still have
succeeded. For example, a service it started can keep the output stream
open after the command exits. Check the service on the computer before
running the command again.

## Check a stopped command

There’s no time limit unless the agent sets one. The ordinary shell time
limit doesn’t apply. **Stop**, a time limit or loss of contact with Swage
asks the command to finish. The computer gives it up to 15 minutes to
clean up. Swage then asks remaining work to exit and forces it to
stop after up to another minute. Over SSH this starts when the computer
detects the interruption. On Linux that includes background jobs that
move into another process group in the same session. On macOS Swage can
only signal the original process group. On either system a service that
starts its own session or runs under a service manager can carry on.
Swage discards further output from such a service after collecting the
command’s result.

Swage can reply long before that. Open the call to see whether the command
started, ended, was still ending or may still be running. If you stop
before launch, the call says it didn’t run. If there’s no reply, treat
the outcome as unknown. Check the computer before trying again. A service
the command started separately can still be running, and stopping an update
can leave packages partly installed or the package manager locked.
