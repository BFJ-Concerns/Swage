- When Telegram takes a reply but Swage gets no confirmation, the
  conversation and Settings → Channels say it may have arrived. The
  delivery log now includes the outcome for each destination.
  Direct-message and thread requests return HTTP 202 with `uncertain_to`
  for those destinations and `failed_to` for any others that failed.
