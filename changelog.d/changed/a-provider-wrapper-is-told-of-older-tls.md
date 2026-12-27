- A provider wrapper plugin can be told of a connection to an older server. In
  the connection's `tls`, `version` can now also be `"1.1"` or `"1.0"`, and
  `group` can be `null`, where the server exchanged keys with RSA or in a finite
  field of its own.
