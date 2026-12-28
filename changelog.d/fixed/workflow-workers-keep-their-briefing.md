- A workflow worker keeps its original briefing even if the script edits
  the options it passed in. Calling the worker directly or through its
  session now counts as a turn. The script can close the worker between
  turns, and closing it also ends access through a saved session.
