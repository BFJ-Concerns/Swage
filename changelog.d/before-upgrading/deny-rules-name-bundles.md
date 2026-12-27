- Check **Settings → Tools → Tool deny rules** and any deny lists in
  configuration files, agent definitions or task definitions. A bundle name
  now withholds every tool in that bundle, even where another rule allows it.
  In a definition, the name means the definition's own bundle if it has one
  by that name, or else the one in **Settings → Tools**. If a tool has the
  same name, the rule withholds that tool too.
