- **The `configuration` tool bundle in your `config.toml`:** a Settings
  save writes every tool bundle into `config.toml`, so an install that
  has saved Settings holds the `configuration` bundle as its release
  shipped it, without `settings`, `skill`, `channel` and `turn_graph`. An
  agent you grant `configuration` gets those four only if you add them:
  under Settings → Tools → Tool bundles, or under `[tools.bundles]` in
  `config.toml`. The same is true of `session_effort` in the
  `session-authoring` bundle for an install that saved Settings before
  0.0.8. A new install has both bundles as shipped.
