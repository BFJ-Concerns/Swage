- `gateway restart` ignores unrelated settings in the systemd manager's
  environment, including values with backslashes, when determining where
  the service will start.
