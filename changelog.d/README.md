# Changelog entries

A change that people using Swage will notice carries its changelog entry as
a file of its own here, so two changes never edit the same lines of
`CHANGELOG.md`. A release runs `just gather-changelog`, which moves every
entry into `CHANGELOG.md`'s Unreleased section, oldest first, and deletes the
files; the release then names that section.

Put the entry in the directory for its section:

| Directory | Heading in `CHANGELOG.md` |
|---|---|
| `before-upgrading/` | Before upgrading: what to check or do before moving a data root to this release, a break included |
| `added/` | Added |
| `changed/` | Changed |
| `removed/` | Removed |
| `fixed/` | Fixed |

Name the file for the change, such as `fixed/stop-ends-a-preparing-turn.md`,
so that it is unlikely to share a name with another change's entry.

The file holds one list item, written as it will read in `CHANGELOG.md`:
it starts `- `, wraps its continuation lines with two spaces, and has no
heading. To say two things, write two files.

```markdown
- Stop ends a turn that is still preparing its context. A turn stopped
  while Swage was reading a long history could stay pending.
```

`just check-gate` refuses an entry that cannot be gathered, and a file here
that is not an entry.
