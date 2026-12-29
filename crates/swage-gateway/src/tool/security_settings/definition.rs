use serde_json::{Value, json};
use swage_tool::normalisation::IgnoredArguments;

pub(super) const DESCRIPTION: &str = "Read or change the security settings of the \
     installation or a topic, and read the permission preset this session runs under. Use \
     it when the person asks what agents may do without asking, or wants that relaxed, \
     tightened or restored: the sandbox and its network, the local sockets commands may \
     connect to, the sites the browser opens without asking, the tools and other things \
     that wait for their yes, and how new sessions start. It covers wishes put loosely, as \
     in \"stop asking me about that site\" or \"always ask before you use that folder\": \
     work out which thing they mean, and put its name on or take it off `waits_for_yes`, \
     or `require_approval` where it is a tool. How an open session runs is changed with \
     `conversation`, and which tools an agent may call with `agent_definition`. `topic` \
     lists the topics with their ids.\n\n\
     How much agents may do unasked is the person's to want. Save a change that gives \
     agents more only when they have asked for it, and never suggest one as a way past a \
     waiting question or a refusal. What a command needs once is named in its `needs`, and \
     the browser asks for a site as it opens it, so neither needs an entry here. Taking a \
     name off a list stops only the questions that list raises: a session under \
     `workspace` still asks about whatever it was not given. Where those are the questions \
     the person wants to stop, and the name is on neither list, leave the settings alone \
     and tell them that their next yes can last, with \"allow for this topic\" or \"allow \
     everywhere\" where that is offered.\n\n\
     `read` first. For `install` or `topic` it returns:\n\
     - `effective`: what is in force now. In `environment_passthrough` are the gateway's \
     environment variables that commands are given, which is set in `config.toml` and not \
     here.\n\
     - `overrides`: what the scope sets for itself. A topic follows the installation in \
     the rest, and the installation the shipped defaults.\n\
     - `relaxed`: each check below its shipped default, and the scope that relaxed it.\n\
     - `tools_asked_about`: every tool that waits for the person's yes, with bundles spelt \
     out. Answer from this list when asked which do. Sessions under `unrestricted` pass \
     over it, and over the sandbox, whatever `effective` says.\n\
     - `available_tools`: the tool and bundle names `require_approval` takes.\n\
     - `after_restart`, for the installation alone: what will be in force once the gateway \
     restarts, while a hand edit to `config.toml` waits for that. Tell the person each \
     difference, in `tools_asked_about` too, as a change that waits. A topic's reading \
     does not mention one, so read the installation as well.\n\
     For `session`, it returns `permission_preset` and `ask_before_changes`, and nothing \
     can be saved.\n\n\
     `save` changes the settings it is given, from the next turn of every session in the \
     scope, and null clears one so that it is inherited again. Swage asks the person where \
     the change waits for their yes. Under “No limits” it is made unasked, and they are \
     told afterwards. A topic's own list takes the place of the installation's. For each \
     list you give or clear, copy the list as you read it into `list_baseline`, `[]` \
     included, from `overrides` or, where it is absent there, from `effective`. Swage then \
     applies only your edits and keeps what others have added since. If a list conflicts, \
     nothing was saved: read again and make the edit on the fresh lists, asking the person \
     first where it would undo somebody else's change.\n\n\
     A site on `waits_for_yes` is opened only with the person's yes, in the browser, by \
     `url_fetch` and by commands that go through Swage's proxy, whatever the host lists \
     say. With `sandbox_network` `open`, Swage cannot hold commands to that, so say so \
     when you advise about a site.";

pub(super) const IGNORED: &[IgnoredArguments] = &[IgnoredArguments {
    action: "read",
    arguments: &[
        "list_baseline",
        "sandbox_enabled",
        "sandbox_network",
        "require_approval",
        "access_gate",
        "permission_preset",
        "waits_for_yes",
        "ask_before_changes",
        "local_sockets",
        "egress_hosts",
        "browser_hosts",
    ],
}];

pub(super) fn parameters() -> Value {
    let approval_entry = json!({
        "oneOf": [
            { "type": "string" },
            {
                "type": "object",
                "properties": {
                    "tool": { "type": "string" },
                    "timeout": { "type": ["integer", "null"], "minimum": 0 },
                    "timeout_policy": { "type": ["string", "null"], "enum": ["reject", "interrupt", null] }
                },
                "required": ["tool"],
                "additionalProperties": false
            }
        ]
    });
    json!({
        "type": "object",
        "properties": {
            "action": {
                "type": "string",
                "enum": ["read", "save"],
                "description": "`read` returns one scope's settings. `save` changes the installation's or a topic's own, and needs at least one setting."
            },
            "scope": {
                "type": "string",
                "enum": ["install", "topic", "session"],
                "description": "`install` for the whole installation, `topic` for one topic, or `session`, for `read` alone, for the preset this session runs under."
            },
            "topic_id": {
                "type": "string",
                "format": "uuid",
                "description": "With `scope` `topic`: the topic's id. Leave it out for this session's own topic, General included."
            },
            "sandbox_enabled": {
                "type": ["boolean", "null"],
                "description": "Whether shell commands, Python and file changes are confined to the sandbox. False runs them unconfined on the gateway's machine."
            },
            "sandbox_network": {
                "type": ["string", "null"],
                "enum": ["open", "none", null],
                "description": "What a sandboxed command reaches on the network. `open`, the \
                    shipped default, is the machine's own network. `none` is no network at all, so \
                    it cannot fetch packages or push to a forge."
            },
            "require_approval": {
                "type": ["array", "null"],
                "items": approval_entry,
                "description": "The granted tools whose every call waits for the person's yes, in \
                    sessions somebody attends. Each entry is a tool or bundle name, or an object \
                    with `tool` and optionally `timeout`, in seconds, and `timeout_policy`. Keep \
                    an entry's `timeout` and `timeout_policy` unless asked to change them. Listing \
                    a tool does not grant it."
            },
            "list_baseline": {
                "type": "object",
                "description": "The original array, as read, of each list this call gives or clears.",
                "properties": {
                    "local_sockets": { "type": "array", "items": { "type": "string" } },
                    "egress_hosts": { "type": "array", "items": { "type": "string" } },
                    "browser_hosts": { "type": "array", "items": { "type": "string" } },
                    "waits_for_yes": { "type": "array", "items": { "type": "string" } },
                    "require_approval": { "type": "array", "items": approval_entry }
                },
                "additionalProperties": false
            },
            "access_gate": {
                "type": ["string", "null"],
                "enum": ["token", "warn", "off", null],
                "description": "With `scope` `install`: what is done with a request from another \
                    machine that carries no pairing token. `token`, the shipped default, refuses \
                    it, `warn` admits and logs it, and `off` admits it."
            },
            "permission_preset": {
                "type": ["string", "null"],
                "enum": ["workspace", "takes_what_it_needs", "unrestricted_but_asks", "unrestricted", null],
                "description": "How freely agents run in new sessions, from the least free, each \
                    with the name the person sees.\n\
                    - `workspace`, “Only what you gave it”, the shipped default: it has the \
                    folders and tools it was given, and asks for anything more.\n\
                    - `takes_what_it_needs`, “Gets what it needs”: it has any other folder, tool, \
                    site or local service for a turn as soon as it names it, and asks about the \
                    short list.\n\
                    - `unrestricted_but_asks`, “No limits, but asks about the short list”: it can \
                    do whatever the person can on this machine, and asks about that list.\n\
                    - `unrestricted`, “No limits”: it runs without the sandbox and asks nothing.\n\
                    The short list is `waits_for_yes` and `require_approval`. Open sessions keep \
                    the preset they have."
            },
            "ask_before_changes": {
                "type": ["boolean", "null"],
                "description": "Whether, in new sessions under any preset, each call that would \
                    change something waits for the person's yes to that one call, which they see \
                    as “Ask me before it changes anything”. Where nobody is there, as in a \
                    schedule's run, the change is left undone and the question waits. False is the \
                    shipped default. A topic with a `permission_preset` of its own does not follow \
                    a later change of the installation's value. Open sessions keep what they have."
            },
            "waits_for_yes": {
                "type": ["array", "null"],
                "items": { "type": "string" },
                "description": "What waits for the person's yes, each thing by its name: \
                    `administrator`, for administrator rights, Docker's and Podman's sockets \
                    included; `unconfined`, for running something outside Swage's limits; \
                    `private`, for private keys, stored logins and Swage's own data all together, \
                    so that taking it off frees them all; `folder:<absolute path>`, for a folder \
                    and everything in it; `site:<host>`; and `service:<path>`, for a local service \
                    by its socket or a folder of sockets. A tool goes in `require_approval`, and a \
                    login says for itself whether it waits, in `secret`."
            },
            "local_sockets": {
                "type": ["array", "null"],
                "items": { "type": "string" },
                "description": "Every local (Unix) socket a sandboxed command may connect to \
                    beyond those it always can, such as its own and those in its workspace. Each \
                    entry is the path of a socket, or of a folder for every socket in it, absolute \
                    or starting with `~/`. What listens on a socket is outside the sandbox and can \
                    act as the person, so name the one socket needed rather than its folder. \
                    Docker's or Podman's gives every command administrator rights over the \
                    machine."
            },
            "egress_hosts": {
                "type": ["array", "null"],
                "items": { "type": "string" },
                "description": "Hosts a sandboxed command reaches without the proxy's judge being \
                    asked. It counts only where `sandbox_network` reads `proxy`, which is set in \
                    `config.toml` and cannot be saved here. Each entry is one host name or \
                    address, or `*.` and a domain for that domain and every name beneath it, with \
                    no scheme, port or path."
            },
            "browser_hosts": {
                "type": ["array", "null"],
                "items": { "type": "string" },
                "description": "Sites the browser and `url_fetch` open without asking, and \
                    sandboxed commands too where `sandbox_network` reads `proxy`. Each entry is \
                    one whole host as an address gives it, such as `wiki.example.org`, \
                    `192.168.1.20` or `[::1]`, with no scheme, port, path or `*`. It covers every \
                    port of that host, but neither names beneath it nor another name for the same \
                    machine. Sites on this machine or the person's network can be listed. Swage's \
                    own address is always refused."
            }
        },
        "required": ["action", "scope"],
        "additionalProperties": false,
        "oneOf": [
            { "properties": { "action": { "const": "read" } }, "maxProperties": 3 },
            {
                "properties": { "action": { "const": "save" } },
                "anyOf": [
                    { "required": ["sandbox_enabled"] },
                    { "required": ["sandbox_network"] },
                    { "required": ["require_approval"] },
                    { "required": ["access_gate"] },
                    { "required": ["permission_preset"] },
                    { "required": ["waits_for_yes"] },
                    { "required": ["ask_before_changes"] },
                    { "required": ["local_sockets"] },
                    { "required": ["egress_hosts"] },
                    { "required": ["browser_hosts"] }
                ]
            }
        ]
    })
}
