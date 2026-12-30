- An edit keeps spaces at either end of a file name. It could previously
  change another file with the same text. Reads, writes and edits now
  report an invalid path directly when access cannot make it usable.
  A regular file called `~` in the working folder no longer prevents
  access to paths under `~/` in the home folder.
