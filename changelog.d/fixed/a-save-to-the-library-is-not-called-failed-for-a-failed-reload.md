- Saving a surface to the library, or removing an entry from it, counts as
  done even if the library could not be read again afterwards. A removal
  used to be reported as failed though the entry was gone, and a save left
  its form open with nothing said, so saving again made a second entry.
