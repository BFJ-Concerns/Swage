- Check hooks, plugins and skills that recognise a choice of starting agent
  by the tool name. New calls use `agent_definition` with `list`,
  `set_default` or `clear_default`, even for agents allowed only `topic`.
  A call can name a topic by name or id. A `list` with `scope` set to
  `global` now lists the installation’s agents. Omit `scope` to keep
  listing the current topic’s agents. Existing `topic` calls still work.
