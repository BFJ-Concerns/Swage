- **Copy any retired skills you want to keep before you first start the
  new version.** Swage replaces the whole `generated/shipped-skills`
  folder at startup. It no longer supplies `assembly`, `commission`,
  `maestro`, `shakedown` or `project-docs`.
  In your 0.4.0 data folder (`~/.swage` unless you set `SWAGE_HOME`),
  copy the folders you need from `generated/shipped-skills` into
  `skills`, keeping their names and everything inside them. Create
  `skills` if needed. If a folder already exists there, compare the
  two before copying so you keep your own changes.
  For Assembly, you should end up with `skills/assembly/SKILL.md` and
  its accompanying files. Copy `maestro` and `shakedown` too for the
  work Assembly hands to them, and `project-docs` for Assembly’s
  `docs-update` workflow.
  After upgrading, check **Settings → Skills**. Swage keeps your choice
  by name and switches local copies on by default. Permission you gave
  for the original skill folder doesn’t cover the copy.
  Agents ask for skills by folder name and workflows by file name
  without `.js`, such as `driver-wave` in Shakedown. Without a copy,
  an agent set up with that skill works without it, but a workflow or
  delegated worker that explicitly requests it can’t start that step.
