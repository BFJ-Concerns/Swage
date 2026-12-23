- Agents' sandboxed commands are refused local (Unix) sockets. If they use
  Docker, Podman, a database, the Nix daemon or another service through its
  socket, name it under `[sandbox]` in `config.toml`, for example
  `local_sockets = ["/run/postgresql"]`. Naming Docker's socket lets a
  command do anything on the machine that Docker can. Your SSH agent needs
  no entry.
