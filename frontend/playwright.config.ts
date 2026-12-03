import { mkdirSync } from "node:fs";
import { join } from "node:path";
import { defineConfig } from "@playwright/test";
import { scratchParent } from "./e2e/scratch-root.mjs";

const resultsDir = process.env.SWAGE_E2E_RESULTS_DIR
  ?? join(scratchParent, "swage-browser-e2e-results");

// Chromium also keeps certificates outside its explicit user-data directory.
const browserEnvironment = { ...process.env };
const browserRoot = join(process.env.SWAGE_E2E_INVOCATION_DIR ?? resultsDir, "browser-environment");
for (const key of ["HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_RUNTIME_DIR"]) {
  const directory = join(browserRoot, key);
  mkdirSync(directory, { recursive: true, mode: 0o700 });
  browserEnvironment[key] = directory;
}

export default defineConfig({
  testDir: "./e2e",
  fullyParallel: false,
  workers: 1,
  timeout: 30_000,
  expect: { timeout: 10_000 },
  reporter: "line",
  outputDir: resultsDir,
  use: {
    browserName: "chromium",
    headless: true,
    launchOptions: { env: browserEnvironment },
    trace: "retain-on-failure",
  },
  webServer: {
    command: "node e2e/run-stack.mjs",
    // Playwright uses this captured address as its baseURL fixture.
    wait: { stdout: /^Swage E2E gateway ready at (?<PLAYWRIGHT_TEST_BASE_URL>http:\/\/127\.0\.0\.1:\d+)$/m },
    gracefulShutdown: { signal: "SIGTERM", timeout: 15_000 },
    timeout: 120_000,
    reuseExistingServer: false,
  },
});
