- `DELETE /api/conversations/{id}` and `DELETE /api/topics/{id}` answer 200
  with what the deletion did: the work it stopped, the folders it removed and
  kept, and the schedules deleted with it. They used to answer 204 with no
  body. An agent that deletes a conversation or a topic reads the same
  answer, where it was told only `"status": "done"`.
