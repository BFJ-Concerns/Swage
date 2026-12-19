- Before stopping the gateway, `gateway restart` checks provider placement
  and verifies that the directory selected for the next start belongs to
  the running gateway, including when systemd starts the replacement.
