- **A placed provider wrapper and a proxy named in the environment:** a
  call under a wrapper goes straight to its provider's endpoint, on a
  connection the gateway opens for that call alone, and no longer through
  `HTTPS_PROXY` or the other proxy variables. If your machine reaches its
  providers only through such a proxy, calls under a placed wrapper will
  fail to connect. An endpoint that cannot be reached, or whose
  certificate cannot be verified, now fails the call before any wrapper
  is asked, so a wrapper that logs every call no longer sees those.
