import { mkdir, readFile, rm, writeFile } from "node:fs/promises";
import { rmSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { setTimeout as delay } from "node:timers/promises";
import { chromium } from "@playwright/test";
import { makeScratchDir } from "./scratch-root.mjs";

const frontendDir = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const repoDir = resolve(frontendDir, "..");
const invocationDir = process.env.SWAGE_E2E_INVOCATION_DIR
  ?? await makeScratchDir("swage-browser-e2e-");
const ownsInvocationDir = process.env.SWAGE_E2E_INVOCATION_DIR === undefined;
const gatewayPort = Number(process.env.SWAGE_E2E_GATEWAY_PORT ?? "0");
await mkdir(invocationDir, { recursive: true });
// The gateway reads and writes memory beneath SWAGE_HOME, including
// general/memory and topics/*/memory. Give both scopes this run's root.
const swageRoot = join(invocationDir, "state");
await mkdir(swageRoot, { recursive: true });
const gatewayEnvironment = { ...process.env, SWAGE_HOME: swageRoot };
for (const key of ["HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_RUNTIME_DIR"]) {
  const directory = join(swageRoot, "gateway-environment", key);
  await mkdir(directory, { recursive: true, mode: 0o700 });
  gatewayEnvironment[key] = directory;
}

const children = [];
function start(command, args, options = {}) {
  const child = spawn(command, args, { stdio: "inherit", ...options });
  children.push(child);
  child.once("exit", (code, signal) => {
    if (!stopping) {
      console.error(`${command} exited before the E2E suite (${signal ?? code})`);
      void stop(code || 1);
    }
  });
  child.once("error", (error) => {
    console.error(`Could not start ${command}: ${error.message}`);
    void stop(1);
  });
  return child;
}

let stopping = false;
async function stop(code = 0) {
  if (stopping) return;
  stopping = true;
  for (const child of children) child.kill("SIGTERM");
  await Promise.all(children.map((child) => (child.exitCode !== null || child.signalCode !== null || child.pid === undefined)
    ? Promise.resolve()
    : new Promise((done) => child.once("exit", done))));
  await rm(swageRoot, { recursive: true, force: true });
  if (ownsInvocationDir) await rm(invocationDir, { recursive: true, force: true });
  process.exit(code);
}

process.on("SIGTERM", () => void stop());
process.on("SIGINT", () => void stop(130));
process.on("disconnect", () => void stop());
process.on("exit", () => {
  for (const child of children) child.kill("SIGTERM");
  rmSync(swageRoot, { recursive: true, force: true });
  if (ownsInvocationDir) rmSync(invocationDir, { recursive: true, force: true });
});

const provider = start(process.execPath, [join(frontendDir, "e2e/mock-provider.mjs")], {
  stdio: ["ignore", "inherit", "inherit", "ipc"],
  env: {
    ...process.env,
    SWAGE_E2E_PROVIDER_REQUESTS: join(invocationDir, "provider-requests.jsonl"),
  },
});
const [{ port: providerPort }] = await once(provider, "message");

await writeFile(join(swageRoot, "config.toml"), `
# Named, so that no journey is met by the question a new install asks.
permission_preset = "workspace"

[server]
host = "127.0.0.1"

[providers]
default = "e2e"

[providers.entries.e2e]
protocol = "anthropic"
api_key_env = "SWAGE_E2E_PROVIDER_KEY"
base_url = "http://127.0.0.1:${providerPort}"

[models]
default = "e2e-model"

[models.entries.e2e-model]
provider_id = "e2e"
model_id = "claude-opus-4-6"

[models.entries.preferred-model]
provider_id = "e2e"
model_id = "preferred-model"

[sandbox]
enabled = false
allow_degraded_execution = true

[tools]
allow = ["*"]
deny = []
require_approval = ["shell"]
`);

// `just test-e2e` names the executable Cargo built; a run started by hand
// takes the default target directory's debug build.
const gatewayBinary = process.env.SWAGE_E2E_GATEWAY
  ?? join(resolve(repoDir, process.env.CARGO_TARGET_DIR ?? "target"), "debug/swage");
const gateway = start(gatewayBinary, [
  "--server-mode", "gateway", "start", "--host", "127.0.0.1", "--port", String(gatewayPort),
], {
  cwd: repoDir,
  env: {
    ...gatewayEnvironment,
    // The browser the gateway's agents use, which a journey may drive.
    SWAGE_BROWSER_BIN: process.env.SWAGE_BROWSER_BIN ?? chromium.executablePath(),
    SWAGE_E2E_PROVIDER_KEY: "test-only",
    SWAGE_MANAGED_SECRET_KEY: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
  },
});

async function waitForGateway() {
  const metadataPath = join(swageRoot, "run/metadata.json");
  const deadline = performance.now() + 110_000;
  while (performance.now() < deadline) {
    const metadata = await readFile(metadataPath, "utf8").catch((error) => {
      if (error.code !== "ENOENT") throw error;
      return null;
    });
    if (metadata) {
      const { pid, address } = JSON.parse(metadata);
      if (pid === gateway.pid) {
        const health = await fetch(new URL("/api/health", address), {
          signal: AbortSignal.timeout(1000),
        }).catch(() => null);
        if (health?.ok) return address;
      }
    }
    await delay(50);
  }
  throw new Error(`Gateway did not become healthy using ${metadataPath}`);
}

try {
  const baseUrl = await waitForGateway();
  console.log(`Swage E2E gateway ready at ${baseUrl}`);
  process.send?.({ baseUrl });
} catch (error) {
  console.error(error);
  await stop(1);
}
