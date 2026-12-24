- If an agent has granted a plugin a stored secret, check the plugin's
  secrets on the Plugins page after upgrading. 0.1.0 let such a plugin go on
  reading a secret after you had given it a value of your own, so the
  upgrade takes back every grant an agent made of a secret that is yours. A
  secret an agent stored counts as yours if you have rotated it, if it came
  from a recovery import, or if the conversation it was stored in has been
  deleted, since nothing then shows that the value is still the agent's. A
  grant you made stays. If a plugin still needs a grant that was taken back,
  make it again on the Plugins page. The audit trail records each one as
  `secret_revoked`, with the source `upgrade`.
