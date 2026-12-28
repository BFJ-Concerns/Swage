- If you remove a list of sockets, hosts or approvals from `config.toml` by
  hand, an agent you let change security settings can edit or reset that list
  before a restart. It was refused each time as changed elsewhere. A save
  that takes back a hand edit is now recorded in the audit trail and shown in
  other open pages.
