- If your plugin wraps provider calls and reads request or reply bodies, check
  that it handles the Responses API. An OpenAI provider at OpenAI’s own
  address now uses that API by default, and so does a compatible server for a
  model that answers only there. The request carries `input` in place of
  `messages`, and a whole reply carries `output` in place of `choices`. A
  streamed reply, as a conversation's is, comes as events named `response.…`.
