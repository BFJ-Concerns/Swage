use std::sync::Arc;

use serde_json::{Value, json};
use swage_core::ToolError;
use swage_storage::SqliteStorage;
use swage_storage::store::Storage;
use swage_tool::context::{MockToolContext, ToolContext};
use swage_tool::dispatch::ToolExecutionStrategy;
use swage_tool::tool::Tool;

use crate::tool::file_read::FileReadTool;
use crate::tool::program_output::Capture;
use crate::tool_executor::GatewayExecutionStrategy;

const MARKER: &str = "[REDACTED_SECRET]";

/// Letters that neither the ordinary text of these tests nor the marker
/// holds, so that one of them shown is a piece of a value shown.
const ONLY_IN_VALUES: &[char] = &['J', 'K', 'Q', 'V', 'W', 'X', 'Y', 'Z'];

const WORD: &str = "QZJKVWXYJQKZWVYX";
const LINES: &str = "QZJKVWXY\nJQKZWVYX\nXYWVKJZQ";
const ACCENTED: &str = "QZéJK€VW😀XY";

/// Calls made as a turn makes them, with what the model is given of each.
struct Machine {
    strategy: GatewayExecutionStrategy,
    storage: Arc<dyn Storage>,
    ctx: MockToolContext,
    folder: tempfile::TempDir,
}

impl Machine {
    fn holding(values: &[&str]) -> Self {
        let storage: Arc<dyn Storage> = Arc::new(SqliteStorage::in_memory().unwrap());
        storage
            .registered_secret_values()
            .replace(values.iter().map(|value| (*value).to_owned()).collect());
        let strategy = GatewayExecutionStrategy::new(
            None,
            tokio::sync::mpsc::unbounded_channel().0,
            None,
            Arc::new(crate::secret::SecretManager::new(Arc::clone(&storage))),
            Arc::clone(&storage),
            None,
        );
        let folder = tempfile::tempdir().unwrap();
        let mut ctx = MockToolContext::new("agent", "session");
        ctx.working_directory = folder.path().canonicalize().unwrap();
        Self {
            strategy,
            storage,
            ctx,
            folder,
        }
    }

    fn write(&self, name: &str, text: impl AsRef<[u8]>) {
        std::fs::write(self.folder.path().join(name), text).unwrap();
    }

    async fn call(&self, tool: &dyn Tool, params: Value) -> Value {
        let mut result = self
            .strategy
            .execute(tool, tool.name(), &params, &self.ctx)
            .await
            .unwrap()
            .to_string();
        self.storage.registered_secret_values().mask(&mut result);
        serde_json::from_str(&result).unwrap()
    }

    /// The result's own text and that of every call it offers to go on with.
    async fn followed(&self, tool: &dyn Tool, params: Value) -> Vec<String> {
        let mut result = self.call(tool, params).await;
        let mut pages = Vec::new();
        loop {
            pages.push(result["output"].as_str().unwrap().to_owned());
            assert!(pages.len() < 1_000, "the pages come to an end");
            let Some(next) = result.get("follow_up") else {
                return pages;
            };
            let arguments = next["arguments"].clone();
            result = if next["tool"] == "file_read" {
                self.call(
                    &FileReadTool {
                        max_output_bytes: 100_000,
                    },
                    arguments,
                )
                .await
            } else {
                self.call(tool, arguments).await
            };
        }
    }
}

fn shell(limit: usize) -> crate::tool::shell::ShellTool {
    crate::tool::shell::ShellTool::new(
        &swage_config::ToolConfig {
            max_output_bytes: limit,
            ..Default::default()
        },
        crate::tool::shell::ShellEnvironment::Inherited,
    )
}

#[track_caller]
fn nothing_of_a_value(shown: &str) {
    assert!(!shown.contains(ONLY_IN_VALUES), "{shown}");
}

/// Prints what it is given, kept as a Python program's printout is.
struct Prints {
    text: Vec<u8>,
    limit: usize,
}

#[async_trait::async_trait]
impl Tool for Prints {
    fn name(&self) -> &str {
        "prints"
    }
    fn description(&self) -> &str {
        "Prints."
    }
    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }
    fn requires_device_execution(&self) -> bool {
        true
    }
    async fn execute(&self, _: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let mut capture = Capture::leading(self.limit, "printed.txt");
        capture.read(ctx, self.text.as_slice()).await.unwrap();
        let mut result = json!({});
        capture.report_leading(ctx, self.limit, &mut result).await;
        Ok(result)
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_value_across_either_edge_of_what_a_long_output_leaves_out_is_not_shown() {
    let machine = Machine::holding(&[WORD, LINES, ACCENTED]);
    let encoded: String = WORD.bytes().map(|b| format!("%{b:02X}")).collect();
    let quoted = serde_json::to_string(LINES).unwrap();
    for value in [WORD, LINES, ACCENTED, &encoded, quoted.trim_matches('"')] {
        for into in 1..value.len() {
            // `into` bytes of it before the first cut, and after the second.
            let mut text = "a ".repeat(150);
            text.truncate(200 - into);
            text.push_str(value);
            text.push_str(&" b".repeat(300));
            text.push_str(value);
            text.push_str(&"c".repeat(200 - into));
            machine.write("said.txt", &text);
            let result = machine
                .call(&shell(400), json!({"command": "cat said.txt"}))
                .await;
            let output = result["output"].as_str().unwrap();
            assert!(output.starts_with("a a "), "{output}");
            assert!(output.ends_with("ccc"), "{output}");
            nothing_of_a_value(output);
            if value == encoded {
                assert!(!output.contains('%'), "{output}");
            }
            // The count is of what is not here.
            let (head, rest) = output.split_once("\n[stdout cut here: ").unwrap();
            assert_eq!(
                result["stdout_follow_up"]["arguments"]["offset_bytes"],
                head.len()
            );
            let (left_out, rest) = rest.split_once(" of ").unwrap();
            let (total, tail) = rest.split_once(" bytes left out]\n").unwrap();
            assert_eq!(total, text.len().to_string());
            assert_eq!(
                head.len() + tail.len() + left_out.parse::<usize>().unwrap(),
                text.len(),
                "{output}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn both_streams_of_a_command_are_cut_clear_of_values() {
    let machine = Machine::holding(&[LINES]);
    for before in 70..=100 {
        machine.write(
            "said.txt",
            format!("{}{LINES}{}", "a".repeat(before), "b".repeat(1_000)),
        );
        let result = machine
            .call(
                &shell(400),
                json!({"command": "cat said.txt; cat said.txt >&2"}),
            )
            .await;
        let (out, errors) = crate::tool::program_output::split_streams(&result);
        for stream in [out, errors] {
            nothing_of_a_value(stream);
            assert!(stream.starts_with("aaaa"), "{stream}");
            assert!(stream.contains("cut here"), "{stream}");
            assert!(stream.trim_end().ends_with("bbbb"), "{stream}");
        }
    }
}

/// An invalid byte displayed as U+FFFD still occupies one byte in the
/// saved file. A literal U+FFFD, by contrast, occupies three.
#[tokio::test(flavor = "multi_thread")]
async fn a_lossy_stream_continues_at_the_source_byte_after_the_clear_prefix() {
    let machine = Machine::holding(&[WORD, "QZ�JKVWXY"]);
    for (suffix, kept) in [
        (b"abcde".as_slice(), 100),
        (b"QZJKV", 95),
        (b"QZ\xffJK", 95),
        ("QZ�".as_bytes(), 95),
    ] {
        let mut text = vec![b'a'; 95];
        text[10] = 0xff;
        text.extend(suffix);
        text.extend(b"marker");
        text.extend([b'b'; 500]);
        machine.write("bytes", &text);
        let result = machine
            .call(&shell(400), json!({"command":"cat bytes; cat bytes >&2"}))
            .await;
        for stream in ["stdout", "stderr"] {
            let args = &result[format!("{stream}_follow_up")]["arguments"];
            assert_eq!(args["offset_bytes"], kept, "{stream}, {suffix:?}");
            let rest = machine
                .call(
                    &FileReadTool {
                        max_output_bytes: 1_000,
                    },
                    args.clone(),
                )
                .await;
            assert_eq!(
                rest["output"],
                String::from_utf8_lossy(&text[kept..]).as_ref()
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn moving_a_lossy_cut_either_way_keeps_the_text_around_a_masked_value() {
    let machine = Machine::holding(&["QZ�JKVWXY"]);
    let text = b"first QZ\xe2\x82JKVWXY then more text";
    let expected = format!("first {MARKER} then more text");
    machine.write("notes", text);
    for limit in [2, 6, 11, 12] {
        let pages = machine
            .followed(
                &FileReadTool {
                    max_output_bytes: limit,
                },
                json!({"path": "notes", "max_output_bytes": limit}),
            )
            .await;
        assert_eq!(pages.concat(), expected, "file limit {limit}");
        let printed = Prints {
            text: text.to_vec(),
            limit,
        };
        let pages = machine.followed(&printed, json!({})).await;
        assert_eq!(pages.concat(), expected, "print limit {limit}");
    }
}

/// Prints what it is given on both streams, kept as a command's are, and is
/// then stopped.
struct StoppedCommand {
    text: Vec<u8>,
    limit: usize,
}

#[async_trait::async_trait]
impl Tool for StoppedCommand {
    fn name(&self) -> &str {
        "stopped"
    }
    fn description(&self) -> &str {
        "Prints and is stopped."
    }
    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }
    fn requires_device_execution(&self) -> bool {
        true
    }
    async fn execute(&self, _: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        let mut out = Capture::sharing(self.limit, "out.txt");
        let mut errors = Capture::sharing(self.limit, "errors.txt");
        out.read(ctx, self.text.as_slice()).await.unwrap();
        errors.read(ctx, self.text.as_slice()).await.unwrap();
        let mut result = json!({"partial": true});
        crate::tool::program_output::report_streams(ctx, out, errors, self.limit, &mut result)
            .await;
        Ok(result)
    }
}

/// The second cut and the end can both fall inside one value, or each inside
/// one of its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_long_output_stopped_in_a_value_shows_none_of_it() {
    let machine = Machine::holding(&[WORD, LINES, ACCENTED]);
    for value in [WORD, LINES, ACCENTED] {
        for said in 1..value.len() {
            for before in ["", value, "b b b "] {
                let mut text = format!("{}{before}", "a ".repeat(40)).into_bytes();
                text.extend(&value.as_bytes()[..said]);
                for limit in (8..100).step_by(4) {
                    let result = machine
                        .call(
                            &StoppedCommand {
                                text: text.clone(),
                                limit,
                            },
                            json!({}),
                        )
                        .await;
                    let output = result["output"].as_str().unwrap();
                    nothing_of_a_value(output);
                    assert!(output.starts_with('a'), "{output}");
                    let (out, errors) = crate::tool::program_output::split_streams(&result);
                    for (stream, is_stdout) in [(out, true), (errors, false)] {
                        let (head, rest) = stream.split_once("\n[std").unwrap();
                        let (note, tail) = rest.split_once(" bytes left out]\n").unwrap();
                        let (_, counts) = note.split_once(": ").unwrap();
                        let (left_out, total) = counts.split_once(" of ").unwrap();
                        assert_eq!(total, text.len().to_string());
                        // A whole value that is shown is shown as the marker.
                        if !stream.contains(MARKER) {
                            let left_out = left_out.parse::<usize>().unwrap();
                            let counted = head.len() + tail.len() + left_out;
                            // The errors begin on a line of their own.
                            let line_end = usize::from(is_stdout && tail.ends_with('\n'));
                            assert!(
                                [counted, counted - line_end].contains(&text.len()),
                                "{output}"
                            );
                        }
                    }
                }
            }
        }
    }
}

/// The errors begin at the first line that begins as they do and is not one of
/// the ordinary output's own, which taking a value out can change.
#[tokio::test(flavor = "multi_thread")]
async fn a_commands_streams_are_told_apart_after_a_value_is_taken_out() {
    let machine = Machine::holding(&["QZJKVWXY\nQZ", "QZJK\nstderr: VWXY"]);
    let stopped = StoppedCommand {
        text: b"said QZJKVWXY\n".to_vec(),
        limit: 1_000,
    };
    let result = machine.call(&stopped, json!({})).await;
    assert_eq!(
        crate::tool::program_output::split_streams(&result),
        ("said \n", "said ")
    );

    let text = format!("{}QZJK\nstderr: VWXY{}", "a ".repeat(100), " b".repeat(15));
    // Never enough for the end to show the whole value.
    for limit in 60..180 {
        let command = StoppedCommand {
            text: text.clone().into_bytes(),
            limit,
        };
        let result = machine.call(&command, json!({})).await;
        let (out, errors) = crate::tool::program_output::split_streams(&result);
        for (stream, name) in [(out, "stdout"), (errors, "stderr")] {
            nothing_of_a_value(stream);
            assert!(stream.starts_with("a a "), "{limit}: {result}");
            assert!(
                stream.contains(&format!("[{name} cut here")),
                "{limit}: {result}"
            );
        }
    }
}

/// A command stopped as it prints a value has printed a part of it. One that
/// ends by itself said what it said.
#[tokio::test(flavor = "multi_thread")]
async fn a_value_a_command_was_stopped_in_is_not_shown() {
    let machine = Machine::holding(&[WORD]);
    let stopped = machine
        .call(
            &shell(1_000),
            json!({"command": "printf 'said QZJKVW'; sleep 30", "timeout_secs": 1}),
        )
        .await;
    assert_eq!(stopped["timed_out"], true, "{stopped}");
    let output = stopped["output"].as_str().unwrap();
    nothing_of_a_value(output);
    assert!(output.starts_with("said "), "{output}");

    let stopped = machine
        .call(
            &shell(20),
            json!({
                "command": format!("printf '{}QZJKVWXYJQKZW'; sleep 30", "a".repeat(50)),
                "timeout_secs": 1,
            }),
        )
        .await;
    assert_eq!(stopped["timed_out"], true, "{stopped}");
    nothing_of_a_value(stopped["output"].as_str().unwrap());

    let ended = machine
        .call(&shell(1_000), json!({"command": "printf 'plan Q'"}))
        .await;
    assert_eq!(ended["output"], "plan Q");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_long_printout_and_the_reads_that_carry_on_from_it_say_all_but_the_value() {
    let machine = Machine::holding(&[WORD, LINES]);
    for value in [WORD, LINES] {
        let text = format!("first é {value} then {}", "more ".repeat(20));
        for limit in 1..60 {
            let tool = Prints {
                text: text.clone().into_bytes(),
                limit,
            };
            assert_eq!(
                machine.followed(&tool, json!({})).await.concat(),
                text.replace(value, MARKER),
                "{limit}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_read_page_by_page_says_all_but_the_value() {
    let machine = Machine::holding(&[WORD, LINES]);
    for value in [WORD, LINES] {
        let text = format!("one\ntwo é {value} three\nfour {value}{value}\nfive\n");
        machine.write("notes.txt", &text);
        for limit in 1..80 {
            let pages = machine
                .followed(
                    &FileReadTool {
                        max_output_bytes: limit,
                    },
                    json!({"path": "notes.txt", "max_output_bytes": limit}),
                )
                .await;
            assert_eq!(pages.concat(), text.replace(value, MARKER), "{limit}");
        }
    }
}

/// A caller can ask for any byte, one inside a character included.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_read_from_any_byte_of_a_value_shows_none_of_it() {
    let machine = Machine::holding(&[ACCENTED]);
    machine.write("key.txt", format!("é{ACCENTED} after"));
    let tool = FileReadTool {
        max_output_bytes: 1_000,
    };
    for into in 1..ACCENTED.len() {
        let params = json!({"path": "key.txt", "offset_bytes": "é".len() + into});
        let result = machine.call(&tool, params).await;
        assert_eq!(result["output"], format!("{MARKER} after"), "{into}");
    }
    // Malformed text is still read from the byte asked for.
    machine.write("bytes", b"text \xE2\x82 text");
    let result = machine
        .call(&tool, json!({"path": "bytes", "offset_bytes": 6}))
        .await;
    assert_eq!(result["output"], "\u{fffd} text");
    assert_eq!(result["offset_bytes"], 6);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_passage_of_a_file_that_begins_or_ends_inside_a_value_shows_none_of_it() {
    let machine = Machine::holding(&[LINES]);
    machine.write("key.txt", format!("before\n{LINES}\nafter\nlast\n"));
    let tool = FileReadTool {
        max_output_bytes: 1_000,
    };
    for (selection, shown) in [
        (json!({"start_line": 3, "line_count": 1}), MARKER.to_owned()),
        (json!({"start_line": 3}), format!("{MARKER}\nafter\nlast\n")),
        (json!({"line_count": 2}), format!("before\n{MARKER}")),
        (
            json!({"offset_bytes": 10}),
            format!("{MARKER}\nafter\nlast\n"),
        ),
        (json!({"start_line": 5}), "after\nlast\n".to_owned()),
    ] {
        let mut params = selection.clone();
        params["path"] = json!("key.txt");
        let result = machine.call(&tool, params).await;
        assert_eq!(result["output"], shown, "{selection}");
        assert_eq!(result.get("follow_up"), None, "{selection}");
    }
}

/// A page is made into text from as much of its body as one result can hold.
#[tokio::test(flavor = "multi_thread")]
async fn a_fetched_page_whose_body_was_cut_in_a_value_shows_none_of_it() {
    struct Fetched(Value);

    #[async_trait::async_trait]
    impl Tool for Fetched {
        fn name(&self) -> &str {
            "fetched"
        }
        fn description(&self) -> &str {
            "Answers with a fetched page."
        }
        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }
        fn requires_device_execution(&self) -> bool {
            true
        }
        async fn execute(&self, _: Value, _: &dyn ToolContext) -> Result<Value, ToolError> {
            Ok(self.0.clone())
        }
    }

    let machine = Machine::holding(&[WORD]);
    let body = format!("<p>the key is {WORD} and more</p>");
    let begins = body.find(WORD).unwrap();
    for held in begins + 1..begins + WORD.len() {
        let page = crate::tool::url_fetch::html_page_cut_at(&body, held).await;
        assert!(page["output"].as_str().unwrap().contains('Q'), "{page}");
        let result = machine.call(&Fetched(page), json!({})).await;
        let shown = result["output"].as_str().unwrap();
        let rest = shown.trim().strip_prefix("the key is").unwrap();
        assert!(matches!(rest.trim(), "" | MARKER), "{held}: {shown}");
        assert_eq!(result["truncated"], true);
    }
}
