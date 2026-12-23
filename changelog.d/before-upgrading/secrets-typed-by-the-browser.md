- If an agent signs in to a website with a stored secret, check that
  secret's scope and kind. The browser types a secret only where its
  `scope_kind` is `global`, or is `site` with that website's address as its
  `scope_id`. It never types a provider key, channel token, device
  credential, plugin secret or sign-in token, whatever the scope. Create a
  secret that is kept otherwise again as a `password` with the `site` scope.
  An answer that lets the browser type without asking no longer covers
  typing a secret: Swage asks about each secret on each site.
