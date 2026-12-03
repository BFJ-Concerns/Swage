import { mkdir, mkdtemp, readdir, rm } from "node:fs/promises";
import { homedir } from "node:os";
import { join, resolve } from "node:path";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { makeScratchDir } from "./scratch-root.mjs";

const playwrightCli = resolve("node_modules/@playwright/test/cli.js");
const invocationDir = await makeScratchDir("swage-browser-e2e-");
let resultsRoot;
let retainResults = false;

try {
  const stateHome = process.env.XDG_STATE_HOME || join(homedir(), ".local", "state");
  const resultsParent = resolve(stateHome, "swage", "test-results");
  await mkdir(resultsParent, { recursive: true, mode: 0o700 });
  resultsRoot = await mkdtemp(join(resultsParent, "browser-e2e-"));
  // Use the retained path from the start so Playwright's trace links stay valid.
  const resultsDir = join(resultsRoot, "playwright-results");
  const child = spawn(process.execPath, [playwrightCli, "test", ...process.argv.slice(2)], {
    stdio: "inherit",
    env: {
      ...process.env,
      SWAGE_E2E_INVOCATION_DIR: invocationDir,
      SWAGE_E2E_RESULTS_DIR: resultsDir,
    },
  });
  const [exitCode] = await once(child, "close");
  process.exitCode = exitCode ?? 1;
  if (process.exitCode !== 0) {
    const entries = await readdir(resultsDir).catch((error) => {
      if (error.code === "ENOENT") return [];
      throw error;
    });
    retainResults = entries.length > 0;
    if (retainResults) console.error(`Browser test failure results retained in ${resultsDir}`);
  }
} finally {
  try {
    await rm(invocationDir, { recursive: true, force: true });
  } finally {
    if (resultsRoot && !retainResults) await rm(resultsRoot, { recursive: true, force: true });
  }
}
