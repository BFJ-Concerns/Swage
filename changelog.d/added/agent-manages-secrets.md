- An agent granted the new `secret` tool can list the stored secrets,
  never with their values, store a secret whose value it gives or has
  generated, rotate a stored secret by giving its new value, and revoke,
  restore or check one. No answer gives it a secret's value: a generated
  value is shown to no one and is used
  through the secret, by a plugin granted it or a tool given its
  `secret://` reference. A secret read from the gateway's environment or a
  file on its host stays yours to register and to point elsewhere. A
  wildcard grant does not include it.
