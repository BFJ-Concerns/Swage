- Helpers keep the restrictions on shells they inherit from file tools.
  Combining different file tools could let a helper read files despite
  a rule denying reads. A helper also keeps its own approval timer and
  expiry rule when the sender requires approval for the same shell.
