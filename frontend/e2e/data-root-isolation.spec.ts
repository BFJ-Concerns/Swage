// The launcher, gateway, memory assembly, provider transport and browser are live.
import { access, mkdir, readFile, rm, writeFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { expect, test, type Page } from "@playwright/test";
import { startIsolatedStack } from "./isolated-stack";

for (const outcome of ["success", "provider failure", "gateway crash"] as const) {
  test(`browser stack confines memory and cleans up after ${outcome}`, async ({ browser }) => {
    const { root: invocation, baseUrl, exited, stop } = await startIsolatedStack("swage-memory-isolation-");
    const state = join(invocation, "state");
    let page: Page | undefined;
    try {
      page = await browser.newPage();
      const memory = join(state, "general/memory/profile.md");
      await mkdir(dirname(memory), { recursive: true });
      const marker = `memory belongs to ${invocation}`;
      await writeFile(memory, `summary: Isolated profile\n\n${marker}\n`);
      await page.goto(baseUrl);
      await page.getByRole("region", { name: "Start a session" })
        .getByRole("button", { name: "Start", exact: true }).click();
      const prompt = outcome === "provider failure" ? "controlled provider failure" : "read my isolated profile";
      await page.getByRole("textbox", { name: "Message" }).fill(prompt);
      await page.getByRole("button", { name: "Send" }).click();
      if (outcome === "provider failure") {
        await expect(page.getByRole("alert")).toContainText("Controlled provider failure");
      } else {
        await expect(page.getByLabel("Assistant message")).toContainText("response reached the browser.");
      }
      const requests = await readFile(join(invocation, "provider-requests.jsonl"), "utf8");
      expect(requests).toContain(marker);
      expect(await readFile(memory, "utf8")).toContain(marker);
      if (outcome === "gateway crash") {
        const metadata = JSON.parse(await readFile(join(state, "run/metadata.json"), "utf8")) as { pid: number };
        process.kill(metadata.pid, "SIGKILL");
        expect(await exited).not.toBe(0);
      }
    } finally {
      await page?.close();
      await stop();
      try {
        await expect(access(state)).rejects.toThrow();
      } finally {
        await rm(invocation, { recursive: true, force: true });
      }
    }
  });
}
