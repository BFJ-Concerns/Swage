use serde_json::{Value, json};
use swage_tool::normalisation::IgnoredArguments;

pub(super) const DESCRIPTION: &str = "Read or change the security settings of the installation or a topic, and read the permission preset this session runs under. \
     Installation and topic settings determine whether \
     commands run in the sandbox, whether sandboxed commands reach the network, which local \
     sockets they may connect to, which sites an agent's browser opens without asking, which \
     granted tools wait for the person's approval, what else an agent has only once the person \
     says yes, the preset new sessions start under and whether they ask before every change, \
     and, for the installation, what is asked of a client on another machine. Each scope \
     holds only the settings it was given: a topic that sets nothing follows the \
     installation, and the installation follows the shipped defaults. Before saving, \
     `read` the installation or topic you intend to change. Both actions return the \
     scope's current settings in `effective`, its own saved settings in `overrides`, \
     each check below its shipped default and the scope that relaxed it in `relaxed`, \
     and tool and bundle names for approval rules in `available_tools`.\n\n\
     In `save`, omit unchanged settings. To clear an override and inherit again, \
     send `null` for that setting. A topic's own list takes the place of the \
     installation's list.\n\n\
     For each list you edit or reset (`local_sockets`, `egress_hosts`, `browser_hosts`, \
     `require_approval`), \
     copy the original array unchanged into `list_baseline` under its field name. \
     Use that field from `overrides`, even when it is `[]`. If the field is absent, \
     use it from `effective`. At the top level, send the same field with the full \
     edited array or `null` to reset it. Preserve each approval rule's `timeout` and \
     `timeout_policy` unless asked to change them.\n\n\
     Swage applies only the differences to each list, so `[]` removes the entries \
     you read. The installation's saved and running lists can differ until restart. \
     If a list conflict stops the save, nothing in that call was saved. Read the \
     same scope again. If the edit or reset would undo someone else's change, ask \
     the person which to keep. Otherwise, rebuild the edit from the fresh reading \
     and use its original arrays as the new baseline.\n\n\
     `effective` describes the scope and no one session: the checks its sessions run \
     under, and as `permission_preset` and `ask_before_changes` how a new session starts. A session \
     whose preset has since been switched asks and is confined as its own preset says. \
     `effective` also holds `environment_passthrough`, the names of the gateway's environment \
     variables that commands are given too, which is set in the installation's `config.toml` \
     and cannot be saved here.\n\n\
     It applies when the person asks what sessions may do without asking, or asks for a \
     check to be relaxed, tightened or restored for a topic or for the whole installation, \
     which includes letting commands use a service on this machine through its local socket, \
     and letting the browser open a site without asking. \
     A command kept from a socket or a host has it in `refused` in its result, as a `service:` or \
     a `site:`, and naming that in the command's `needs` gets it for that turn with nothing saved \
     here. A site to be opened once needs no entry either: the browser asks for the site as it \
     opens the address. It applies too when they want to be asked about something, or \
     to stop being asked, however they put it, as in \"stop asking me about that site\" or \
     \"always ask before you use that folder\": work out which thing they mean and move its \
     name on or off `waits_for_yes`, or `require_approval` where it is a tool.\n\n\
     How much agents may do unasked is the person's to want. Save a change that gives agents \
     more only when they have asked for it, and do not suggest one as a way past a question \
     that is waiting or a call that was refused. An entry added to `local_sockets`, \
     `egress_hosts` or `browser_hosts`, or taken off `waits_for_yes`, holds for every agent in \
     the scope from then on, with nobody asked again. Taking a name off stops only the questions \
     its list raises. A session under the `workspace` preset also asks about whatever it was not \
     given, so where what they name is on neither list, do not save anything: tell them they can \
     make their next yes to it last, by saying \"allow for this topic\" or \"allow everywhere\".\n\n\
     A topic's checks are read here, one topic at a time; `topic` lists the topics with \
     their ids. With `scope: session`, `read` returns this session's `permission_preset` and \
     `ask_before_changes`, and `save` is refused: how a session already open runs, this one or \
     any other, is changed with `conversation`. Which tools an agent may call is not a check and is not \
     set here: grants are narrowed per agent with `agent_definition`.\n\n\
     An installation or topic `save` is made only once the person has said yes to it. The call \
     puts the question to them, saying in words what would change, so you need not ask first. \
     Until they answer nothing has changed. A change applies to turns \
     that start after it in every session of the scope, this one included, and stays until \
     it is saved again. It is recorded once in the audit trail against the calling session, \
     with the scope's settings before and after, and Settings shows the new state.";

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
                "description": "Use read for one scope's checks as they stand. Use save to change the installation's or a topic's own settings; it needs at least one setting."
            },
            "scope": {
                "type": "string",
                "enum": ["install", "topic", "session"],
                "description": "Whose settings: `install` for the whole installation, which every session starts from, `topic` for one topic, or `session`, for `read` only, for the preset this session runs under."
            },
            "topic_id": {
                "type": "string",
                "format": "uuid",
                "description": "With scope `topic`, the id of the topic as the `topic` tool lists it. Leave it out to use the session's own topic, including General."
            },
            "sandbox_enabled": {
                "type": ["boolean", "null"],
                "description": "For save: whether shell commands, Python and file changes in the scope's turns are confined to the sandbox. False relaxes the check, and they then run unconfined on the gateway's machine."
            },
            "sandbox_network": {
                "type": ["string", "null"],
                "enum": ["open", "none", null],
                "description": "For save: what a sandboxed command reaches on the network. `open`, the shipped default, is the machine's own network; `none` confines it to no network at all, which also stops it fetching packages or pushing to a forge."
            },
            "require_approval": {
                "type": ["array", "null"],
                "items": approval_entry,
                "description": "For save, the granted tools that wait for the person's approval before each call in attended sessions. Use a tool or bundle name from `available_tools`, or an object with `tool` and optional `timeout` (seconds) and `timeout_policy` (`reject` or `interrupt`). Listing a tool does not grant it."
            },
            "list_baseline": {
                "type": "object",
                "description": "For save, the original arrays from the same scope's read, one for each list you edit or reset. Include empty arrays.",
                "properties": {
                    "local_sockets": { "type": "array", "items": { "type": "string" } },
                    "egress_hosts": { "type": "array", "items": { "type": "string" } },
                    "browser_hosts": { "type": "array", "items": { "type": "string" } },
                    "require_approval": { "type": "array", "items": approval_entry }
                },
                "additionalProperties": false
            },
            "access_gate": {
                "type": ["string", "null"],
                "enum": ["token", "warn", "off", null],
                "description": "For save with scope `install` only: what the gateway does with a request from another machine that carries no pairing token. `token`, the shipped default, refuses it; `warn` admits and logs it; `off` admits it."
            },
            "permission_preset": {
                "type": ["string", "null"],
                "enum": ["workspace", "takes_what_it_needs", "unrestricted_but_asks", "unrestricted", null],
                "description": "For save: how freely agents run in new sessions in the scope, from the least free, each with the name the person sees. `workspace`, “Only what you gave it”, the shipped default: it has the folders and tools it was given and asks the person for anything more. `takes_what_it_needs`, “Gets what it needs”: any other folder, tool, site or local service is its own for that turn as soon as it names it, and it asks only about the short list. `unrestricted_but_asks`, “No limits, but asks about the short list”: it can do whatever the person can on this machine, and asks only about that list. `unrestricted`, “No limits”: it runs without the sandbox and asks only before a change to how freely agents run or to that list. The short list is what is in `waits_for_yes` and the tools in `require_approval`. Sessions already open keep the way they have."
            },
            "ask_before_changes": {
                "type": ["boolean", "null"],
                "description": "For save: whether, in new sessions in the scope, each call that would change something waits for the person's yes to that one call, whichever `permission_preset` they start under. The person sees it as “Ask me before it changes anything”. Where nobody is there to say yes, as in a schedule's run, the change is left undone and the question waits for them. False is the shipped default. A topic with a `permission_preset` of its own does not follow a later change to the installation's value here. Sessions already open keep what they have."
            },
            "waits_for_yes": {
                "type": ["array", "null"],
                "items": { "type": "string" },
                "description": "For save: what an agent in the scope has only once the person says yes, each by its name. `administrator` is administrator rights, Docker's and Podman's sockets included; `unconfined` is running something outside Swage's limits; `private` is private keys, stored logins and Swage's own data, all together, so taking it off frees all of them. One thing is named by its kind and which one: `folder:<absolute path>`, for the folder and everything in it; `site:<host>`, for a website; `service:<path>`, for a local service by the path of its socket or of a folder of sockets. The list replaces the scope's stored one, so read it first and include every entry that should remain; an empty list has nothing wait but what always does. A change to how freely an agent works, or to this list, always waits and is not listed. A tool goes in `require_approval`, and a login says for itself whether it waits, in `secret`."
            },
            "local_sockets": {
                "type": ["array", "null"],
                "items": { "type": "string" },
                "description": "For save: every local (Unix) socket a sandboxed command may connect to beyond those it can always reach, such as the ones it makes itself and the ones in its workspace. Each entry is the path of a socket, or of a folder to allow every socket in it, either absolute or starting with `~/`. What listens on a socket runs outside the sandbox and can act as the person, so name the one socket that is needed in preference to its folder. Docker's or Podman's gives every command administrator rights over the machine, and the question put to the person says so."
            },
            "egress_hosts": {
                "type": ["array", "null"],
                "items": { "type": "string" },
                "description": "For save: every host a sandboxed command reaches without the connection being judged first. The list counts only while `sandbox_network` reads `proxy`, where a connection to any other host is refused unless a model judges that it may be made; under `open` commands already reach every host, and under `none` they reach none. `proxy` is set in `config.toml` and cannot be saved here. Each entry is one host name or address, or `*.` followed by a domain for that domain and every name beneath it, with no scheme, port or path."
            },
            "browser_hosts": {
                "type": ["array", "null"],
                "items": { "type": "string" },
                "description": "For save: every site an agent's browser opens without asking. The list replaces the scope's stored one, so include every entry that should remain. Each entry is one whole host exactly as an address gives it, such as `wiki.example.org`, `192.168.1.20` or `[::1]`, with no scheme, port, path or `*`. It covers every port of that host, and neither the names beneath it nor another name or address for the same machine, which need entries of their own. Sites on this machine or the person's network may be listed; Swage's own address is refused whatever is listed. A listed site is also open, without asking, to `url_fetch` and, while `sandbox_network` reads `proxy`, to sandboxed commands."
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
