- A schedule's run sends nothing more once its session is deleted or Swage is
  shutting down. The message on its way is finished, and the parts of a long
  Telegram message that arrived are not sent again. A run whose output had
  reached every destination is no longer recorded as failed when Swage stops
  just then, and the next run does not repeat a warning that was sent.
