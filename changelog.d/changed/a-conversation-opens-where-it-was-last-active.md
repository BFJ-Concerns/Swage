- A conversation that has branches opens on the thread something last
  happened on, which used to be the main thread every time. A branch you
  abandoned is never the one it opens on. Once you choose a thread, the
  page's address names it, `?branch=main` for the main thread, so a reload
  or a copied link comes back to the same thread. A message sent without
  naming a thread, through the API or from a channel or a schedule, still
  goes to the main thread.
