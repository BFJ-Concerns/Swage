- Set **Sites the browser opens without asking** in **Settings → Security**
  or in a topic’s security settings. Previously you had to edit
  `tools.browser.allow_hosts` in `config.toml`. A host named in full among
  those commands may reach also counts, but a pattern such as `*.example.org`
  does not. In **Sites the browser opens without asking**, put brackets
  around IPv6 addresses, for example `[::1]`. The separate **What waits for
  your yes** list takes precedence when it applies. Its `waits_for_yes`
  entries also accept bare IPv6 addresses, for example `site:::1`.
