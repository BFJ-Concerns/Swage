- Set **Sites the browser opens without asking** in **Settings → Security**
  or in a topic’s security settings. Previously you had to edit
  `tools.browser.allow_hosts` in `config.toml`. A host named in full among
  those commands may reach also counts, but a pattern such as `*.example.org`
  does not. Sites on the list of what waits for your yes still need approval
  when the list applies. You can enter an IPv6 address such as `::1` there
  without brackets.
