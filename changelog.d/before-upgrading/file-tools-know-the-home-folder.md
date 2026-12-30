- **Check saved instructions that pass `~/` to file tools.** In 0.4.0
  this meant a folder named `~` in the working directory. Look there
  for files written that way. Use `./~/` to keep using that folder.
  On the gateway, `~/` now means the home folder. Give the full path
  from `/` if `HOME` is unset or empty, if the working directory also
  contains a `~` entry, or when writing to a paired device.
