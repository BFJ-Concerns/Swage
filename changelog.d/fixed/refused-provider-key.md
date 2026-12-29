- Once a server refuses a key, Swage holds back further requests with
  that key to that server during the turn. This includes summaries,
  delegated work, workflows and end hooks. Model checks under way on
  that account stop asking further questions. A worker in an independent
  workflow skips a fallback that would send the same key to that server.
  A new message can try again.
