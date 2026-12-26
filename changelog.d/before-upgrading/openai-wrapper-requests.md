- If your plugin wraps provider calls and reads request or reply bodies,
  check that it handles the Responses API. An OpenAI provider at OpenAI’s
  own address now uses that API by default. The request carries `input`
  in place of `messages`, and the reply carries `output` in place of
  `choices`.
