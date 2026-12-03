// Pairing belongs to this desktop profile and gateway origin.
import fs from "node:fs/promises";
import { constants } from "node:fs";
import path from "node:path";
import { randomUUID } from "node:crypto";

const REMEMBER_OPERATOR = "swage:remember-operator-pairing";
const isOperatorProof = (value) => typeof value === "string" && /^[0-9a-f]{64}$/.test(value);

async function loadOperatorPairing(storagePath) {
  let file;
  try {
    file = await fs.open(storagePath, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
  } catch (error) {
    if (error.code === "ENOENT") return {};
    throw error;
  }
  try {
    const stat = await file.stat();
    if (!stat.isFile() || stat.uid !== process.geteuid() || (stat.mode & 0o7777) !== 0o600 || stat.nlink !== 1) {
      throw new Error("Operator pairing requires a private file.");
    }
    return JSON.parse(await file.readFile("utf8"));
  } finally {
    await file.close();
  }
}

export async function installPairing(session, gatewayUrl, configurationDirectory, contents) {
  const origin = new URL(gatewayUrl).origin;
  const storagePath = path.join(configurationDirectory, "gateway-pairings.json");
  const operatorPath = path.join(configurationDirectory, "operator-pairings.json");
  let operatorTokens = await loadOperatorPairing(operatorPath);
  let tokens;
  try {
    tokens = JSON.parse(await fs.readFile(storagePath, "utf8"));
  } catch (error) {
    if (error.code !== "ENOENT") throw error;
    tokens = {};
  }
  async function remember(file, values) {
    const temporary = `${file}.${randomUUID()}.tmp`;
    try {
      await fs.mkdir(configurationDirectory, { recursive: true, mode: 0o700 });
      await fs.writeFile(temporary, JSON.stringify(values), { mode: 0o600, flag: "wx" });
      await fs.rename(temporary, file);
    } finally {
      await fs.rm(temporary, { force: true });
    }
  }
  contents?.ipc.handle(REMEMBER_OPERATOR, async (event, proof) => {
    if (!event.senderFrame || event.senderFrame !== contents.mainFrame ||
        new URL(event.senderFrame.url).origin !== origin || !isOperatorProof(proof)) {
      throw new Error("Only the paired gateway window can store operator proof.");
    }
    const updated = { ...operatorTokens, [origin]: proof };
    await remember(operatorPath, updated);
    operatorTokens = updated;
  });
  function isGateway(url) {
    const parsed = new URL(url);
    if (parsed.protocol === "ws:") parsed.protocol = "http:";
    if (parsed.protocol === "wss:") parsed.protocol = "https:";
    return parsed.origin === origin;
  }
  function gatewayHeaders(url, supplied = {}, trustedInitiator = false, includeOperator = false) {
    const headers = { ...supplied };
    for (const key of Object.keys(headers)) {
      if (["x-swage-token", "x-swage-operator"].includes(key.toLowerCase())) delete headers[key];
    }
    if (trustedInitiator && isGateway(url)) {
      if (tokens[origin]) headers["X-Swage-Token"] = tokens[origin];
      if (includeOperator && isOperatorProof(operatorTokens[origin])) headers["X-Swage-Operator"] = operatorTokens[origin];
    }
    return headers;
  }
  session.webRequest.onBeforeSendHeaders((details, callback) => {
    // Missing/detached frames have no authority. Health probes use headers()
    // directly in the main process rather than this renderer request hook.
    let trustedInitiator = false;
    try {
      trustedInitiator = new URL(details.frame?.url).origin === origin;
    } catch { /* An absent or opaque initiating frame is untrusted. */ }
    callback({ requestHeaders: gatewayHeaders(details.url, details.requestHeaders, trustedInitiator, true) });
  });
  session.webRequest.onHeadersReceived((details, callback) => {
    const url = new URL(details.url);
    if (!isGateway(details.url) || url.pathname !== "/api/pair" || details.statusCode !== 200) {
      callback({}); return;
    }
    const cookies = Object.entries(details.responseHeaders ?? {})
      .filter(([key]) => key.toLowerCase() === "set-cookie").flatMap(([, values]) => values);
    const cookie = cookies.find((value) => value.startsWith("swage_token="));
    if (!cookie) { callback({}); return; }
    const token = cookie.slice("swage_token=".length).split(";", 1)[0];
    const updated = { ...tokens, [origin]: token };
    void remember(storagePath, updated).then(
      () => {
        tokens = updated;
        callback({});
      },
      () => {
        console.error("Unable to remember gateway pairing.");
        callback({ cancel: true });
      },
    );
  });
  return { headers: (url) => gatewayHeaders(url, {}, true) };
}
