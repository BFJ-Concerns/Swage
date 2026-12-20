- An agent granted `settings` can read and change what the Settings pages for
  providers, generation, voice and tools save: a provider and its models,
  the default model, a generation preset, the speech models, and settings
  such as web search and how many days pass before a session is archived.
  It names only what it changes, and the change is checked, applied and
  recorded against its conversation as the same change made on the page
  is. It reads a provider's or the search backend's address by its origin
  alone and a provider's key only as whether there is one. It cannot
  attach a key the install already holds to a provider, change where or
  how a provider holding one sends it, choose the Python interpreter or
  browser the gateway runs, or add hosts its browser may reach. It points a
  provider or web search only at a public address or one the person has
  already given a provider or web search, and every later call to an
  address an agent set reaches only a public address, or the host and
  port the person already uses, wherever the address comes to lead. No
  address this machine holds counts as public, a global IPv6 address
  included. No
  plugin that builds the requests to such an address, or stands around
  them, is handed a secret the person granted it. Settings
  marks such an address until the person chooses to trust it. A wildcard grant does not include it.
- An install upgraded from 0.0.7 whose `config.toml` holds the
  `configuration` tool bundle as that release shipped it now has
  `settings`, `skill`, `channel` and `turn_graph` in it, as a new install
  does, and an agent granted the bundle gains them. A bundle you changed
  is kept as you set it.
