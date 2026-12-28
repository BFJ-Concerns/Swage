- When Telegram takes a reply but Swage gets no confirmation, the
  conversation and Settings → Channels say it may have arrived. The
  conversation also says when Telegram confirmed the start of a long
  reply and a later part could not be confirmed. The delivery log now
  includes the outcome for each destination.
  When any destination received the reply or may have it, direct-message
  and thread requests return HTTP 202 with separate lists of successful
  routes (`delivered_to`), unconfirmed deliveries (`uncertain_to`) and
  failures (`failed_to`).
