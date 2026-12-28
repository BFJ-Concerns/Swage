use serde_json::{Value, json};
use swage_tool::normalisation::IgnoredArguments;

pub(super) const DESCRIPTION: &str = "Read or change the security settings of the installation or a topic, and read the permission preset this session runs under. \
     Installation and topic settings determine whether \
     commands run in the sandbox, whether sandboxed commands reach the network, which local \
     sockets they may connect to, which granted tools wait for the person's approval, the \
     preset new sessions start under, and, for the installation, what is asked of a client on another machine. Each scope \
     holds only the settings it was given: a topic that sets nothing follows the \
     installation, and the installation follows the shipped defaults. Before saving, \
     `read` the installation or topic you intend to change. Both actions return the \
     scope's current settings in `effective`, its own saved settings in `overrides`, \
     each check below its shipped default and the scope that relaxed it in `relaxed`, \
     and tool and bundle names for approval rules in `available_tools`.\n\n\
     In `save`, omit unchanged settings. To clear an override and inherit again, \
     send `null` for that setting. A topic's own list takes the place of the \
     installation's list.\n\n\
     For each list you edit or reset (`local_sockets`, `egress_hosts`, `require_approval`), \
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
     under, and as `permission_preset` the preset a new session starts under. A session \
     whose preset has since been switched asks and is confined as its own preset says. \
     `effective` also holds `environment_passthrough`, the names of the gateway's environment \
     variables that commands are given too, which is set in the installation's `config.toml` \
     and cannot be saved here.\n\n\
     `tools_asked_about`, beside `effective`, lists the tools that wait for the person's \
     approval in an attended `workspace` session: `effective.require_approval` with each \
     bundle expanded into its tools, plus the tools that always ask, less any that a session \
     in the scope cannot use. Answer from this list when asked which tools wait, since a rule \
     may give only a bundle's name. `unrestricted` passes over the list, and its sessions run \
     without the sandbox even where `effective.sandbox_enabled` is true.\n\n\
     `effective` and the `tools_asked_about` beside it are what is in force now. \
     `after_restart` is returned only for the installation, and only while a hand edit to \
     `config.toml` that alters these checks waits for the gateway to restart. It gives the \
     same fields as `effective`, and a `tools_asked_about` of its own, as they will be once \
     the gateway next starts. Tell the person about each difference as a change that waits \
     for the restart. Compare the two \
     `tools_asked_about` lists even where `require_approval` reads the same in both, because \
     the edit may have changed which tools a bundle holds. The installation's `overrides` are \
     read from the file, so they can show a waiting edit too. A topic's reading does not \
     mention a waiting edit that the topic will inherit: read the installation to find out. \
     A `save` puts what it changes in force without a restart, and the rest of the hand edit \
     goes on waiting. This tool cannot restart the gateway.\n\n\
     It applies when the person asks what sessions may do without asking, or asks for a \
     check to be relaxed, tightened or restored for a topic or for the whole installation, \
     which includes letting commands use a service on this machine through its local socket. \
     Where the sandbox kept a command from a socket, `sandbox_refused` in that command's \
     result can give the path. Add an entry to `local_sockets` or `egress_hosts` only when \
     the person has asked for that access: each lets every sandboxed command in the scope \
     through from then on, with nobody asked. \
     A topic's checks are read here, one topic at a time; `topic` lists the topics with \
     their ids. With `scope: session`, `read` returns this session's `permission_preset`, and \
     `save` is refused: the preset of a session already open, this one or any other, is the \
     person's to change, and no tool changes it. When they ask for that, tell them to choose it \
     from the Permissions menu in that conversation. Which tools an agent may call is not a check and is not \
     set here: grants are narrowed per agent with `agent_definition`.\n\n\
     Once admitted, a `save` needs no further confirmation. A change applies to turns \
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
        "local_sockets",
        "egress_hosts",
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
                "enum": ["workspace", "read_only", "unrestricted", null],
                "description": "For save: the preset a new session in the scope starts under. `workspace`, the shipped default, works inside the session's workspace without asking, sandboxed, and asks at its boundary; `read_only` reads without acting or asking; `unrestricted` asks nothing and runs without the sandbox. Sessions already open keep the preset they have."
            },
            "local_sockets": {
                "type": ["array", "null"],
                "items": { "type": "string" },
                "description": "For save: every local (Unix) socket a sandboxed command may connect to beyond those it can always reach, such as the ones it makes itself and the ones in its workspace. Each entry is the path of a socket, or of a folder to allow every socket in it, either absolute or starting with `~/`. What listens on a socket runs outside the sandbox and can act as the person, and Docker's gives a command control of the whole machine, so name the one socket that is needed in preference to its folder."
            },
            "egress_hosts": {
                "type": ["array", "null"],
                "items": { "type": "string" },
                "description": "For save: every host a sandboxed command reaches without the connection being judged first. The list counts only while `sandbox_network` reads `proxy`, where a connection to any other host is refused unless a model judges that it may be made; under `open` commands already reach every host, and under `none` they reach none. `proxy` is set in `config.toml` and cannot be saved here. Each entry is one host name or address, or `*.` followed by a domain for that domain and every name beneath it, with no scheme, port or path."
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
                    { "required": ["local_sockets"] },
                    { "required": ["egress_hosts"] }
                ]
            }
        ]
    })
}
