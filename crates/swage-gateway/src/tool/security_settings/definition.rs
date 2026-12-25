use serde_json::{Value, json};
use swage_tool::normalisation::IgnoredArguments;

pub(super) const DESCRIPTION: &str = "Read or change the security settings of the installation or a topic, and read the permission preset this session runs under. \
     Installation and topic settings determine whether \
     commands run in the sandbox, whether sandboxed commands reach the network, which local \
     sockets they may connect to, which granted tools wait for the person's approval, what \
     else an agent has only once the person says yes, the preset new sessions start under, \
     and, for the installation, what is asked of a client on another machine. Each scope \
     holds only the settings it was given: a topic that sets nothing follows the \
     installation, and the installation follows the shipped defaults. `read` returns, for \
     one scope: as `effective`, every setting as it stands there once the scopes beneath \
     have decided what the scope leaves unset; as `overrides`, the scope's own settings; \
     as `relaxed`, each check standing below its shipped default with the scope that \
     relaxed it; and as `available_tools`, the tool names an approval list accepts. `save` \
     changes the settings it is given for one scope: a setting left out keeps its value, \
     and a setting given as null is cleared, so that the scope beneath decides it \
     again. A list given is the scope's whole list: it replaces the stored one, and a \
     topic's stands in place of the installation's. So to add or remove an entry, read the \
     scope first and save the list `effective` gives with that one change.\n\n\
     `effective` describes the scope and no one session: the checks its sessions run \
     under, and as `permission_preset` the preset a new session starts under. A session \
     whose preset has since been switched asks and is confined as its own preset says. \
     `effective` also holds `environment_passthrough`, the names of the gateway's environment \
     variables that commands are given too, which is set in the installation's `config.toml` \
     and cannot be saved here.\n\n\
     It applies when the person asks what sessions may do without asking, or asks for a \
     check to be relaxed, tightened or restored for a topic or for the whole installation, \
     which includes letting commands use a service on this machine through its local socket. \
     Where the sandbox kept a command from a socket, `sandbox_refused` in that command's \
     result can give the path. It applies too when they want to be asked about something, or \
     to stop being asked, however they put it, as in \"stop asking me about that site\" or \
     \"always ask before you use my bank login\": work out which thing they mean and move its \
     name on or off `waits_for_yes`, or `require_approval` where it is a tool.\n\n\
     How much agents may do unasked is the person's to want. Save a change that gives agents \
     more only when they have asked for it, and do not suggest one as a way past a question \
     that is waiting or a call that was refused. An entry added to `local_sockets` or \
     `egress_hosts`, or taken off `waits_for_yes`, holds for every agent in the scope from \
     then on, with nobody asked again. Taking a name off stops only the questions its list \
     raises. A session under the `workspace` preset also asks about whatever it was not given, \
     so where what they name is on neither list, do not save anything: tell them they can make \
     their next yes to it last, by saying \"allow for this topic\" or \"allow everywhere\".\n\n\
     A topic's checks are read here, one topic at a time; `topic` lists the topics with \
     their ids. With `scope: session`, `read` returns this session's `permission_preset`, and \
     `save` is refused: the preset of a session already open, this one or any other, is changed \
     with `conversation`. Which tools an agent may call is not a check and is not \
     set here: grants are narrowed per agent with `agent_definition`.\n\n\
     An installation or topic `save` is made only once the person has said yes to it. The call \
     puts the question to them, saying in words what would change, so you need not ask first. \
     Until they answer nothing has changed. It applies to turns \
     that start after it in every session of the scope, this one included, and stays until \
     it is saved again. It is recorded once in the audit trail against the calling session, \
     with the scope's settings before and after, and Settings shows the new state.";

pub(super) const IGNORED: &[IgnoredArguments] = &[IgnoredArguments {
    action: "read",
    arguments: &[
        "sandbox_enabled",
        "sandbox_network",
        "require_approval",
        "access_gate",
        "permission_preset",
        "waits_for_yes",
        "local_sockets",
        "egress_hosts",
    ],
}];

pub(super) fn parameters() -> Value {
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
                "items": {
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
                },
                "description": "For save: the granted tools that wait for the person's approval before each call in the scope's attended sessions. Each entry is a tool name or bundle name from the names read returns, or an entry object exactly as read returned it. The list replaces the scope's stored one, so include every entry that should remain; an empty list asks about no tool. Listing a tool does not grant it."
            },
            "access_gate": {
                "type": ["string", "null"],
                "enum": ["token", "warn", "off", null],
                "description": "For save with scope `install` only: what the gateway does with a request from another machine that carries no pairing token. `token`, the shipped default, refuses it; `warn` admits and logs it; `off` admits it."
            },
            "permission_preset": {
                "type": ["string", "null"],
                "enum": ["read_only", "workspace", "takes_what_it_needs", "unrestricted_but_asks", "unrestricted", null],
                "description": "For save: the preset a new session in the scope starts under. From the strictest: `read_only` reads, searches and browses, and changes nothing; `workspace`, the shipped default, called strict, has what the person gave it and asks for anything else; `takes_what_it_needs` also takes whatever else its work needs, and asks only for what is on `waits_for_yes`; `unrestricted_but_asks` has everything, and still asks for what is on that list; `unrestricted` has everything, asks for nothing on the list, and runs commands outside the sandbox. Sessions already open keep the preset they have."
            },
            "waits_for_yes": {
                "type": ["array", "null"],
                "items": { "type": "string" },
                "description": "For save: what an agent in the scope has only once the person says yes, each by its name. `administrator` is administrator rights, Docker's and Podman's sockets included; `unconfined` is running something outside Swage's limits; `private` is private keys, stored logins and Swage's own data, all together, so taking it off frees all of them. One thing is named by its kind and which one: `login:<name>`, with the name the person gave the login; `folder:<absolute path>`, for the folder and everything in it; `site:<host>`, for a site in the browser. The list replaces the scope's stored one, so read it first and include every entry that should remain; an empty list has nothing wait but what always does. A change to how freely an agent works, or to this list, always waits and is not listed. A tool goes in `require_approval`."
            },
            "local_sockets": {
                "type": ["array", "null"],
                "items": { "type": "string" },
                "description": "For save: every local (Unix) socket a sandboxed command may connect to beyond those it can always reach, such as the ones it makes itself and the ones in its workspace. Each entry is the path of a socket, or of a folder to allow every socket in it, either absolute or starting with `~/`. What listens on a socket runs outside the sandbox and can act as the person, so name the one socket that is needed in preference to its folder. Docker's or Podman's gives every command administrator rights over the machine, and the question put to the person says so. An empty list allows none beyond those."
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
                    { "required": ["waits_for_yes"] },
                    { "required": ["local_sockets"] },
                    { "required": ["egress_hosts"] }
                ]
            }
        ]
    })
}
