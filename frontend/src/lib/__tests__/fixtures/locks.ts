/** The browser's locks: each held by one page at a time, in the order asked. */
export function lockManager(): LockManager {
  const tails = new Map<string, Promise<unknown>>();
  return {
    request(name: string, held: () => Promise<unknown>) {
      const turn = (tails.get(name) ?? Promise.resolve()).then(held);
      tails.set(name, turn.catch(() => undefined));
      return turn;
    },
  } as unknown as LockManager;
}
