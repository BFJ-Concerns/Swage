- The memory curator no longer overwrites a change made to a memory page
  while it was working on that page: it reads the page again and writes
  from what the page then holds.
