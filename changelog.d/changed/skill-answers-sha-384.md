- A remembered answer for a skill is kept against the SHA-384 of the
  skill's files, where it was SHA-256. Upgrading takes the digest again for
  each answer whose skill is unchanged, and for a shipped skill compares the
  answer with the files this release restores. Where a skill's files cannot
  be read, the gateway does not start and keeps every answer, and starting
  it again once they can be read carries them.
