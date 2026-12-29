//! The shells of an agent that may look at files and not change them: one that
//! reads them, and one that lists them and reads none.
//!
//! The kernel holds them and not the sandbox the turn runs in, so each is the
//! same limit whatever the agent's other commands may do, and on a machine
//! that cannot sandbox. Where the kernel cannot, each runs one search and
//! nothing else, and Swage's own ripgrep keeps itself to the same files.

use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};
use swage_core::ToolError;
use swage_sandbox::{LookOnly, MAX_SHELL_TIMEOUT_SECS, shell_timeout};
use swage_tool::context::ToolContext;
use swage_tool::permission::{LISTING_SHELL, READ_ONLY_SHELL};
use swage_tool::tool::AboutOtherTools;
use tokio::process::Command;

use super::Tool;
use super::shell::{run_shell, shell_command};
use crate::programs::{self, ProgramLinks};

/// Where a machine keeps the programs everyone on it has. The person's own
/// lie in their home folder, which the command does not see.
const PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin:\
                    /run/current-system/sw/bin";

/// What a command sees of the files in the session's folders.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sees {
    /// What they are called and what is in them.
    Contents,
    /// What they are called.
    Names,
}

pub struct LookingShellTool {
    pub sees: Sees,
    pub timeout: Duration,
    pub max_output_bytes: usize,
    /// Whether this machine's kernel holds a command to looking, and so
    /// whether any command can be run.
    pub held_by_kernel: bool,
}

impl LookingShellTool {
    pub fn new(sees: Sees, settings: &swage_config::ToolConfig) -> Self {
        Self {
            sees,
            timeout: Duration::from_secs(settings.shell_timeout_secs),
            max_output_bytes: settings.max_output_bytes,
            held_by_kernel: swage_sandbox::KernelRefusals::holds_to_looking(),
        }
    }

    fn shell(
        &self,
        look: LookOnly,
        command: &str,
    ) -> Result<(Command, Option<ProgramLinks>), String> {
        let links = if programs::has_own_search(Some(PATH)) {
            None
        } else {
            Some(ProgramLinks::search().map_err(|error| error.to_string())?)
        };
        let path = links
            .as_ref()
            .map_or_else(|| PATH.to_owned(), |links| links.ahead_of(Some(PATH)));
        let process = swage_sandbox::looking_shell(look, command, &path)
            .map_err(|error| error.to_string())?;
        Ok((process, links))
    }
}

/// The arguments of the one search that `command` is. What `sh` would do with
/// it beyond splitting it into words is refused, since no `sh` runs it.
fn one_search(command: &str) -> Result<Vec<String>, String> {
    const ONLY: &str = "This system cannot hold a command to looking, so what runs here is one \
        `rg` command by itself";
    let mut quote = None;
    let mut characters = command.trim().chars().peekable();
    while let Some(character) = characters.next() {
        match (quote, character) {
            (Some(open), _) if character == open => quote = None,
            (None, '\'' | '"') => quote = Some(character),
            (None | Some('"'), '\\') => {
                characters.next();
            }
            (None, '|' | '&' | ';' | '<' | '>' | '(' | ')' | '\n') => {
                return Err(format!(
                    "{ONLY}, without pipes, redirections or a second command."
                ));
            }
            (None, '*' | '?' | '[' | '~') => {
                return Err(format!(
                    "{ONLY}, and no shell expands `{character}`. Put a pattern in quotes, \
                     choose files with `-g`, and write paths out."
                ));
            }
            (None | Some('"'), '`') => {
                return Err(format!("{ONLY}, and no shell runs what is in backquotes."));
            }
            (None | Some('"'), '$')
                if characters
                    .peek()
                    .is_some_and(|next| next.is_alphanumeric() || "_{(".contains(*next)) =>
            {
                return Err(format!(
                    "{ONLY}, and no shell expands `$`. Put a pattern that has one in single \
                     quotes."
                ));
            }
            _ => {}
        }
    }
    let mut words = shlex::split(command)
        .ok_or_else(|| "The command has a quote that is not closed.".to_owned())?;
    if words
        .first()
        .is_none_or(|program| program != programs::SEARCH)
    {
        return Err(format!("{ONLY}."));
    }
    words.remove(0);
    Ok(words)
}

/// What a model is told of the shell that reads files.
const READS: &str = "Look at files with a command that can read and can change nothing. It runs with \
     `sh -c`, as a fresh shell in the session's working directory with nothing on its \
     standard input. A `shell` call can have to wait for the person's yes where this one \
     does not, so look with this and keep `shell` for what changes something or needs \
     the network.\n\n\
     Find files with `rg --files` and text in them with `rg` (ripgrep), which takes \
     regular expressions and passes over hidden and git-ignored files unless given \
     `-uu`. The machine's other installed programs are there too.\n\n\
     The command reads the session's folders and the machine's own programs and \
     settings, as in `/usr` and `/etc`. Anywhere else is refused, usually with \
     \"Permission denied\", which says nothing of what is there. To look in another \
     folder, name it in `needs` as `folder.read:<path>` and make the call again.\n\n\
     It cannot write anywhere, in the working directory and `/tmp` included, or reach \
     the network, a local service or another running program. Nothing named in `needs` \
     changes that, so where one of these is refused, do the work without it. Pipes and \
     `/dev/null` work, so pass data through a pipe where you would have used a \
     temporary file.\n\n\
     Some systems cannot hold a whole shell to this. A call there is one `rg` command by \
     itself, without pipes or other shell syntax, and does not see the machine's own \
     files. A call that asks for more is refused there and the refusal says why, so write \
     ordinary commands until you meet one.\n\n\
     `output` holds stdout, then stderr under `stderr:`. Check `success`, and where it \
     is false `diagnostic`, which says what ended the command. One ended at its time \
     limit (`timed_out`), or stopped before it finished, comes back `partial`, with \
     what it had written where that could be collected. A stream too long to return is \
     cut in the middle, and one that is not UTF-8 shows the wrong bytes replaced. Its \
     `stdout_artifact_path` or `stderr_artifact_path` then names a file holding all of \
     it, and `stdout_follow_up` or `stderr_follow_up`, where there is one, the call that \
     reads it: use that to see the rest, not the command again. Where that call is a \
     `tail` and `head` command, it reads one stretch of the file, so move its start on \
     for the next. Where output was cut and there is no such call, narrow the command.";

/// The stretch of [`READS`] about the ordinary shell.
const BESIDE_A_SHELL: &str = " A `shell` call can have to wait for the person's yes where \
    this one does not, so look with this and keep `shell` for what changes something or \
    needs the network.";

/// What a model is told of the shell that lists files.
const LISTS: &str = "Find files by name, with a command that can list the session's folders and cannot read \
     the files in them. It runs with `sh -c`, as a fresh shell in the session's working \
     directory with nothing on its standard input. `ls`, `find` and pipes work as usual. \
     `rg --files` (ripgrep) needs `--no-ignore`, since it may not read the ignore files.\n\n\
     Opening a file in those folders, as `cat` or a search for text does, answers \
     \"Permission denied\". The machine's own programs and settings, as in `/usr` and \
     `/etc`, can be both listed and read. To list another folder, name it in `needs` as \
     `folder.read:<path>` and make the call again. Nothing named in `needs` lets the \
     command read the files there, write anywhere or reach the network, so where one of \
     these is refused, do the work without it.\n\n\
     Some systems cannot hold a whole shell to this. A call there is one `rg --files` \
     command by itself, without pipes or other shell syntax, and does not see the \
     machine's own files. A call that asks for more is refused there and the refusal says \
     why, so write ordinary commands until you meet one.\n\n\
     `output` holds stdout, then stderr under `stderr:`. Check `success`, and where it \
     is false `diagnostic`, which says what ended the command. One ended at its time \
     limit (`timed_out`), or stopped before it finished, comes back `partial`, with \
     what it had written where that could be collected. A list too long to return is cut \
     in the middle. `stdout_artifact_path` then names a file holding all of it, and \
     `stdout_follow_up`, where there is one, the call that reads it, which this tool is \
     allowed to do: use that to see the rest, not the command again. Where that call is \
     a `tail` and `head` command, it reads one stretch of the file, so move its start on \
     for the next. Where there is no such call, narrow the command.";

#[async_trait]
impl Tool for LookingShellTool {
    fn effect(&self, _params: &Value) -> swage_tool::session_policy::CallEffect {
        swage_tool::session_policy::CallEffect::Observe
    }

    fn name(&self) -> &str {
        match self.sees {
            Sees::Contents => READ_ONLY_SHELL,
            Sees::Names => LISTING_SHELL,
        }
    }

    fn display_hints(&self) -> swage_tool::tool::ToolDisplayHints {
        swage_tool::tool::ToolDisplayHints {
            summary_param: Some("command"),
        }
    }

    fn description(&self) -> &str {
        match self.sees {
            Sees::Contents => READS,
            Sees::Names => LISTS,
        }
    }

    fn about_other_tools(&self) -> &[AboutOtherTools] {
        match self.sees {
            Sees::Contents => &[AboutOtherTools {
                tools: &["shell"],
                text: BESIDE_A_SHELL,
            }],
            Sees::Names => &[],
        }
    }

    fn stands_in_for(&self, tool: &str, arguments: &Value) -> Option<Value> {
        self.held_by_kernel
            .then(|| super::shell::reading_as(tool, arguments, self.max_output_bytes))
            .flatten()
    }

    fn execution_outcome(
        &self,
        result: &Value,
    ) -> swage_protocol::client::conversation::ToolExecution {
        super::program_outcome(result)
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Shell source for `sh`."
                },
                "timeout_secs": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_SHELL_TIMEOUT_SECS,
                    "description": format!("Time limit in whole seconds, from 1 to {MAX_SHELL_TIMEOUT_SECS}. Omit for {} seconds.", self.timeout.as_secs())
                },
                (swage_tool::run_access::NEEDS): swage_tool::run_access::needs_schema()
            },
            "additionalProperties": false,
            "required": ["command"]
        })
    }

    /// It confines itself, and more narrowly than the turn's sandbox would.
    fn requires_device_execution(&self) -> bool {
        true
    }

    fn validate_call(&self, params: &Value) -> Result<(), ToolError> {
        let command = shell_command(params, self.name())?;
        if !self.held_by_kernel {
            one_search(command).map_err(|message| ToolError::InvalidParameters {
                name: self.name().to_owned(),
                message,
            })?;
        }
        shell_timeout(params, self.timeout).map(|_| ())
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let command = shell_command(&params, self.name())?;
        let timeout = shell_timeout(&params, self.timeout)?;
        let failed = |message: String| {
            ToolError::ExecutionFailed {
                name: self.name().to_owned(),
                message,
            }
            .before_execution()
        };
        let look = crate::tool::workspace::places_to_look(ctx, self.sees).map_err(failed)?;
        // The links last as long as the command that finds them.
        let (process, _links) = if self.held_by_kernel {
            self.shell(look, command).map_err(failed)?
        } else {
            let search = one_search(command).map_err(failed)?;
            let process = swage_sandbox::held_search(&look, &search)
                .map_err(|error| failed(error.to_string()))?;
            (process, None)
        };
        Box::pin(run_shell(
            self.name(),
            process,
            timeout,
            self.max_output_bytes,
            ctx,
        ))
        .await
    }
}
