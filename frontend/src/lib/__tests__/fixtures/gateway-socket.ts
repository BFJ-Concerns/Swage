// A stand-in for gatewaySocketUrl whose address is already known.
//
// A test of a socket client's lifecycle — open, frames, close, backoff — is
// not about reading the page token, so it mocks the module with this: the
// client is handed the address at once, without the token, and dials in
// the same step as before the address was read. The reading itself, and
// what a client does while it waits, are tested on their own.

/** Resolves `then` immediately with the address the test supplied. */
export function gatewaySocketUrl(path: string, wsBaseUrl?: string): PromiseLike<string> {
  return known(`${wsBaseUrl ?? "ws://localhost"}${path}`);
}

export function gatewayConversationSocket(id: string, wsBaseUrl?: string): PromiseLike<{ url: string }> {
  return known({ url: `${wsBaseUrl ?? "ws://localhost"}/api/conversations/${id}/ws` });
}

function known<T>(value: T): PromiseLike<T> {
  return {
    then(onFulfilled) {
      return Promise.resolve(onFulfilled ? onFulfilled(value) : value) as never;
    },
  };
}
