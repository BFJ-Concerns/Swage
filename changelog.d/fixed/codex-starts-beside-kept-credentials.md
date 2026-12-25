- Codex works on a computer that keeps AWS or Kubernetes credentials. Every
  turn on a Codex model failed with "bwrap: Can't create file" where
  `~/.aws/credentials`, `~/.aws/config` or `~/.kube/config` existed, where the
  gateway's `XDG_RUNTIME_DIR` was a folder inside `/run/user/<uid>`, or once
  you had allowed a single private file, such as `~/.netrc`, to be written.
  What is hidden from Codex stays hidden.
