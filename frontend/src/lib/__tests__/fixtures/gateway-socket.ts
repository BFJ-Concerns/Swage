// A stand-in for gatewaySocketUrl whose address is already known.
//
// A test of a socket client's lifecycle — open, frames, close, backoff — is
// not about reading the page token, so it mocks the module with this: the
// client is handed the address at once, without the token, and dials in
// the same step as before the address was read. The reading itself, and
// what a client does while it waits, are tested on their own.

/** Resolves `then` immediately with `wsBaseUrl` (or the page's) and `path`. */
export function gatewaySocketUrl(path: string, wsBaseUrl?: string): PromiseLike<string> {
  const url = `${wsBaseUrl ?? "ws://localhost"}${path}`;
  const known: PromiseLike<string> = {
    then(onFulfilled) {
      return Promise.resolve(onFulfilled ? onFulfilled(url) : url) as never;
    },
  };
  return known;
}
