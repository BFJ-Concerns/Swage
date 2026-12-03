import { spawn } from "node:child_process";
import { rm } from "node:fs/promises";
import { fileURLToPath } from "node:url";
import { makeScratchDir } from "./scratch-root.mjs";

export async function startIsolatedStack(prefix = "swage-browser-e2e-isolation-") {
  const root = await makeScratchDir(prefix);
  const child = spawn(process.execPath, [fileURLToPath(new URL("./run-stack.mjs", import.meta.url))], {
    stdio: ["ignore", "pipe", "pipe", "ipc"],
    env: {
      ...process.env,
      SWAGE_E2E_INVOCATION_DIR: root,
      SWAGE_E2E_GATEWAY_PORT: undefined,
      SWAGE_E2E_PROVIDER_PORT: undefined,
    },
  });
  let output = "";
  function capture(chunk: Buffer) {
    output = (output + chunk.toString()).slice(-16_000);
  }
  child.stdout?.on("data", capture);
  child.stderr?.on("data", capture);
  const exited = new Promise<number | null>((done) => child.once("close", done));

  async function stop() {
    if (child.exitCode === null && child.signalCode === null) child.kill("SIGTERM");
    await exited;
  }

  try {
    const baseUrl = await new Promise<string>((resolve, reject) => {
      const timeout = setTimeout(() => {
        reject(new Error(`Isolated browser stack startup timed out:\n${output}`));
      }, 25_000);
      child.once("error", (error) => {
        clearTimeout(timeout);
        reject(error);
      });
      void exited.then((code) => {
        clearTimeout(timeout);
        reject(new Error(`Isolated browser stack exited (${code}):\n${output}`));
      });
      child.once("message", (message: { baseUrl: string }) => {
        clearTimeout(timeout);
        resolve(message.baseUrl);
      });
    });
    return { baseUrl, root, exited, stop };
  } catch (error) {
    await stop();
    await rm(root, { recursive: true, force: true });
    throw error;
  }
}
