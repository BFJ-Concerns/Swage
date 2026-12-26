- Swage connects to a server that has TLS 1.2 but only its older algorithms:
  RSA or finite-field Diffie-Hellman key exchange, CBC cipher suites, or SHA-1
  signatures. It refused them before, though current Windows, Debian and Ubuntu
  systems connect to them. A server that has stronger algorithms still gets
  them, post-quantum ones first.
