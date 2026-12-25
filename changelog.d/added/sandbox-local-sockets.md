- **Local sockets**, under Settings → Security, lists the sockets sandboxed
  commands may connect to, such as a database's, for the whole installation
  or a topic. A folder listed there lets them reach the sockets in it, and
  shows them no other file of a folder the sandbox hides. Where the sandbox's network is `proxy`, **Hosts reached without
  asking** is there too. An agent granted `security_settings` can change
  both. Changes to either list, and to the environment variables passed to
  commands, appear in Activity.
