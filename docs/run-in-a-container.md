---
description: Run a gateway inside a container — the data volume, the published port, pairing clients, keeping the per-turn sandbox working, and what to deny where it cannot work
---

# Run in a container

This guide sets up a gateway inside a container and checks that the commands
its agents run stay sandboxed there. It needs a release build of `swage`,
which has the web UI in it: `just install <directory>` in the source
repository makes one (see [Install a
build](interfaces-and-tooling.md#install-a-build)). A debug build looks for
the web UI on the machine that built it. The image has to be x86-64 with
glibc, such as Debian or Ubuntu.

1. **Put the data root on a volume.** Mount a volume and point `SWAGE_HOME` at
   a directory on it. The store, `config.toml`, the secret key and the runtime
   metadata under `run/` all live there.

   Give the gateway user a writable directory for the launch record.
   Swage uses the first location outside the data root, in order of
   preference, under `$XDG_RUNTIME_DIR` if set, `/run/user/<uid>` if it
   exists, then `~/.local/state`. If it cannot create the record there
   it refuses to start. Set `XDG_RUNTIME_DIR` to a writable directory
   outside the volume to choose the location explicitly.

2. **Listen on every address inside the container.** In `config.toml` in the
   data root:

   ```toml
   [server]
   host = "0.0.0.0"
   port = 3000
   ```

   A volume from an earlier installation may hold a saved address, which comes
   before these. `swage gateway clear-defaults` removes it.

3. **Publish the port to the host's loopback only**, for example with
   `-p 127.0.0.1:3000:3000`, so that no other machine can reach it.

4. **Give the container what the sandbox needs.** Install the `bubblewrap` and
   `ca-certificates` packages in it (the names on Debian and Ubuntu), and
   `curl` for the check in step 6. Without the certificates the gateway cannot
   connect to any provider over HTTPS.

   Bubblewrap runs each command in namespaces of its own, which a container
   runtime's default security profile commonly refuses. With Docker, the
   seccomp profile is the first thing to change: [its default profile denies
   the calls that create
   namespaces](https://docs.docker.com/engine/security/seccomp/), and
   `--security-opt seccomp=<profile.json>` puts one of your own in its place.
   `--security-opt seccomp=unconfined` turns the profile off, which removes a
   protection from the whole container. If bubblewrap then reports that it
   cannot mount `/proc`, Docker's masking of system paths may be the cause;
   `--security-opt systempaths=unconfined` lifts it. The host may refuse
   namespaces too, for example through its AppArmor profile or a kernel
   setting.

   To try the sandbox by itself, run this in the container as the user the
   gateway runs as. It prints nothing where a sandbox can start, and the
   reason where it cannot:

   ```sh
   bwrap --unshare-all --die-with-parent --ro-bind / / --dev /dev --proc /proc true
   ```

5. **Start the gateway.** As the container's main process, use:

   ```sh
   swage gateway start --foreground
   ```

   Without `--foreground` the command starts the gateway in the background and
   exits, which ends a container that runs nothing else. In the foreground the
   gateway writes to the container's own output, where the runtime's log
   command shows it.

6. **Check the sandbox.** Run `swage gateway status` in the container. It warns
   where commands cannot be sandboxed here, or where the kernel leaves
   something open. If it does, go back to step 4, or see [Where the sandbox
   cannot run](#where-the-sandbox-cannot-run). A notice that your SSH agent has
   no identities is a separate matter: the sandbox works, but Git over SSH has
   no key to use in it. The missing-sandbox warning is given only while Swage's
   own setting for the sandbox is on, so its absence says nothing on an
   installation where you have switched the sandbox off.

   Where there is no warning, the gateway can still give you an explicit
   answer. Ask it from inside the container, where no pairing is needed. The
   answer has no `problem` where the sandbox can run, and `sandbox_enabled` is
   `true` where the installation uses it:

   ```sh
   curl http://127.0.0.1:3000/api/host/sandbox
   ```

7. **Pair each client.** Run `swage gateway pair` inside the container for a
   one-time code and enter it on the client. A browser on the host has to pair
   too: its requests arrive from the container's network, so the gateway
   treats them as another machine's. See [Pairing beyond
   loopback](interfaces-and-tooling.md#pairing-beyond-loopback).

`access = "off"` under `[server]` skips pairing. It admits every program on the
host that can reach the published port, and anything on the container's
network.

## Why the sandbox still matters

A container shields the host. It does not shield the gateway's own data root,
where its secret key, store and configuration live: ordinary commands run as
the gateway's user, beside the mounted volume. The per-turn sandbox hides the
data root from them, apart from what a turn is given there, such as its
session's scratch folder and, to read only, the shipped skills' files and the
folders of the skills active in the turn.

It also keeps them from the gateway's own API, and from the local sockets of
programs that would act for you, such as Docker's. That needs a recent kernel,
and a container runs on its host's; [What a command cannot do as
you](agents-and-permissions.md#what-a-command-cannot-do-as-you) says which, and
the warning in step 6 names what this one cannot refuse.

## Where the sandbox cannot run

The first three [ways of running](../README.md#choose-how-agents-run) try
to start a sandbox by default. If that fails, [an attended session can ask
to continue](agents-and-permissions.md#a-machine-that-cannot-sandbox).
**No limits** runs commands without the sandbox from the start.

[Administrator commands](guides/run-administrator-commands.md) run outside
the sandbox even when it is on. If you must switch it off, deny all three
command tools to keep them from running beside the data root.

```toml
[sandbox]
enabled = false

[tools]
deny = ["shell", "python_execute", "administrator_command"]
```

The install's `deny` list holds for every turn, whatever a topic or an agent
sets, and each turn's record says the sandbox was off (`sandbox_disabled`).

`shell_read_only` and `shell_list_only`, which look at the turn's own folders
and change nothing, stay (`shell_list_only` sees names in those folders,
saved tool results and, under Landlock, system files such as `/usr` and
`/etc`, without reading files in the turn's folders). Where the container's
kernel can't hold a whole shell to that, Swage carries out listing names
(`ls`, `rg --files`), searching contents (`rg`, in `shell_read_only` alone)
and continuing a saved result, with no system-file reads. Add both to the
list for no commands at all.

Do both. With the sandbox off and the tools still granted, ordinary commands can read
and change everything in the data root, and by default nothing asks before
they run, so a web page or a repository an agent reads could steer them.
Neither of these takes the place of the denial:

- **Asking before changes by default** (`ask_before_changes = true`). The
  person in the conversation can switch it off without a question, or allow
  the command, and a topic's own `permission_preset` replaces it.
- **A review** (`require_approval = ["shell", "python_execute", "administrator_command"]`). You can
  allow the call. **No limits** and skipping questions both bypass this
  review. **Ask me before it changes anything** still applies if selected.
