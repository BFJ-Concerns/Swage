- A command an agent runs in the sandbox can no longer act as you on the
  machine it runs on. With the network open, it could call the gateway's own
  API to read stored secrets, answer approvals or change settings, and could
  start programs outside the sandbox through your session bus or Docker. The
  sandbox now refuses commands, Python runs, skill scripts and plugin
  processes the gateway's port and your local sockets under every
  `sandbox.network` setting. Where the machine's kernel is too old to refuse
  them, `swage gateway status` and the web UI say so.
