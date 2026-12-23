- An agent's settings and question tools no longer change a conversation's
  permission preset. `security_settings` with session scope reads the preset and
  refuses to change it, and `pending_question` cannot allow another
  conversation's switch to unrestricted. An agent asked for either tells
  you where to do it.
