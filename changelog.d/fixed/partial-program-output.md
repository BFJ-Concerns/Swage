- Shell and Python calls keep the output collected before Stop or a time
  limit, and say when output could not all be collected and why. A stopped
  call that cannot answer within the moment a Stop gives returns no output,
  though what it changed stays changed. Python exceptions show what the
  program printed alongside the traceback. A long Python printout is saved
  as the bytes the program wrote, and the gateway holds only a bounded part
  of it in memory. Output holding bytes that are not UTF-8 is saved
  exactly and marked, however short it is. A saved stream that is not plain
  text keeps its path without offering a text read that would fail.
