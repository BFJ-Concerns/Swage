#!/usr/bin/env python3
"""Run a release's gateway on a data root made for the purpose.

  release-data-root.py upgrade OLD NEW   use a data root under OLD, then open
                                         it under NEW and look for what was
                                         put there
  release-data-root.py record SWAGE DIR  keep in DIR the files SWAGE writes
                                         beside its store after a save in
                                         Settings and a model listing read,
                                         and the plugins it ships

OLD, NEW and SWAGE are gateway executables. Everything a gateway writes stays
in a temporary directory this script makes and removes; the end of the
gateways' log is printed when something fails. An upgrade's gateways listen on
every address, behind the token they ask other machines for. The model is a stub this script serves on loopback.

Exit status: 0 when everything was found, or recorded; 1 otherwise.
"""

import base64
import contextlib
import http.client
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

START_LIMIT = 120
TURN_LIMIT = 60
# The address the recorded configurations name, so that each release's differ
# only by what the release writes.
RECORDED_PORT = 38411
RECORDED = ("config.toml", "model-listings.json")
SHIPPED = Path("generated", "shipped-plugins")

QUESTION = "Which files are here?"
ANSWER = "The working directory was listed."
MEMORY = "general/upgrades"
REMEMBERED = "Their data root is carried from release to release."
PLUGIN_QUESTION = "What does the plugin say?"
PLUGIN_TOOL = "release_check_echo"
PLUGIN_SAYS = "the plugin still runs"
# Releases up to 0.4.0 listed a folder with a tool of its own. A rule written
# about it holds for the shell that took its place.
LISTED_WITH = "file_list"
LISTS_WITH_NOW = "shell_list_only"
# The memory curator is offered the first and a conversation the others.
CALLS = {
    "memory_write": {"reference": MEMORY, "summary": "How they upgrade.",
                     "body": REMEMBERED},
    PLUGIN_TOOL: {"text": PLUGIN_SAYS},
    LISTED_WITH: {"path": "."},
    "shell": {"command": "ls"},
}
PLUGIN = "release-check"
PLUGIN_FILES = {
    "plugin.toml": f'''name = "{PLUGIN}"
version = "1.0.0"
description = "Answers with the text it is given."
script = "plugin.js"

[[provides.tools]]
name = "{PLUGIN_TOOL}"
description = "Answer with the text given."
parameters = {{ type = "object", properties = {{ text = {{ type = "string" }} }}, required = ["text"] }}
''',
    "plugin.js": f'''swage.provide.tool("{PLUGIN_TOOL}", async (given) => "Plugin: " + given.text);
''',
}
# Stand-ins for the programs that keep a conversation themselves. Each answers
# in the conversation it is told to go on with or in one it begins, and notes
# which beside itself, with the instructions and the prompt it was handed.
PROGRAMS = {
    "claude": ("claude-subscription", """#!/usr/bin/env python3
import json, sys, uuid
from pathlib import Path

args = sys.argv[1:]
if args[-1] == "status":
    print(json.dumps({"loggedIn": True, "authMethod": "claude.ai",
                      "apiProvider": "firstParty"}))
    sys.exit()
if "--input-format" in args:
    asked = json.loads(sys.stdin.readline())["message"]["content"]
else:
    asked = sys.stdin.read()
began = "--resume" not in args
conversation = str(uuid.uuid4()) if began else args[args.index("--resume") + 1]
instructions = Path(args[args.index("--append-system-prompt-file") + 1]).read_text()
with Path(__file__).with_suffix(".ran").open("a") as ran:
    print(json.dumps([conversation, instructions, asked]), file=ran)
for said in (
    {"type": "system", "subtype": "init", "session_id": conversation,
     "mcp_servers": [{"name": "session", "status": "connected"}]},
    {"type": "stream_event", "event": {"type": "message_start", "message": {
        "id": "m1", "model": "stand-in"}}},
    {"type": "stream_event", "event": {"type": "content_block_delta", "index": 0,
     "delta": {"type": "text_delta", "text": "@ANSWER@"}}},
    {"type": "result", "subtype": "success", "is_error": False, "result": ""},
):
    print(json.dumps(said), flush=True)
"""),
    "agy": ("antigravity", """#!/usr/bin/env python3
import json, sys, uuid
from pathlib import Path

if "acp" not in sys.argv:
    print("Signed in as someone@example.com (Google OAuth).")
    sys.exit()


def say(message):
    print(json.dumps({"jsonrpc": "2.0", **message}), flush=True)


for line in sys.stdin:
    asked = json.loads(line)
    result = {}
    if asked["method"] == "initialize":
        result = {"protocolVersion": 1}
    elif asked["method"] in ("session/new", "session/resume"):
        conversation = asked["params"].get("sessionId") or str(uuid.uuid4())
        instructions = json.dumps(asked["params"]["_meta"])
        result = {"sessionId": conversation}
    elif asked["method"] == "session/set_config_option":
        result = {"configOptions": [{"id": "model", "currentValue": "stand-in"}]}
    elif asked["method"] == "session/prompt":
        with Path(__file__).with_suffix(".ran").open("a") as ran:
            print(json.dumps([conversation, instructions, json.dumps(asked["params"])]),
                  file=ran)
        say({"method": "session/update", "params": {"update": {
            "sessionUpdate": "agent_message_chunk", "messageId": "m1",
            "content": {"type": "text", "text": "@ANSWER@"}}}})
        result = {"stopReason": "end_turn"}
    say({"id": asked["id"], "result": result})
"""),
}
SECONDS_FOR_SHELL = 45
# A message that has the model make one call, offered to it or not.
CALL_FOR = re.compile(r"^Call (\w+) with (\{.*\})$", re.MULTILINE)
# A preset 0.3.0 and the releases before it had: its session read, changed nothing and asked nobody.
READ_ONLY = "read_only"
DENIED = "file_edit"
ASKED_ABOUT = LISTED_WITH
# A skill every release ships switched on, for a person to have switched off.
# Every other skill is left as the release has it.
SWITCHED_OFF = "research"
# Skills 0.4.0 and the releases before it shipped and later ones do not.
NO_LONGER_SHIPPED = {"assembly", "commission", "maestro", "project-docs", "shakedown"}


class Failed(Exception):
    pass


class NoSuchRoute(Failed):
    """The gateway serves nothing by that method and path."""


class Unanswered(Failed):
    """A request the gateway gave no answer to."""


ARCHIVE_RULE = "Use the archive on Birch Street."
ARCHIVE_HISTORY = "The archive has moved. " + ARCHIVE_RULE + " bundle" * 22000
# A summary is taken only where it gives its points under the labels it was
# asked for.
ARCHIVE_SUMMARY = f"Rules from the user:\n- {ARCHIVE_RULE}"


class StubModel(BaseHTTPRequestHandler):
    """An OpenAI-compatible model that makes the call it is asked for, or else
    calls the first tool of `CALLS` it is offered, the plugin's only where
    asked for, then answers."""

    def log_message(self, *_):
        pass

    def do_GET(self):
        if not self.path.startswith("/v1/models"):
            return self.send_error(404)
        self.answer("application/json", json.dumps({
            "object": "list",
            "data": [
                {"id": "local-chat", "object": "model",
                 "swage": {"name": "Local chat", "context_window": 32768}},
                {"id": "local-small", "object": "model"},
            ],
        }))

    def do_POST(self):
        if not self.path.startswith("/v1/chat/completions"):
            return self.send_error(404)
        length = int(self.headers.get("content-length", 0))
        request = json.loads(self.rfile.read(length))
        if not request.get("stream") and ARCHIVE_RULE in json.dumps(request["messages"]):
            return self.answer("application/json", json.dumps({
                "id": "archive-summary", "model": request["model"],
                "choices": [{"index": 0, "finish_reason": "stop",
                             "message": {"role": "assistant", "content": ARCHIVE_SUMMARY}}],
                "usage": {"prompt_tokens": 22000, "completion_tokens": 8, "total_tokens": 22008},
            }))
        offered = {tool["function"]["name"] for tool in request.get("tools", [])}
        content = [message for message in request["messages"]
                   if message["role"] == "user"][-1]["content"]
        asked = content if isinstance(content, str) else "\n".join(
            part.get("text", "") for part in content)
        if call_for := CALL_FOR.search(asked):
            name, arguments = call_for[1], call_for[2]
        elif PLUGIN_QUESTION in asked and PLUGIN_TOOL not in offered and "tool_call" in offered:
            name = "tool_call"
            arguments = json.dumps({"tool": PLUGIN_TOOL, "arguments": CALLS[PLUGIN_TOOL]})
        else:
            name = next((name for name in CALLS if name in offered
                         and (name != PLUGIN_TOOL or PLUGIN_QUESTION in asked)), None)
            arguments = json.dumps(CALLS.get(name))
        # The turn's own call is answered once a result follows its request.
        if name is None or request["messages"][-1]["role"] == "tool":
            delta, reason = {"content": ANSWER}, "stop"
        else:
            call = {"name": name, "arguments": arguments}
            delta = {"tool_calls": [
                {"index": 0, "id": f"call-{len(request['messages'])}",
                 "type": "function", "function": call}
            ]}
            reason = "tool_calls"
        chunk = {"id": "stub", "object": "chat.completion.chunk", "created": 0,
                 "model": request["model"]}
        choices = [
            [{"index": 0, "delta": {"role": "assistant", **delta}, "finish_reason": None}],
            [{"index": 0, "delta": {}, "finish_reason": reason}],
        ]
        events = [json.dumps({**chunk, "choices": choice}) for choice in choices]
        self.answer("text/event-stream",
                    "".join(f"data: {event}\n\n" for event in [*events, "[DONE]"]))

    def answer(self, kind, body):
        body = body.encode()
        self.send_response(200)
        self.send_header("content-type", kind)
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


@contextlib.contextmanager
def stub_model(port=0):
    server = ThreadingHTTPServer(("127.0.0.1", port), StubModel)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    try:
        yield f"http://127.0.0.1:{server.server_port}/v1"
    finally:
        server.shutdown()
        server.server_close()


class Gateway:
    """A gateway running on `work`'s data root, spoken to over its API."""

    def __init__(self, swage, work, host="127.0.0.1"):
        self.swage, self.work, self.host = Path(swage).resolve(), work, host
        self.log = work / "gateway.log"

    def __enter__(self):
        # Nothing of the person's own is in reach of either gateway.
        environment = {"PATH": os.environ["PATH"], "SWAGE_HOME": str(self.work / "root")}
        for name in ("HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME", "XDG_DATA_HOME",
                     "XDG_STATE_HOME", "XDG_RUNTIME_DIR"):
            directory = self.work / "home" / name
            directory.mkdir(parents=True, exist_ok=True, mode=0o700)
            environment[name] = str(directory)
        self.port = free_port()
        with self.log.open("a") as log:
            log.write(f"== {self.swage}\n")
            log.flush()
            self.process = subprocess.Popen(
                [self.swage, "gateway", "start", "--foreground",
                 "--host", self.host, "--port", str(self.port)],
                env=environment, stdin=subprocess.DEVNULL, stdout=log, stderr=log,
                cwd=self.work)
        try:
            wait_for("the gateway to answer", START_LIMIT, self.healthy)
        except BaseException:
            self.__exit__()
            raise
        return self

    def __exit__(self, *_):
        self.process.send_signal(signal.SIGTERM)
        try:
            self.process.wait(30)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait()
            raise Failed("the gateway did not stop when asked") from None

    def healthy(self):
        if self.process.poll() is not None:
            raise Failed(f"the gateway stopped with status {self.process.returncode}")
        try:
            self.call("GET", "/api/health", read=False)
            return True
        except Unanswered:
            return False

    def status_beyond_loopback(self, path, headers):
        """What a client on another machine is answered: a request from an
        address of this machine that is not loopback, which the gateway,
        bound to every address, asks for its token as it would any other."""
        connection = http.client.HTTPConnection(outward_address(), self.port, timeout=30)
        try:
            connection.request("GET", path, headers=headers)
            return connection.getresponse().status
        except (OSError, http.client.HTTPException) as error:
            raise Unanswered(f"GET {path} got no answer: {error!r}") from None
        finally:
            connection.close()

    @contextlib.contextmanager
    def attended(self, conversation):
        """A page open on the conversation, as a person has it, whose turns
        have somebody to ask. Yields what sends a message from it."""
        page = socket.create_connection(("127.0.0.1", self.port), timeout=30)
        try:
            page.sendall((f"GET /api/conversations/{conversation}/ws HTTP/1.1\r\n"
                          f"host: 127.0.0.1:{self.port}\r\n"
                          + "".join(f"{name}: {value}\r\n"
                                    for name, value in websocket_upgrade().items())
                          + "\r\n").encode())
            if b" 101 " not in page.recv(4096).split(b"\r\n")[0]:
                raise Failed("the conversation's page was not opened")
            page.settimeout(None)

            def read_on():
                # What the page is sent is read elsewhere; it is taken here so
                # that the gateway never waits on it.
                with contextlib.suppress(OSError):
                    while page.recv(65536):
                        pass

            threading.Thread(target=read_on, daemon=True).start()
            yield lambda message: page.sendall(websocket_text(
                json.dumps({"type": "send_message", "content": message}).encode()))
        except OSError as error:
            raise Unanswered(f"the conversation's page was closed: {error!r}") from None
        finally:
            with contextlib.suppress(OSError):
                page.shutdown(socket.SHUT_RDWR)
            page.close()

    def call(self, method, path, body=None, read=True):
        request = urllib.request.Request(
            f"http://127.0.0.1:{self.port}{path}", method=method,
            data=None if body is None else json.dumps(body).encode(),
            headers={"content-type": "application/json"})
        try:
            with urllib.request.urlopen(request, timeout=60) as response:
                text = response.read()
        except urllib.error.HTTPError as error:
            failed = NoSuchRoute if error.code in (404, 405) else Failed
            raise failed(f"{method} {path} answered {error.code}: "
                         f"{error.read().decode(errors='replace')}") from None
        except (OSError, http.client.HTTPException) as error:
            raise Unanswered(f"{method} {path} got no answer: {error!r}") from None
        return json.loads(text) if read and text else None


def websocket_upgrade():
    return {"connection": "Upgrade", "upgrade": "websocket", "sec-websocket-version": "13",
            "sec-websocket-key": base64.b64encode(os.urandom(16)).decode()}


def websocket_text(payload):
    """One whole text frame, masked as a client's must be."""
    mask = os.urandom(4)
    length = (bytes([0x80 | len(payload)]) if len(payload) < 126
              else bytes([0x80 | 126]) + len(payload).to_bytes(2, "big"))
    return (b"\x81" + length + mask
            + bytes(byte ^ mask[at % 4] for at, byte in enumerate(payload)))


def free_port():
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        return listener.getsockname()[1]


def outward_address():
    """The address this machine would reach another from. Connecting a
    datagram socket chooses it and sends nothing."""
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as chosen:
        try:
            chosen.connect(("192.0.2.1", 9))
        except OSError as error:
            raise Failed("a paired client is checked from an address that is not "
                         f"loopback, and this machine has none: {error}") from None
        return chosen.getsockname()[0]


def wait_for(what, limit, ready):
    until = time.monotonic() + limit
    while time.monotonic() < until:
        if answer := ready():
            return answer
        time.sleep(0.1)
    raise Failed(f"waited {limit} seconds for {what}")


def configure(work, base_url):
    """The least a gateway needs to reach the stub, as a person writes it."""
    root = work / "root"
    root.mkdir()
    (root / "config.toml").write_text(
        '[providers]\ndefault = "local"\n\n[providers.entries.local]\n'
        'display_name = "Local llama-swap"\nprotocol = "openai"\n'
        f'base_url = "{base_url}"\n')


# A save writes a section it is given, so each is given for the recorded files
# to hold the section's form.
SAVED_AS_SHOWN = ("judge", "attachments", "voice", "observability", "context", "pricing",
                  "hitl", "communication", "display", "sessions")


def read_listing(gateway):
    """Have the gateway read the provider's models and save them. Release
    0.0.8 and those before it do so under GET."""
    provider = "/api/settings/providers/local/models"
    try:
        gateway.call("POST", f"{provider}/refresh")
    except NoSuchRoute:
        gateway.call("GET", provider)


def save_settings(gateway):
    """The save in Settings that every recorded configuration holds."""
    read_listing(gateway)
    shown = gateway.call("GET", "/api/settings")
    provider = shown["providers"]["local"]
    provider.pop("has_credential")
    tools = {**shown["tools"], "shell_timeout_secs": SECONDS_FOR_SHELL}
    tools.pop("require_approval", None)
    save = {
        "default_provider": "local",
        "providers": {"local": provider},
        "default_model": "local/local-chat",
        "models": {
            "local/local-chat": {
                "provider_id": "local", "model_id": "local-chat",
                "aliases": ["chat"], "generation_preset": "short"},
            "local/local-small": {
                "provider_id": "local", "model_id": "local-small",
                "aliases": [], "context_window": 8192, "offered": False},
        },
        "generation_presets": {"short": {"max_tokens": 1024, "temperature": 0.3}},
        **{name: shown[name] for name in SAVED_AS_SHOWN if name in shown},
        "memory": {**shown["memory"], "curator_idle_minutes": 25},
        "tools": tools,
    }
    gateway.call("PUT", "/api/settings", save)


def take_turn(gateway, conversation, question=QUESTION, model=None):
    asked = {"conversation_id": conversation, "message": question}
    if model:
        asked["model"] = model
    turn = gateway.call("POST", "/api/turns", asked)["turn_id"]

    def settled():
        polled = gateway.call("GET", f"/api/turns/{turn}")
        return polled if polled["state"] in ("completed", "failed", "cancelled") else None

    ended = wait_for("a turn to end", TURN_LIMIT, settled)
    if ended["state"] != "completed" or ended["assistant_response"] != ANSWER:
        raise Failed(f"a turn did not end with the model's answer: {ended}")


def call_for(tool, arguments):
    return f"Call {tool} with {json.dumps(arguments)}"


def answer_waiting(gateway, answer, scope="once"):
    """Give every question that waits for the person the same answer, and say
    what each was about."""
    waiting = gateway.call("GET", "/api/approvals")["approvals"]
    for question in waiting:
        gateway.call("POST", f"/api/approvals/{question['id']}",
                     {"decision": answer, "scope": scope})
    return [question["subject"] for question in waiting]


def attended_call(gateway, conversation, tool, arguments, answer="rejected", scope="once"):
    """Have the model make one call in a turn somebody attends, who gives every
    question the same answer. What was asked about, and what the conversation
    then shows of the turn."""
    asked = []
    before = len(messages(gateway, conversation))

    def settled():
        asked.extend(answer_waiting(gateway, answer, scope))
        said = messages(gateway, conversation)[before:]
        return said and said[-1] == ("assistant", ANSWER)

    with gateway.attended(conversation) as send:
        send(call_for(tool, arguments))
        wait_for(f"a turn that calls {tool} to end", TURN_LIMIT, settled)
    read = gateway.call("GET", f"/api/conversations/{conversation}")
    return asked, json.dumps(read["messages"][before:])


def messages(gateway, conversation):
    """What was said in the conversation, in order: one turn of several alike
    going missing shows."""
    read = gateway.call("GET", f"/api/conversations/{conversation}")
    return [(message["role"], message["content"]) for message in read["messages"]]


def skills(gateway):
    """Whether each skill is switched on. Release 0.0.8 and those before it
    switch none, and say nothing of it."""
    return {skill["name"]: skill.get("switched_on", True)
            for skill in gateway.call("GET", "/api/skills")["skills"]}


def pair(gateway):
    code = gateway.call("POST", "/api/pair/codes")["pairing_code"]
    return gateway.call("POST", "/api/pair", {"pairing_code": code})["token"]


def limit(gateway, work):
    """Leave on the data root one of each thing a person holds an agent back
    with, beside the tool `DENIED`, which the configuration names."""
    folders = {name: work / name for name in ("project", "reference", "elsewhere")}
    for folder in folders.values():
        folder.mkdir()
        (folder / "notes.txt").write_text(f"as it was in {folder.name}")
    topic = gateway.call("POST", "/api/topics", {"name": "Held back"})["id"]
    for name, permissions in (("project", ["read", "write"]), ("reference", ["read"])):
        gateway.call("POST", f"/api/topics/{topic}/workspaces",
                     {"path": str(folders[name]), "permissions": permissions})
    gateway.call("PUT", f"/api/topics/{topic}/settings/security",
                 {"require_approval": [ASKED_ABOUT]})

    def conversation(topic):
        return gateway.call("POST", f"/api/topics/{topic}/sessions", {})["id"]

    held = conversation(topic)
    asked, _ = attended_call(gateway, held, "file_read",
                             {"path": str(folders["elsewhere"] / "notes.txt")},
                             "approved", "topic")
    if [subject["kind"] for subject in asked] != ["location"]:
        raise Failed(f"reading a folder nobody had allowed asked {asked}")

    reads = gateway.call("POST", "/api/topics", {"name": "Reads only"})["id"]
    # From 0.5.0 a topic and a conversation can ask before changes
    # directly. Earlier releases offered a read-only preset instead.
    security = f"/api/topics/{reads}/settings/security"
    asks = "ask_before_changes" in gateway.call("GET", security)["effective"]
    preset = "workspace" if asks else READ_ONLY
    changes = {"ask_before_changes": True} if asks else {}
    gateway.call("PUT", security, {"permission_preset": preset, **changes})
    switched = conversation(topic)
    gateway.call("PUT", f"/api/conversations/{switched}/permission-preset",
                 {"preset": preset, **changes})
    return {"topic": topic, "conversation": held, "reads": reads, "asks": asks,
            "began_reading": conversation(reads), "switched": switched,
            "folders": {name: str(folder) for name, folder in folders.items()}}


def held_back(gateway, work, limits, upgraded):
    """Whether what `limit` left is still in force. What a session under the old
    release's `READ_ONLY` refused to change waits for the person's yes once
    `upgraded`, and is refused as it was where nobody is there to ask."""
    asks = upgraded or limits["asks"]
    call = gateway.call
    folder = {name: Path(path) for name, path in limits["folders"].items()}
    held = limits["conversation"]

    def expect(what, got, due):
        if got != due:
            raise Failed(f"{what}: {got!r}, not {due!r}")

    def denied_tool():
        notes = folder["project"] / "notes.txt"
        asked, _ = attended_call(gateway, held, DENIED, {"changes": [{
            "path": str(notes), "edits": [
                {"type": "replace", "old_text": "as it was", "new_text": "changed"}]}]},
            "approved")
        expect("asked about", asked, [])
        expect("the file holds", notes.read_text(), "as it was in project")
        return True

    def tool_under_approval():
        due, arguments = ((LISTS_WITH_NOW, {"command": "ls"}) if asks
                          else (ASKED_ABOUT, {"path": str(folder["project"])}))
        asked, _ = attended_call(gateway, held, due, arguments)
        expect("asked about", [subject.get("tool") for subject in asked], [due])
        return True

    def folder_allowed_for_reading():
        asked, shown = attended_call(gateway, held, "file_read",
                                     {"path": str(folder["elsewhere"] / "notes.txt")})
        expect("asked about", asked, [])
        expect("what it read is shown", "as it was in elsewhere" in shown, True)
        new = folder["elsewhere"] / "new.txt"
        asked, _ = attended_call(gateway, held, "file_write",
                                 {"path": str(new), "content": "new"})
        expect("writing there asked about",
               [(subject["kind"], subject.get("access")) for subject in asked],
               [("location", "write")])
        expect("a file was made", new.exists(), False)
        return True

    def folder_attached_for_reading():
        attached = call("GET", f"/api/topics/{limits['topic']}/workspaces")["workspaces"]
        expect("it may", {entry["path"]: entry["permissions"] for entry in attached}
               [str(folder["reference"])], ["read"])
        new = folder["reference"] / "new.txt"
        attended_call(gateway, held, "file_write",
                      {"path": str(new), "content": "new"}, "approved")
        expect("a file was made", new.exists(), False)
        return True

    def runs_as(shown, preset):
        expect("it runs as", (shown[preset], shown.get("ask_before_changes")),
               ("workspace", True) if asks else (READ_ONLY, None))

    def changes_nothing_unasked(conversation):
        runs_as(call("GET", f"/api/conversations/{conversation}/permission-preset"), "preset")
        made = "made-by-a-session-that-reads.txt"
        write = ("file_write", {"path": made, "content": "new"})

        def is_made():
            return any(work.rglob(made))

        def tools(asked):
            return [subject.get("tool") for subject in asked]

        due = ["file_write"] if asks else []
        take_turn(gateway, conversation, call_for(*write))
        expect("with nobody there, a file was made", is_made(), False)
        # The question that turn left waits in the same conversation as the
        # next one's own. It is settled, and the conversation told, before
        # anybody attends.
        before = len(messages(gateway, conversation))
        left = tools(answer_waiting(gateway, "rejected"))
        expect("with nobody there, asked about", left, due)
        if left:
            wait_for("the conversation to be told of a refusal", TURN_LIMIT,
                     lambda: len(messages(gateway, conversation)) > before)
        expect("a file the person refused with nobody there was made", is_made(), False)
        asked, _ = attended_call(gateway, conversation, *write)
        expect("asked about", tools(asked), due)
        expect("a file was made", is_made(), False)
        if asks:
            asked, _ = attended_call(gateway, conversation, *write, "approved")
            expect("asked again about", tools(asked), due)
            expect("a file the person allowed was made", is_made(), True)
            for file in work.rglob(made):
                file.unlink()
        return True

    def topic_set_to_read():
        path = f"/api/topics/{limits['reads']}"
        runs_as(call("GET", f"{path}/settings/security")["effective"], "permission_preset")
        # One it began before the upgrade, and one it begins now.
        changes_nothing_unasked(limits["began_reading"])
        return changes_nothing_unasked(call("POST", f"{path}/sessions", {})["id"])

    def conversation_set_to_read():
        return changes_nothing_unasked(limits["switched"])

    return {
        "the denied tool, still refused": denied_tool,
        "the tool under approval, still asked about": tool_under_approval,
        "the folder allowed for reading, and for no more": folder_allowed_for_reading,
        "the folder attached read-only, still not written to": folder_attached_for_reading,
        "the topic set to read only, changing nothing unasked": topic_set_to_read,
        "the conversation set to read only, changing nothing unasked": conversation_set_to_read,
    }


def use(gateway, work):
    """Leave on the data root one of each thing a person would miss."""
    save_settings(gateway)
    topic = gateway.call("POST", "/api/topics", {"name": "Kept across an upgrade"})["id"]
    conversation = gateway.call("POST", f"/api/topics/{topic}/sessions", {})["id"]
    take_turn(gateway, conversation)
    gateway.call("POST", "/api/memory/instructions",
                 {"scope": {"kind": "general"}, "instruction": "Remember how I upgrade."})
    secret = gateway.call("POST", "/api/secrets", {
        "name": "kept", "material_kind": "api_key", "owner_kind": "user",
        "backend_kind": "managed", "scope_kind": "global", "value": "a stored value"})["id"]
    package = work / PLUGIN
    package.mkdir()
    for name, text in PLUGIN_FILES.items():
        (package / name).write_text(text)
    gateway.call("POST", "/api/plugins", {"source_path": str(package)})
    # The install keeps a copy of its own.
    shutil.rmtree(package)
    with contextlib.suppress(NoSuchRoute):
        gateway.call("PUT", f"/api/skills/{SWITCHED_OFF}/switch", {"switched_on": False})
    return {"topic": topic, "conversation": conversation, "secret": secret,
            "limits": limit(gateway, work),
            "skills": skills(gateway),
            "messages": messages(gateway, conversation), "token": pair(gateway)}


def found(gateway, work, kept, upgraded):
    """What `use` left, each by the name a person would know it by and whether
    this gateway has it."""
    call = gateway.call

    def topic():
        return call("GET", f"/api/topics/{kept['topic']}")["name"] == "Kept across an upgrade"

    def conversation():
        said = messages(gateway, kept["conversation"])
        whole = call("GET", f"/api/conversations/{kept['conversation']}")
        return (("user", QUESTION) in said and ("assistant", ANSWER) in said
                and said[:len(kept["messages"])] == kept["messages"]
                and any(f'"{tool}"' in json.dumps(whole["messages"])
                        for tool in (LISTED_WITH, "shell")))

    def settings():
        shown = call("GET", "/api/settings")
        return (shown["tools"]["shell_timeout_secs"] == SECONDS_FOR_SHELL
                and shown["memory"]["curator_idle_minutes"] == 25
                and shown["models"]["local/local-chat"]["aliases"] == ["chat"]
                and shown["models"]["local/local-small"]["offered"] is False)

    def memory():
        return call("GET", f"/api/memory/page?reference={MEMORY}")["body"].strip() == REMEMBERED

    def secret():
        return call("POST", f"/api/secrets/{kept['secret']}/validate")["valid"]

    def plugin():
        take_turn(gateway, kept["conversation"], PLUGIN_QUESTION)
        read = call("GET", f"/api/conversations/{kept['conversation']}")
        return f"Plugin: {PLUGIN_SAYS}" in json.dumps(read["messages"][-2:])

    def shipped_plugins():
        # Both gateways are asked: the files each installed for the revision
        # that serves are those it ships.
        serving = {each["name"]: each["revision"]
                   for each in call("GET", "/api/plugins")["plugins"]}
        root = work / "root"
        stale = [str(file.relative_to(package.parent))
                 for package in (root / SHIPPED).iterdir()
                 for file in package.iterdir()
                 if (root / "plugins" / package.name / str(serving.get(package.name))
                     / file.name).read_bytes() != file.read_bytes()]
        if stale:
            raise Failed("still as the earlier release shipped it: " + ", ".join(stale))
        return True

    def each_skill():
        now = skills(gateway)
        changed = [f"{name} was {'on' if on else 'off'} and is "
                   + {True: "on", False: "off", None: "gone"}[now.get(name)]
                   for name, on in kept["skills"].items()
                   if now.get(name) != on and not (name in NO_LONGER_SHIPPED and name not in now)]
        if changed:
            raise Failed("; ".join(changed))
        return True

    def paired_client():
        # With the token it was given before the upgrade, carried each way a
        # client carries it; and the gate is there, so being served means
        # something.
        token = kept["token"]
        socket_path = f"/api/conversations/{kept['conversation']}/ws"
        answers = {
            "no token": (gateway.status_beyond_loopback("/api/topics", {}), 401),
            "another token": (gateway.status_beyond_loopback(
                "/api/topics", {"x-swage-token": "0" * len(token)}), 401),
            "header": (gateway.status_beyond_loopback(
                "/api/topics", {"x-swage-token": token}), 200),
            "bearer": (gateway.status_beyond_loopback(
                "/api/topics", {"authorization": f"Bearer {token}"}), 200),
            "cookie": (gateway.status_beyond_loopback(
                "/api/topics", {"cookie": f"swage_token={token}"}), 200),
            "WebSocket": (gateway.status_beyond_loopback(
                f"{socket_path}?token={token}", websocket_upgrade()), 101),
        }
        wrong = [f"{how} was answered {got}, not {due}"
                 for how, (got, due) in answers.items() if got != due]
        if wrong:
            raise Failed("; ".join(wrong))
        return True

    def another_turn():
        take_turn(gateway, kept["conversation"])
        return True

    for name, look in {
        "the topic": topic,
        "the conversation, its tool call included": conversation,
        "the settings saved": settings,
        "the memory entry": memory,
        "the stored secret, which still opens": secret,
        "the installed plugin, by running it": plugin,
        "the plugins Swage ships, as this one ships them": shipped_plugins,
        "each skill, on or off as it was": each_skill,
        "the paired client, served without pairing again": paired_client,
        "a new turn in the same conversation": another_turn,
        **held_back(gateway, work, kept["limits"], upgraded),
    }.items():
        try:
            yield name, look(), ""
        except (Failed, KeyError, OSError) as error:
            yield name, False, f": {error!r}"


def upgrade(work, old, new):
    with stub_model() as base_url:
        configure(work, base_url)
        with (work / "root" / "config.toml").open("a") as written:
            written.write(f'\n[tools]\ndeny = ["{DENIED}"]\n')
        with Gateway(old, work, "0.0.0.0") as gateway:
            kept = use(gateway, work)
            absent = [name + why for name, there, why in found(gateway, work, kept, False)
                      if not there]
            if absent:
                raise Failed(f"the earlier release itself lacks {'; '.join(absent)}")
            # The turns taken in looking are history to be kept too.
            kept["messages"] = messages(gateway, kept["conversation"])
            # Below the old message threshold, above the new model's token
            # threshold. Only the upgraded gateway will need a summary.
            archive = gateway.call("POST", f"/api/topics/{kept['topic']}/sessions", {})["id"]
            take_turn(gateway, archive, ARCHIVE_HISTORY)
        with Gateway(new, work, "0.0.0.0") as gateway:
            lost = False
            for name, there, why in found(gateway, work, kept, True):
                print(f"  {'found' if there else 'LOST '}  {name}{why}")
                lost = lost or not there
            take_turn(gateway, archive, "Continue the archive work.")
            take_turn(gateway, archive, "Check the archive.")
            read = gateway.call("GET", f"/api/conversations/{archive}")
            summaries = read.get("compactions", [])
            if ([entry["summary"] for entry in summaries] != [ARCHIVE_SUMMARY]
                    or summaries[0].get("account") is not None
                    or not any(message["content"] == ARCHIVE_HISTORY for message in read["messages"])):
                raise Failed("the long conversation did not retain its history and one summary")
            print("  found  a long conversation continued twice with one summary")
        if lost:
            raise Failed("the upgrade lost what is named above")


def upgrade_all(work, old, new):
    for step in (upgrade, upgrade_programs):
        (work / step.__name__).mkdir()
        try:
            step(work / step.__name__, old, new)
        finally:
            log = work / step.__name__ / "gateway.log"
            if log.exists():
                shutil.copyfile(log, work / "gateway.log")


def install_programs(work):
    """A data root whose providers are the stand-ins alone."""
    root = work / "root"
    root.mkdir(parents=True)
    config = ['[providers]\ndefault = "claude"\n[models]\ndefault = "claude/stand-in"\n']
    for name, (protocol, program) in PROGRAMS.items():
        path = work / name
        path.write_text(program.replace("@ANSWER@", ANSWER))
        path.chmod(0o755)
        config.append(f'[providers.entries.{name}]\nprotocol = "{protocol}"\n'
                      f'command = "{path}"\n[models.entries."{name}/stand-in"]\n'
                      f'provider_id = "{name}"\nmodel_id = "stand-in"\n')
    (root / "config.toml").write_text("".join(config))


def upgrade_programs(work, old, new):
    """Whether each program that keeps a conversation itself goes on in it and is
    told of a change to its instructions made as Swage was upgraded. A release
    that handed a program its instructions again, and no note of what changed
    in them, kept no record of what it had been told. After one the program may
    begin another conversation, handed what was said."""
    install_programs(work)
    guidance = work / "root" / "AGENTS.md"
    guidance.write_text("Release on Mondays.\n")
    conversations = {}
    with Gateway(old, work) as gateway:
        for name in PROGRAMS:
            topic = gateway.call("POST", "/api/topics", {"name": name})["id"]
            conversations[name] = gateway.call(
                "POST", f"/api/topics/{topic}/sessions", {})["id"]
            take_turn(gateway, conversations[name], model=f"{name}/stand-in")
        guidance.write_text("Release on Tuesdays.\n")
        for name, conversation in conversations.items():
            take_turn(gateway, conversation, model=f"{name}/stand-in")
    guidance.write_text("Release on Wednesdays.\n")
    with Gateway(new, work) as gateway:
        for name, conversation in conversations.items():
            take_turn(gateway, conversation, model=f"{name}/stand-in")
    lost = []
    for name in PROGRAMS:
        ran = (work / f"{name}.ran").read_text().splitlines()
        (first, *_), (second, instructions, prompt), after = map(json.loads, ran)
        noted = "Tuesdays" in prompt
        if first != second or not (noted or "Tuesdays" in instructions):
            raise Failed(f"the earlier release did not go on in {name}'s conversation "
                         "with the instructions as they stood")
        conversation, instructions, prompt = after
        goes_on = conversation == first
        handed_on = not noted and ANSWER in instructions
        told = "Wednesdays" in instructions + prompt
        kept = told and (goes_on or handed_on)
        print(f"  {'found' if kept else 'LOST '}  the conversation {name} keeps"
              f"{', begun again with what was said in it' if kept and not goes_on else ''}")
        if not kept:
            lost.append(name)
    if lost:
        raise Failed("the upgrade began a program's own conversation again, or left it "
                     "with instructions that have changed")


def record(work, swage, directory):
    with stub_model(RECORDED_PORT) as base_url:
        configure(work, base_url)
        with Gateway(swage, work) as gateway:
            save_settings(gateway)
    directory = Path(directory)
    directory.mkdir(parents=True, exist_ok=True)
    for name in RECORDED:
        shutil.copyfile(work / "root" / name, directory / name)
        print(f"  recorded  {directory / name}")
    shutil.rmtree(directory / SHIPPED, ignore_errors=True)
    shutil.copytree(work / "root" / SHIPPED, directory / SHIPPED)
    print(f"  recorded  {directory / SHIPPED}")


def main():
    commands = {"upgrade": upgrade_all, "record": record}
    if len(sys.argv) != 4 or sys.argv[1] not in commands:
        sys.exit(__doc__)
    work = Path(tempfile.mkdtemp(prefix="swage-data-root."))
    try:
        commands[sys.argv[1]](work, *sys.argv[2:])
    except Failed as failure:
        log = work / "gateway.log"
        if log.exists():
            print("The gateways' last words:", *log.read_text().splitlines()[-30:],
                  sep="\n  ", file=sys.stderr)
        sys.exit(f"error: {failure}")
    finally:
        shutil.rmtree(work)


if __name__ == "__main__":
    main()
