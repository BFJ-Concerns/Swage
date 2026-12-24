import http from "node:http";
import os from "node:os";
import fs from "node:fs/promises";
import path from "node:path";
import process from "node:process";
import { fileURLToPath } from "node:url";

import { _electron as electron, chromium } from "playwright";
import { WebSocketServer } from "ws";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const desktopRoot = path.resolve(__dirname, "..");
const repoRoot = path.resolve(desktopRoot, "..");
const frontendDist = path.resolve(repoRoot, "frontend", "dist");
const desktopMain = path.resolve(desktopRoot, "src", "main.mjs");

function createConversationState(id, topicId) {
  const now = new Date().toISOString();
  return {
    id,
    topic_id: topicId,
    created_at: now,
    last_activity: now,
    messages: [],
  };
}

const topic = {
  id: "topic-default",
  name: "Default",
  description: "Smoke-test topic",
  slug: "default",
  created_at: "2026-04-17T12:00:00Z",
};

function createMockGateway() {
  const conversations = new Map();
  const socketsByConversation = new Map();
  const transportSockets = new Set();
  let conversationCounter = 0;

  function listConversationSummaries() {
    return [...conversations.values()]
      .sort((left, right) => right.last_activity.localeCompare(left.last_activity))
      .map((conversation) => ({
        id: conversation.id,
        agent_id: "gateway",
        created_at: conversation.created_at,
        last_activity: conversation.last_activity,
        message_preview: conversation.messages.at(-1)?.content ?? null,
        has_interrupted_turn: false,
      }));
  }

  function writeJson(response, statusCode, body) {
    response.writeHead(statusCode, { "content-type": "application/json" });
    response.end(JSON.stringify(body));
  }

  async function writeAsset(response, pathname) {
    const relativePath = pathname === "/" ? "index.html" : pathname.slice(1);
    const assetPath = path.resolve(frontendDist, relativePath);

    if (!assetPath.startsWith(frontendDist)) {
      response.writeHead(403);
      response.end("forbidden");
      return;
    }

    try {
      const fileBuffer = await fs.readFile(assetPath);
      const extension = path.extname(assetPath);
      const contentType =
        extension === ".html"
          ? "text/html; charset=utf-8"
          : extension === ".js"
            ? "text/javascript; charset=utf-8"
            : extension === ".css"
              ? "text/css; charset=utf-8"
              : extension === ".svg"
                ? "image/svg+xml"
                : "application/octet-stream";
      response.writeHead(200, { "content-type": contentType });
      response.end(fileBuffer);
    } catch (error) {
      response.writeHead(404);
      response.end(`missing asset: ${pathname}`);
    }
  }

  const pageToken = "smoke-page-token";
  const server = http.createServer(async (request, response) => {
    const url = new URL(request.url ?? "/", "http://127.0.0.1");
    const pathname = url.pathname;

    if (request.method === "GET" && pathname === "/api/health") {
      writeJson(response, 200, { status: "ok" });
      return;
    }

    // The page reads this run's token before it opens a socket, and shows it
    // on the socket's address, as the gateway asks.
    if (request.method === "GET" && pathname === "/api/page-token") {
      writeJson(response, 200, { page_token: pageToken });
      return;
    }

    if (request.method === "GET" && pathname === "/api/topics") {
      writeJson(response, 200, { topics: [topic] });
      return;
    }

    if (request.method === "GET" && pathname === "/api/sessions") {
      writeJson(response, 200, {
        entries: listConversationSummaries().map((conversation) => ({
          source: {
            kind: "conversation",
            session: {
              ...conversation,
              topic_id: topic.id,
              topic_name: topic.name,
              agent_id: "gateway",
              origin: { kind: "direct" },
              has_running_turn: false,
            },
          },
          last_activity: conversation.last_activity,
          automated: [],
        })),
      });
      return;
    }

    if (
      request.method === "GET"
      && (pathname === "/api/agent-definitions"
        || pathname === `/api/topics/${topic.id}/agent-definitions`)
    ) {
      writeJson(response, 200, {
        definitions: [
          {
            id: "gateway",
            display_name: "Swage default",
            description: "",
            instructions: "",
            model_id: null,
            tool_permissions: null,
            skills: [],
            output_schema: null,
            output_max_retries: null,
            is_builtin: true,
            source_scope: "built_in",
          },
        ],
      });
      return;
    }

    if (request.method === "GET" && pathname === `/api/topics/${topic.id}/materials`) {
      writeJson(response, 200, { materials: [] });
      return;
    }

    if (request.method === "GET" && pathname === "/api/operator/overview") {
      writeJson(response, 200, {
        gateway: {
          status: "running",
          health: "healthy",
          shutdown_requested: false,
          seconds_since_activity: 0,
          active_turn_count: 0,
          active_connection_count: 1,
        },
        sessions: listConversationSummaries().map((conversation) => ({
          ...conversation,
          topic_id: topic.id,
          topic_name: topic.name,
          has_active_connection: false,
          has_running_turn: false,
        })),
        approvals: [],
        scheduled_jobs: { jobs: [] },
        heartbeats: { heartbeats: [] },
        channels: { channels: [] },
        nodes: [],
      });
      return;
    }

    if (request.method === "GET" && pathname === "/api/voice/capabilities") {
      writeJson(response, 200, {
        transcription: false,
        synthesis: false,
        default_voice: null,
        supported_voices: [],
      });
      return;
    }

    if (request.method === "GET" && pathname === "/api/recovery/export") {
      writeJson(response, 200, {
        version: 1,
        topics: [topic],
        workspaces: [],
        sessions: [],
        secrets: [],
        channel_links: [],
        devices: [],
        scheduled_jobs: [],
        heartbeats: [],
      });
      return;
    }

    if (
      request.method === "GET"
      && pathname === `/api/topics/${topic.id}/sessions`
    ) {
      writeJson(response, 200, { conversations: listConversationSummaries() });
      return;
    }

    // The app opens on a draft in the general scope, which holds no sessions
    // here: every session this gateway creates belongs to the topic.
    if (request.method === "GET" && pathname === "/api/conversations") {
      writeJson(response, 200, { conversations: [] });
      return;
    }

    if (
      request.method === "POST"
      && pathname === `/api/topics/${topic.id}/sessions`
    ) {
      conversationCounter += 1;
      const id = `conv-${conversationCounter}`;
      const conversation = createConversationState(id, topic.id);
      conversations.set(id, conversation);
      writeJson(response, 200, {
        id,
        topic_id: topic.id,
        agent_id: "gateway",
        created_at: conversation.created_at,
        last_activity: conversation.last_activity,
      });
      return;
    }

    if (request.method === "GET" && pathname.startsWith("/api/conversations/")) {
      const id = pathname.split("/").at(-1);
      const conversation = id ? conversations.get(id) : null;

      if (!conversation) {
        writeJson(response, 404, { error: "not_found" });
        return;
      }

      writeJson(response, 200, conversation);
      return;
    }

    if (
      request.method === "GET"
      && pathname.match(/^\/api\/sessions\/conv-\d+\/materials$/)
    ) {
      writeJson(response, 200, { materials: [] });
      return;
    }

    if (!pathname.startsWith("/api/")) {
      await writeAsset(response, pathname);
      return;
    }

    writeJson(response, 404, { error: "not_found" });
  });

  server.on("connection", (socket) => {
    transportSockets.add(socket);
    socket.on("close", () => {
      transportSockets.delete(socket);
    });
  });

  const websocketServer = new WebSocketServer({ noServer: true });

  server.on("upgrade", (request, socket, head) => {
    const url = new URL(request.url ?? "/", "http://127.0.0.1");
    const match = url.pathname.match(/^\/api\/conversations\/([^/]+)\/ws$/);

    if (!match || url.searchParams.get("page_token") !== pageToken) {
      socket.destroy();
      return;
    }

    const conversationId = match[1];
    if (!conversations.has(conversationId)) {
      socket.destroy();
      return;
    }

    const channels = (url.searchParams.get("channels") ?? "").split(",").filter(Boolean);
    websocketServer.handleUpgrade(request, socket, head, (ws) => {
      websocketServer.emit("connection", ws, conversationId, channels);
    });
  });

  websocketServer.on("connection", (ws, conversationId, channels) => {
    const sockets = socketsByConversation.get(conversationId) ?? new Set();
    sockets.add(ws);
    socketsByConversation.set(conversationId, sockets);
    // The gateway's first frame on a socket it admits; the page sends
    // nothing before it. This stand-in sends no heartbeats, so it names a
    // silence limit no smoke run reaches.
    ws.send(JSON.stringify({
      type: "attached",
      channels,
      heartbeat_interval_ms: 3_600_000,
      silence_limit_ms: 10_800_000,
    }));

    ws.on("close", () => {
      sockets.delete(ws);
      if (sockets.size === 0) {
        socketsByConversation.delete(conversationId);
      }
    });

    ws.on("message", (rawFrame) => {
      const frame = JSON.parse(rawFrame.toString());
      if (frame.type !== "send_message") {
        return;
      }

      const conversation = conversations.get(conversationId);
      if (!conversation) return;

      const timestamp = new Date().toISOString();
      conversation.last_activity = timestamp;
      conversation.messages.push({
        role: "user",
        content: frame.content,
        timestamp,
        turn_state: "completed",
        tool_calls: [],
      });

      const reply = `Desktop shell echoed: ${frame.content}`;
      const turnId = `turn-${Date.now()}`;
      const audience = socketsByConversation.get(conversationId) ?? new Set();

      setTimeout(() => {
        for (const client of audience) {
          client.send(JSON.stringify({ type: "token", content: reply }));
        }
      }, 20);

      setTimeout(() => {
        conversation.last_activity = new Date().toISOString();
        conversation.messages.push({
          role: "assistant",
          content: reply,
          timestamp: conversation.last_activity,
          turn_state: "completed",
          tool_calls: [],
        });

        for (const client of audience) {
          client.send(JSON.stringify({ type: "turn_complete", turn_id: turnId }));
        }
      }, 60);
    });
  });

  return {
    async start() {
      await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
      const address = server.address();
      if (!address || typeof address === "string") {
        throw new Error("mock gateway did not expose a TCP port");
      }

      return `http://127.0.0.1:${address.port}`;
    },

    async stop() {
      for (const client of websocketServer.clients) {
        client.terminate();
      }

      for (const socket of transportSockets) {
        socket.destroy();
      }

      await new Promise((resolve, reject) => {
        websocketServer.close((error) => (error ? reject(error) : resolve()));
      });
      await new Promise((resolve, reject) => {
        server.close((error) => (error ? reject(error) : resolve()));
      });
    },
  };
}

async function createConversationAndWaitForReply(page, expectedRuntimeText) {
  // The app opens on a draft: choose the topic it belongs to, then write.
  // Nothing is created until the first message.
  await page.getByRole("combobox", { name: "Topic" }).selectOption(topic.id);
  await page
    .getByRole("textbox", { name: "Message", exact: true })
    .fill("Hello from smoke");
  await page.getByRole("button", { name: /send/i }).click();
  await page.waitForURL(/\/conversations\/conv-\d+$/);
  await page
    .getByLabel("Conversation messages")
    .getByText("Desktop shell echoed: Hello from smoke")
    .waitFor();

  if (expectedRuntimeText) {
    await page.getByText(expectedRuntimeText, { exact: true }).waitFor();
  }
}

async function runBrowserSmoke(baseUrl, env) {
  console.log("browser smoke: start");
  const browser = await chromium.launch({ env });
  const page = await browser.newPage();

  try {
    await page.goto(baseUrl, { waitUntil: "networkidle" });
    await createConversationAndWaitForReply(page, null);
  } finally {
    await browser.close();
  }
  console.log("browser smoke: done");
}

async function runElectronSmoke(baseUrl, env) {
  if (!process.env.DISPLAY && !process.env.WAYLAND_DISPLAY) {
    console.log("electron smoke: skipped (no display server)");
    return;
  }

  console.log("electron smoke: start");
  const electronApp = await electron.launch({
    // An X11-only display (including xvfb) must not inherit a Wayland
    // platform choice from the shell running the suite.
    args: [
      ...(process.env.DISPLAY && !process.env.WAYLAND_DISPLAY
        ? ["--ozone-platform=x11"]
        : []),
      desktopMain,
    ],
    cwd: repoRoot,
    env: {
      ...env,
      SWAGE_DESKTOP_TARGET_URL: baseUrl,
    },
  });

  try {
    console.log("electron smoke: launched");
    const window = await electronApp.firstWindow({ timeout: 30_000 });
    console.log("electron smoke: first window");
    await window.waitForLoadState("domcontentloaded");
    console.log("electron smoke: domcontentloaded");
    await createConversationAndWaitForReply(window, "Remote gateway");
  } finally {
    await electronApp.close();
  }
  console.log("electron smoke: done");
}

const scratchParent = process.env.SWAGE_TEST_SCRATCH_DIR ?? os.tmpdir();
await fs.mkdir(scratchParent, { recursive: true });
const scratch = await fs.mkdtemp(path.join(scratchParent, "swage-desktop-smoke-"));
try {
  // Electron and Chromium store certificates and crash data outside profiles.
  const env = { ...process.env };
  if (env.WAYLAND_DISPLAY && env.XDG_RUNTIME_DIR) {
    // A relative Wayland socket name refers to the caller's runtime directory.
    env.WAYLAND_DISPLAY = path.resolve(env.XDG_RUNTIME_DIR, env.WAYLAND_DISPLAY);
  }
  for (const key of ["HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME", "XDG_STATE_HOME", "XDG_RUNTIME_DIR"]) {
    const directory = path.join(scratch, key);
    await fs.mkdir(directory, { mode: 0o700 });
    env[key] = directory;
  }
  const gateway = createMockGateway();
  try {
    const baseUrl = await gateway.start();
    console.log(`mock gateway: ${baseUrl}`);
    await runBrowserSmoke(baseUrl, env);
    await runElectronSmoke(baseUrl, env);
  } finally {
    await gateway.stop();
    console.log("mock gateway: stopped");
  }
} finally {
  await fs.rm(scratch, { recursive: true, force: true });
}
