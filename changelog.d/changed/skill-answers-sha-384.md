- A remembered answer for a skill is kept against the SHA-384 of the
  skill's files, where it was SHA-256. Upgrading takes the digest again for
  each answer whose skill is unchanged. An answer for a skill whose files
  changed after it was given covered nothing and is dropped, recorded in
  the audit trail, so that skill is asked about again.
