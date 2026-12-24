- Agents' sandboxed commands are refused local (Unix) sockets. If they use
  Docker, Podman, a database, the Nix daemon or another service through its
  socket, add its path, such as `/run/postgresql`, to **Local sockets** under
  Settings → Security once you have upgraded. Naming Docker's socket lets a
  command do anything on the machine that Docker can. Your SSH agent needs
  no entry.
