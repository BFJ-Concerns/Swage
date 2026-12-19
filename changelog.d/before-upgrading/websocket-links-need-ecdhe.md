- **A gateway reached over `wss://` through a proxy with old TLS settings:**
  since 0.0.7 the command line's and a device's WebSocket links to a
  gateway use rustls, not the system's OpenSSL. They connect only to a
  server that offers TLS 1.2 or 1.3 with an ECDHE or post-quantum key
  exchange and an AEAD cipher suite. A server or reverse proxy in front of a
  gateway that offers only DHE or RSA key exchange, only CBC suites, or only
  TLS 1.0 or 1.1, was reached before 0.0.7 and is refused now. The 0.0.7
  notes said nothing that connected before is refused, which is wrong for
  such a server. Check the TLS settings of anything in front of a gateway
  you reach over `wss://`.
