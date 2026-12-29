//! The administrator command and the arguments a schedule can declare for it.

use serde_json::{Value, json};
use swage_sandbox::MAX_SHELL_TIMEOUT_SECS;

pub(super) const NAME: &str = "administrator_command";

pub(super) const DESCRIPTION: &str = "Run one command with administrator rights on Linux or macOS. Use this tool for work \
     that needs `sudo`. Use `shell` for ordinary commands. Give exactly one of `command` \
     and `script`. Swage handles `sudo` and SSH, so omit those prefixes.\n\n\
     Swage asks the person when approval is needed. They alone choose whether to allow \
     one run, this exact command whenever needed, or any administrator command. If the \
     call says the question is still open, the command did not run. Leave it undone until \
     they approve it. If they refuse, do not ask again or run it another way. In either \
     case, carry on with independent work and tell them what is waiting or left undone.\n\n\
     Check `success` and `exit_code` (null if there was no exit code). `output` holds stdout \
     followed by stderr. `partial` means the command was interrupted or some output could \
     not be collected. `timed_out` marks a time limit. After a failure, interruption or \
     lost connection, check what changed on the target before repeating the command.";

pub(crate) fn parameters() -> Value {
    json!({
        "type": "object",
        "properties": {
            "command": {
                "type": "array",
                "minItems": 1,
                "prefixItems": [{ "type": "string", "pattern": "^/" }],
                "items": { "type": "string" },
                "description": "The executable's absolute path on the target machine followed by one string per argument. Each argument is literal, even if it contains spaces. There is no shell to expand variables, interpret quotes or run a pipeline."
            },
            "script": {
                "type": "string",
                "pattern": "^/",
                "description": "The absolute path of a shell script already on the target machine. Use this field for scripts so exact approval covers the file's contents. A changed script needs fresh approval even at the same path."
            },
            "machine": {
                "type": "string",
                "minLength": 1,
                "description": "The SSH destination as the person uses it with their existing SSH setup. Omit to run on the machine hosting Swage."
            },
            "login": {
                "type": "string",
                "pattern": "^login:.+",
                "description": "If `sudo` needs a password on the target, give the stored login's `name` (`login:<name>`). Never ask for the password in conversation or put it in arguments. Both are recorded.\n\n\
                                Use the `login` tool with `action` set to `list` to find a password for this account with no `only_on` restriction. If missing, use `ask` with `kind` set to `password`, a `name` and a `purpose` identifying the machine and account. Omit `site`. The request returns at once. Tell the person where to enter it privately as `entered_at` directs. Use the name in the later message confirming storage."
            },
            "timeout_secs": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_SHELL_TIMEOUT_SECS,
                "description": format!("Time limit in whole seconds from 1 to {MAX_SHELL_TIMEOUT_SECS}. Omit for the configured shell limit.")
            }
        },
        "oneOf": [{ "required": ["command"] }, { "required": ["script"] }],
        "additionalProperties": false
    })
}
