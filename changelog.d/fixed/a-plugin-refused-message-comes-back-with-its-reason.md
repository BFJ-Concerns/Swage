- A message a plugin refuses comes back to the message box, and the
  conversation says why in the plugin's own words. A message sent to an idle
  session used to stay in the conversation as "sending" beneath its refusal,
  the conversation said "Request failed. See Full error for details." with a
  link to the providers, and every other session then said that a message
  had not been sent. API clients are told with `message_refused` for such a
  message too, and the account of the refusal carries the reason as
  `refused_because`.
