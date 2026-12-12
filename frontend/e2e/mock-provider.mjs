import { access, appendFile } from "node:fs/promises";
import { dirname, join } from "node:path";
import { createServer } from "node:http";

const delay = (milliseconds) => new Promise((resolve) => setTimeout(resolve, milliseconds));

function event(response, type, data) {
  response.write(`event: ${type}\ndata: ${JSON.stringify(data)}\n\n`);
}

function startTextResponse(response) {
  event(response, "message_start", { type: "message_start", message: { usage: { input_tokens: 4, output_tokens: 0 } } });
  event(response, "content_block_start", { type: "content_block_start", index: 0, content_block: { type: "text", text: "" } });
}

async function textResponse(response, chunks, pause = 30, stopReason = "end_turn") {
  startTextResponse(response);
  for (const text of chunks) {
    event(response, "content_block_delta", { type: "content_block_delta", index: 0, delta: { type: "text_delta", text } });
    await delay(pause);
  }
  finishTextResponse(response, chunks.length, stopReason);
}

function finishTextResponse(response, outputTokens, stopReason = "end_turn") {
  event(response, "content_block_stop", { type: "content_block_stop", index: 0 });
  event(response, "message_delta", { type: "message_delta", delta: { stop_reason: stopReason }, usage: { output_tokens: outputTokens } });
  event(response, "message_stop", { type: "message_stop" });
  response.end();
}

async function reconnectResponse(response, gateId) {
  const gate = join(dirname(process.env.SWAGE_E2E_PROVIDER_REQUESTS), `reconnect-${gateId}`);
  const delta = (text) => event(response, "content_block_delta", {
    type: "content_block_delta", index: 0, delta: { type: "text_delta", text },
  });
  startTextResponse(response);
  delta("First half before disconnect. ");
  const deadline = performance.now() + 25_000;
  while (!response.destroyed) {
    try {
      await access(gate);
    } catch (error) {
      if (error.code !== "ENOENT" || performance.now() >= deadline) {
        response.destroy();
        console.error("Could not open the reconnect fixture gate", error);
        return;
      }
      await delay(20);
      continue;
    }
    delta("Second half after reconnect.");
    finishTextResponse(response, 2);
    return;
  }
}

function hasSuccessfulApprovalResult(messages) {
  return messages.some((message) => Array.isArray(message.content)
    && message.content.some((block) => block.type === "tool_result"
      && block.tool_use_id === "e2e-tool-call"
      && block.is_error !== true
      && typeof block.content === "string"
      && block.content.includes("approval-ok")));
}

function toolResponse(response, id, name, input, text) {
  event(response, "message_start", { type: "message_start", message: { usage: { input_tokens: 4, output_tokens: 0 } } });
  const index = text ? 1 : 0;
  if (text) {
    event(response, "content_block_start", { type: "content_block_start", index: 0, content_block: { type: "text", text: "" } });
    event(response, "content_block_delta", { type: "content_block_delta", index: 0, delta: { type: "text_delta", text } });
    event(response, "content_block_stop", { type: "content_block_stop", index: 0 });
  }
  event(response, "content_block_start", { type: "content_block_start", index, content_block: { type: "tool_use", id, name, input: {} } });
  event(response, "content_block_delta", { type: "content_block_delta", index, delta: { type: "input_json_delta", partial_json: JSON.stringify(input) } });
  event(response, "content_block_stop", { type: "content_block_stop", index });
  event(response, "message_delta", { type: "message_delta", delta: { stop_reason: "tool_use" }, usage: { output_tokens: 1 } });
  event(response, "message_stop", { type: "message_stop" });
  response.end();
}

// A reply that says something and then calls a tool, as a model narrating
// its work does: the text arrives in pieces, the call after it.
async function narratedToolResponse(response, chunks, pause, id, name, input) {
  startTextResponse(response);
  for (const text of chunks) {
    event(response, "content_block_delta", { type: "content_block_delta", index: 0, delta: { type: "text_delta", text } });
    await delay(pause);
  }
  event(response, "content_block_stop", { type: "content_block_stop", index: 0 });
  event(response, "content_block_start", { type: "content_block_start", index: 1, content_block: { type: "tool_use", id, name, input: {} } });
  event(response, "content_block_delta", { type: "content_block_delta", index: 1, delta: { type: "input_json_delta", partial_json: JSON.stringify(input) } });
  event(response, "content_block_stop", { type: "content_block_stop", index: 1 });
  event(response, "message_delta", { type: "message_delta", delta: { stop_reason: "tool_use" }, usage: { output_tokens: chunks.length } });
  event(response, "message_stop", { type: "message_stop" });
  response.end();
}

/** Whether the request carries the result of the call with this id. */
function hasToolResult(messages, id) {
  return messages.some((message) => Array.isArray(message.content)
    && message.content.some((block) => block.type === "tool_result" && block.tool_use_id === id));
}

// A turn of three rounds, text and a call in each of the first two: the
// order they arrive in is the order a view must show. When `gateId` is given,
// round three writes `narrate-<gateId>-ready` and waits for `narrate-<gateId>`
// before sending the closing passage so a test can verify the live replay of
// rounds one and two before the turn completes.
async function narratedRounds(response, messages, pause, gateId) {
  if (hasToolResult(messages, "narrated-second")) {
    if (gateId && process.env.SWAGE_E2E_PROVIDER_REQUESTS) {
      const dir = dirname(process.env.SWAGE_E2E_PROVIDER_REQUESTS);
      const ready = join(dir, `narrate-${gateId}-ready`);
      const gate = join(dir, `narrate-${gateId}`);
      await appendFile(ready, "ready\n");
      const deadline = performance.now() + 25_000;
      while (!response.destroyed) {
        try {
          await access(gate);
          break;
        } catch (error) {
          if (error.code !== "ENOENT" || performance.now() >= deadline) {
            response.destroy();
            console.error("Could not open the narrate fixture gate", error);
            return;
          }
          await delay(25);
        }
      }
    }
    await textResponse(response, ["Third passage, ", "after both calls."], pause);
  } else if (hasToolResult(messages, "narrated-first")) {
    await narratedToolResponse(
      response, ["Second passage, ", "between the calls. "], pause,
      "narrated-second", "file_list", { path: "." },
    );
  } else {
    await narratedToolResponse(
      response, ["First passage, ", "before any call. "], pause,
      "narrated-first", "file_list", { path: "." },
    );
  }
}

// A long reply of Markdown sections, each a heading, a paragraph, a list
// and a fenced block, sent a few characters at a time: "write <N> sections",
// or "write <N> sections <M>ms apart" to set the time between pieces.
function sections(count) {
  const text = Array.from({ length: count }, (_, index) => [
    `## Section ${index + 1}`,
    `Paragraph ${index + 1} explains its section with *emphasis*, \`code\` and enough words to wrap.`,
    "- a first point\n- a second point",
    `\`\`\`js\nconst section = ${index + 1};\nconsole.log(section);\n\`\`\``,
  ].join("\n\n")).join("\n\n");
  return text.match(/[\s\S]{1,8}/g);
}

// The text of a message without the line the gateway closes it with to say
// when it arrived, so a scripted reply is chosen by what was asked.
const ARRIVAL_NOTE = /\n\n\[Platform note: this message reached you on [^\]]*\]$/;

function saidAlone(content) {
  const text = typeof content === "string"
    ? content
    : content?.filter((block) => block.type === "text").map((block) => block.text).join("");
  return text?.replace(ARRIVAL_NOTE, "");
}

// A message's content as recorded for a journey to read: text as it was
// said, blocks as they were sent.
function asSaid(content) {
  return typeof content === "string" || content?.every((block) => block.type === "text")
    ? saidAlone(content)
    : content;
}

async function handle(request, response) {
  if (request.method !== "POST" || !request.url?.startsWith("/v1/messages")) {
    response.writeHead(404).end();
    return;
  }
  let raw = "";
  for await (const chunk of request) raw += chunk;
  const body = JSON.parse(raw);
  if (process.env.SWAGE_E2E_PROVIDER_REQUESTS) {
    await appendFile(
      process.env.SWAGE_E2E_PROVIDER_REQUESTS,
      `${JSON.stringify({
        prompt: asSaid(body.messages.at(-1)?.content) ?? null,
        system: body.system ?? null,
        effort: body.output_config?.effort ?? null,
        model: body.model,
      })}\n`,
    );
  }
  const lastMessage = JSON.stringify(body.messages.at(-1));
  if (/controlled provider failure|failed batch second/.test(lastMessage)) {
    // The failed batch exercises the transcript after settlement.
    const status = lastMessage.includes("failed batch second") ? 400 : 503;
    response.writeHead(status, { "content-type": "application/json" });
    response.end(JSON.stringify({ error: { message: "Controlled provider failure" } }));
    return;
  }
  response.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-cache", "x-request-id": "e2e-provider" });

  const serialised = JSON.stringify(body.messages);
  const lastContent = body.messages.at(-1)?.content;
  const lastText = saidAlone(lastContent);
  const definitionResult = Array.isArray(lastContent) && lastContent.find((block) =>
    block.type === "tool_result" && ["create-e2e-agent", "refuse-e2e-agent"].includes(block.tool_use_id));
  // The request a tool round answers is the last message a person wrote;
  // the rounds of this turn are the messages after it.
  const asked = body.messages.findLastIndex((message) => message.role === "user"
    && (typeof message.content === "string" || message.content.some((block) => block.type === "text")));
  const askedText = JSON.stringify(body.messages[asked]?.content ?? "");
  const narrated = /narrate (\d+)ms between calls(?: gate ([a-z0-9-]+))?/.exec(askedText);
  const long = /write (\d+) sections(?: (\d+)ms apart)?/.exec(askedText);
  if (narrated) {
    await narratedRounds(response, body.messages.slice(asked + 1), Number(narrated[1]), narrated[2]);
  } else if (long) {
    await textResponse(response, sections(Number(long[1])), Number(long[2] ?? "1"));
  } else if (lastText === "accepted before disconnect") {
    await textResponse(response, ["The accepted request finished."], 3500);
  } else if (lastText === "finish an off-screen turn") {
    await textResponse(response, ["The turn began. ", "The off-screen turn finished."], 2_500);
  } else if (lastText === "hold for the batch") {
    await textResponse(response, ["Holding the current request."], 5000);
  } else if (lastText === "keep the main thread running") {
    startTextResponse(response);
    event(response, "content_block_delta", { type: "content_block_delta", index: 0, delta: { type: "text_delta", text: "The main thread is still working." } });
  } else if (lastText === "limit this turn") {
    await textResponse(response, ["Partial response at the output limit."], 30, "max_tokens");
  } else if (lastText === "refuse this turn") {
    await textResponse(response, ["Recorded refusal from the provider."], 30, "refusal");
  } else if (lastText === "wait for an incomplete child") {
    toolResponse(response, "wait-child", "delegate", { target_agent: "gateway", task: "child reaches output limit" });
  } else if (lastText?.includes("child reaches output limit")) {
    await textResponse(response, ["Child response cut short."], 30, "max_tokens");
  } else if (definitionResult) {
    await textResponse(response, ["Definition tool returned to the provider."]);
  } else if (lastText === "Create a preferred agent") {
    toolResponse(response, "create-e2e-agent", "agent_definition", {
      action: "create", id: "preferred-agent", display_name: "Preferred agent",
      description: "A fixture for model selection", instructions: "Answer plainly.",
      model_id: "preferred-model",
    });
  } else if (lastText === "Set an unknown preferred model") {
    toolResponse(response, "refuse-e2e-agent", "agent_definition", {
      action: "update", id: "preferred-agent", model_id: "unknown-model",
    });
  } else if (hasSuccessfulApprovalResult(body.messages)) {
    await textResponse(response, ["Approval ", "completed through the gateway."]);
  } else if (serialised.includes("tool_result")) {
    await textResponse(response, ["Approval did not execute the tool."]);
  } else if (serialised.includes("approve a tool") || lastText === "partial then approval" || lastText === "approve a rewritten tool") {
    const command = lastText === "approve a rewritten tool" ? "printf rewrite-original" : "printf approval-ok";
    toolResponse(
      response, "e2e-tool-call", "shell", { command },
      lastText === "partial then approval" ? "Partial response before approval." : undefined,
    );
  } else if (serialised.includes("render code and links")) {
    await textResponse(response, [[
      "Fixture **bold** <em>markup</em>",
      "",
      "```javascript",
      'const answer = "green";',
      "```",
      "",
      "[Here](#test-anchor) [Top](#) [Settings](/settings/display) [Settings fragment](/settings/display#test-anchor)",
      "",
      '<span id="test-anchor">Anchor text</span>',
    ].join("\n")]);
  } else if (serialised.includes("Keep this workflow worker pending")) {
    // Keep the response in flight while the run opens its decision.
    response.flushHeaders();
  } else if (serialised.includes("cancel this turn")) {
    await textResponse(response, ["Partial response before cancellation. ", "This tail must never render."], 8_000);
  } else if (lastText?.startsWith("reconnect this turn ")) {
    const gateId = /^reconnect this turn ([a-f0-9-]+)$/.exec(lastText)?.[1];
    if (gateId) await reconnectResponse(response, gateId);
    else response.destroy();
  } else if (serialised.includes("stream this turn")) {
    await textResponse(response, ["Streamed ", "response reached the browser."], 1_000);
  } else {
    await textResponse(response, ["Streamed ", "response reached the browser."]);
  }
}

const server = createServer((request, response) => void handle(request, response));
server.listen(Number(process.env.SWAGE_E2E_PROVIDER_PORT ?? "0"), "127.0.0.1", () => {
  process.send?.({ port: server.address().port });
});
