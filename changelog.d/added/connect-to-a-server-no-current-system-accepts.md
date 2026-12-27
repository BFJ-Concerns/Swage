- You can have Swage connect to a server too old for any current system, such
  as one whose only cipher suites use RC4. Add it under **Settings → Tools →
  Old servers**, or to `old_servers` under `[connections]` in `config.toml` for
  `swage run` and a device's link to its gateway. It holds for that server
  alone, and someone on the network between could then read or change what is
  sent to it. Remove the line to take it back. Until you add it, the error says
  what the server offers and where to allow it.

  This doesn't reach servers that have only SSL 3.0 or older, or only cipher
  suites that use single DES, are export-grade, encrypt nothing or check no
  certificate. The OpenSSL that Swage speaks to old servers with no longer has
  the first three, and Swage never offers the others.
