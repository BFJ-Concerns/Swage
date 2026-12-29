- **Check saved instructions that pass `~/` to file tools.** On the
  gateway this now means the home folder when `HOME` is set. For a
  folder literally called `~` in the working directory, use `./~/`.
  Look there for files written under 0.4.0. For writes on a paired
  device, give the full path.
