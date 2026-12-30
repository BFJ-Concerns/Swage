- **Copy any skills you want to keep before you first start the new
  version.** Swage replaces the whole `generated/shipped-skills` folder
  at startup. In your 0.4.0 data folder (`~/.swage` unless you set
  `SWAGE_HOME`), copy the folders you need from `generated/shipped-skills`
  into `skills`, keeping their names and everything inside them. Create
  `skills` if needed. If a folder already exists there, compare
  the two before copying so you keep your own changes.
  For Assembly, copy `assembly` plus `maestro` and `shakedown` for the work
  it hands to those skills, and `project-docs` for its `docs-update` workflow.
  For Commission, copy `commission`.
  After upgrading, check that the copies are on in **Settings → Skills**.
  Agents ask for skills by folder name and workflows by file name
  without `.js`, such as `driver-wave` in Shakedown. Without a copy,
  an agent set up with that skill works without it, but a workflow or
  delegated worker that explicitly requests it can’t start that step.
