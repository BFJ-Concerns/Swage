- **Check saved instructions that pass `~/` to file tools.** On the
  gateway this now means the home folder when `HOME` is set, and fails
  clearly when `HOME` is unknown rather than creating a `~` folder. For a
  folder literally called `~` in the working directory, use `./~/`; when
  such a folder is present, `~/` is refused as ambiguous until you give
  `./~/` or the full path from `/`. Look in `./~/` for files written under
  0.4.0. For writes on a paired device, give the full path from `/`, or
  `./~/` for a literal `~` folder.
