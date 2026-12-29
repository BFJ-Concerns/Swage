- **Check the wildcard in Settings → Tools → Tool allow rules.** The default
  `*` now includes eight tools that 0.4.0 required you to name.
  `security_settings`, `settings`, `channel` and `turn_graph` can change your
  setup. `secret` manages credentials. `conversation_turn`,
  `pending_question` and `workflow_question` can act on your behalf. Before
  upgrading, put any you want to withhold under **Tool deny rules** on the
  same page.
