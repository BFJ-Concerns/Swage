// @vitest-environment node
// @ts-expect-error Vitest supplies Node APIs; the application has browser types.
import { fork } from "node:child_process";
// @ts-expect-error Vitest supplies Node APIs; the application has browser types.
import { once } from "node:events";
// @ts-expect-error Vitest supplies Node APIs; the application has browser types.
import { fileURLToPath } from "node:url";
import { expect, it } from "vitest";

it("serves the agent-picker fixture when the prompt carries a platform time", async () => {
  const provider = fork(fileURLToPath(new URL("../../../e2e/mock-provider.mjs", import.meta.url)), {
    stdio: ["ignore", "ignore", "inherit", "ipc"],
  });
  const stopped = once(provider, "exit");
  try {
    const [{ port }] = await once(provider, "message");
    const response = await fetch(`http://127.0.0.1:${port}/v1/messages`, {
      method: "POST",
      body: JSON.stringify({
        stream: true,
        messages: [{ role: "user", content: [
          { type: "text", text: "Create a preferred agent" },
          { type: "text", text: "\n\n[Platform note: this message reached you on Thursday 2026-12-10 at 23:06:00 UTC.]" },
        ] }],
      }),
    });
    expect(await response.text()).toContain("create-e2e-agent");
  } finally {
    provider.kill();
    await stopped;
  }
});
