- When Swage cannot read an API key on this machine, the key field in
  **Settings → Providers**, the startup log and the conversation say why and
  that no request went out. A provider that refuses a key part-way into its
  reply is no longer tried again. The key field shows the refusal in place of
  the stored mark. This includes Google, which gives a different answer for an
  unknown key, and OpenRouter, which lists its models whatever the key. An
  address that needs a key before one has been entered asks for one.
