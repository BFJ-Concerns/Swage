import { rm } from "node:fs/promises";
import { join, resolve } from "node:path";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { makeScratchDir } from "./scratch-root.mjs";

const playwrightCli = resolve("node_modules/@playwright/test/cli.js");
const invocationDir = await makeScratchDir("swage-browser-e2e-");
const child = spawn(process.execPath, [playwrightCli, "test", ...process.argv.slice(2)], {
  stdio: "inherit",
  env: {
    ...process.env,
    SWAGE_E2E_INVOCATION_DIR: invocationDir,
    SWAGE_E2E_RESULTS_DIR: join(invocationDir, "playwright-results"),
  },
});

try {
  const [exitCode] = await once(child, "close");
  process.exitCode = exitCode ?? 1;
} finally {
  await rm(invocationDir, { recursive: true, force: true });
}
