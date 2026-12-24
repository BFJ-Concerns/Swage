- `POST /api/onboarding/channels/link-codes` refuses a code for any
  integration but `telegram`. If a script of yours asks for one for
  `dev_dm` or `dev_thread`, remove that step: nothing ever took such a code.
