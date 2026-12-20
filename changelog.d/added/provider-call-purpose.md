- A provider wrapper's request handler receives `purpose` so it can select
  model listings (`listing`), prompt token counts (`count_tokens`), model responses
  (`round`) or transcription and speech synthesis (`speech`) without
  guessing from the HTTP method.
