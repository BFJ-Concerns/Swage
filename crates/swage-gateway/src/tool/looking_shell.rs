//! The shells of an agent that may look at files and not change them: one that
//! reads them, and one that lists them and reads none.
//!
//! The kernel holds them and not the sandbox the turn runs in, so each is the
//! same limit whatever the agent's other commands may do, and on a machine
//! that cannot sandbox. Where the kernel cannot, each runs one command of
//! Swage's own and nothing else, which keeps itself to the same files
//! ([`LoneCommand`]).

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
use super::lone_command::LoneCommand;
use super::shell::{run_process, shell_command};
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
     Some systems cannot hold a whole shell to this. A call there is one `rg` or `ls` \
     command by itself, without pipes or other shell syntax, and does not see the machine's own \
     files. A call that asks for more is refused there and the refusal says why, so write \
     ordinary commands until you meet one.\n\n\
     `output` holds stdout, then stderr under `stderr:`. Check `success`, and where it \
     is false `diagnostic`, which says what ended the command. One ended at its time \
     limit (`timed_out`), or stopped before it finished, comes back `partial`, with \
     what it had written where that could be collected. A stream too long to return \
     shows its beginning and its end, with a line between them that says how much was \
     left out, and one that is not UTF-8 shows the wrong bytes replaced. Where it \
     could be saved, `stdout_artifact_path` or `stderr_artifact_path` names the file \
     that holds all of it that was collected. To read what was left out, make the \
     call in `stdout_follow_up` or `stderr_follow_up` as it is given, with the tool and \
     the arguments it names: it starts where the shown beginning stops, and the result \
     of each part gives the call for the next. Do not run the command again to see its \
     output, and do not work out a place to read from yourself. Where a stream was cut \
     and the result gives no such call, narrow the command.";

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
     Some systems cannot hold a whole shell to this. A call there is one `ls` or \
     `rg --files` command by itself, without pipes or other shell syntax, and does not see the \
     machine's own files. A call that asks for more is refused there and the refusal says \
     why, so write ordinary commands until you meet one.\n\n\
     `output` holds stdout, then stderr under `stderr:`. Check `success`, and where it \
     is false `diagnostic`, which says what ended the command. One ended at its time \
     limit (`timed_out`), or stopped before it finished, comes back `partial`, with \
     what it had written where that could be collected. A list too long to return shows \
     its beginning and its end, with a line between them that says how much was left \
     out. Where it could be saved, `stdout_artifact_path` names the file that holds all \
     of it that was collected. To read what was left out, make the call in \
     `stdout_follow_up` as it is given, with the tool and the arguments it names: it \
     starts where the shown beginning stops, and the result of each part gives the call \
     for the next. That call is allowed even where it has this tool read the kept file. \
     Do not run the command again to see its list, and do not work out a place to read \
     from yourself. Where the list was cut \
     and the result gives no such call, narrow the command.";

#[async_trait]
impl Tool for LookingShellTool {
    fn continuation_fields(&self) -> &[&str] {
        &["stdout_follow_up", "stderr_follow_up", "follow_up"]
    }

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
        if self.sees == Sees::Names
            && !super::lone_command::is_saved_output(arguments["path"].as_str()?)
        {
            return None;
        }
        super::shell::reading_as(tool, arguments, self.max_output_bytes)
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
                    "description": format!("Time limit in whole seconds, from 1 to {MAX_SHELL_TIMEOUT_SECS}. Omit for {} seconds here, or a paired device's own setting.", self.timeout.as_secs())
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
        // What the kernel can hold is settled as the call runs, which may be
        // on a paired machine with another kernel than this one's.
        shell_command(params, self.name())?;
        shell_timeout(params, self.timeout).map(|_| ())
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let command = shell_command(&params, self.name())?;
        let timeout = shell_timeout(&params, self.timeout)?;
        let page = super::lone_command::Stretch::saved_page(command, self.max_output_bytes);
        let command = page.as_ref().map_or(command, |page| page.command.as_str());
        let failed = |message: String| {
            ToolError::ExecutionFailed {
                name: self.name().to_owned(),
                message,
            }
            .before_execution()
        };
        let look = crate::tool::workspace::places_to_look(ctx, self.sees).map_err(failed)?;
        // The links last as long as the command that finds them.
        let (mut process, _links) = if self.held_by_kernel {
            self.shell(look, command).map_err(failed)?
        } else {
            let alone =
                LoneCommand::parse(command).map_err(|message| ToolError::InvalidParameters {
                    name: self.name().to_owned(),
                    message,
                })?;
            let process = alone
                .held_to(&look)
                .map_err(|error| failed(error.to_string()))?;
            (process, None)
        };
        process
            .current_dir(ctx.working_directory())
            .stdin(std::process::Stdio::null());
        run_process(
            process,
            self.name(),
            timeout,
            self.max_output_bytes,
            ctx,
            page,
        )
        .await
    }
}
