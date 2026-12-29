---
description: Running a gateway in a container — data volume, bind address and published port, client pairing, what the per-turn sandbox needs, and the settings that deny commands where it cannot run
---

# Run in a container

| Setting | Value |
|---|---|
| `SWAGE_HOME` | A directory on a mounted volume; holds the store, `config.toml`, `secrets/managed-secret.key` and `run/`. With `--foreground` no log file is written: the output is the container's |
| Binary | A release build (`just install <dir>` or `just release`), which embeds the web UI; a debug build answers a browser with 503 where its build machine's `frontend/dist` is absent. x86-64 with glibc |
| Launch record | A writable directory outside `SWAGE_HOME`: `$XDG_RUNTIME_DIR/swage-launches`, else `/run/user/<uid>/swage-launches`, else `~/.local/state/swage-launches`. The first candidate outside the data root is used. A failure to resolve or create it stops the start. `/run/user/<uid>` is considered only if it exists |
| `[server] host`, `port` | `0.0.0.0` and the port to publish. An address in the data root's `service.json` overrides them: `swage gateway clear-defaults`, or `--host` and `--port` on the start |
| Published port | To the host's loopback only: `-p 127.0.0.1:3000:3000` |
| Container permissions | Creating user namespaces, which bubblewrap needs and a runtime's default security profile commonly withholds |
| Installed in the container | `bwrap`, and a CA certificate store, without which no HTTPS connection can be made |

- Run `swage gateway start --foreground` as the container's main process;
  without the flag the command detaches and exits.
- `swage gateway status` and the log at start warn where the machine cannot
  sandbox while the install's `[sandbox] enabled` is true, or where the kernel
  leaves a gap for some turn that is sandboxed. Where the sandbox works but
  the SSH agent offered to commands holds no key, they say so in a separate
  notice: load a key with `ssh-add` if commands need Git over SSH, else ignore
  it. With `enabled` false on a machine that cannot sandbox, `status` does not
  mention it and the log says so at info level. `GET /api/host/sandbox`
  answers either way: `problem` is absent where the sandbox can run,
  `sandbox_enabled` is the install's setting, and `limits` lists the gaps.
- Every client pairs, a browser on the host included: bound to `0.0.0.0` the
  access gate exempts loopback only, and a request through the published port
  arrives from the container's network. Issue a code with
  `swage gateway pair` inside the container. `[server] access = "off"` skips
  pairing for everything that can reach the port. See [Access gate beyond
  loopback](interfaces-and-tooling.md#access-gate-beyond-loopback).
- The container does not replace the sandbox: ordinary commands run as the gateway's
  user beside the mounted data root, which only the sandbox hides. The
  sandbox also refuses the gateway's API and local sockets, as far as the
  host's kernel and the container's seccomp profile allow; the report at start
  names what is not refused. See [Refusing what acts as the
  person](agents-and-permissions.md#refusing-what-acts-as-the-person).

All presets except `unrestricted` request the sandbox when enabled.
If it cannot start, an attended turn can ask to continue without it.
Unattended turns fail unless `sandbox.allow_degraded_execution` permits
running without isolation. Deny [`administrator_command`](interfaces-and-tooling.md#administrator-commands)
separately. It runs outside the sandbox even when enabled. To disable the
sandbox and deny all three command tools, set both:

```toml
[sandbox]
enabled = false

[tools]
deny = ["shell", "python_execute", "administrator_command"]
```

`enabled = false` alone leaves commands free to read and change the data root;
turns record `sandbox_disabled`. The install's `deny` holds for every turn.
With `ask_before_changes = true` a person can still allow a call or turn
that setting off, and a topic's own `permission_preset` replaces it.
**No limits** and skipping questions both bypass `require_approval`.
