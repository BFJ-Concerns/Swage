- A provider wrapper is told which peer a request will reach before the
  request leaves: the address, and over TLS the session's version, group
  and cipher suite, the peer's certificates, the SHA-384 digest of its
  public key and the RFC 9266 channel binding. A wrapper's package can
  also declare paths where a provider publishes evidence about itself.
  The gateway reads each one over the same connection, records the read
  and hands the wrapper the answer. A request the wrapper lets go then
  leaves on that connection and on no other, so a wrapper can refuse a
  provider whose attestation evidence is missing, stale or bound to
  another connection. **Settings → Providers** lists beside each placed
  wrapper the paths it has read from every provider.
