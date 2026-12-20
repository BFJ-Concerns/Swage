- A model on an OpenAI Responses provider can call a tool with only the
  arguments it needs. Each tool was sent as strict, which made the model fill
  in every argument, so a tool whose arguments are optional or exclude one
  another, such as the file reader and the surface writer, refused the call.
