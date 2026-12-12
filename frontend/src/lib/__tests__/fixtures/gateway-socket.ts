// A stand-in for gatewaySocketUrl whose address is already known.
//
// A test of a socket client's lifecycle — open, frames, close, backoff — is
// not about reading the page token, so it mocks the module with this: the
// client is handed the address at once, without the token, and dials in
// the same step as before the address was read. The reading itself, and
// what a client does while it waits, are tested on their own.

/**
 * Resolves `then` immediately with `wsBaseUrl` (or the page's), `path` and
 * whatever `query` asks of the socket.
 */
export function gatewaySocketUrl(
  path: string,
  wsBaseUrl?: string,
  query: Record<string, string> = {},
): PromiseLike<string> {
  const asked = new URLSearchParams(query).toString();
  const url = `${wsBaseUrl ?? "ws://localhost"}${path}${asked ? `?${asked}` : ""}`;
  const known: PromiseLike<string> = {
    then(onFulfilled) {
      return Promise.resolve(onFulfilled ? onFulfilled(url) : url) as never;
    },
  };
  return known;
}
