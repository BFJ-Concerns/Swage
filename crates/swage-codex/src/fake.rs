//! Scripted fake App Server transport used by protocol and gateway tests.

use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};

/// The thread and turn a scenario has opened, which the real server names on
/// everything it sends about them.
#[derive(Default)]
struct Opened {
    thread: Option<String>,
    turn: Option<String>,
}

impl Opened {
    /// Note the thread or turn `frame` opens, and name them on a frame about
    /// a turn that leaves them out, so a scenario says only what it is about.
    /// A frame that names its own thread or turn keeps it.
    fn stamp(&mut self, frame: &mut Value) {
        let id = |frame: &Value, path: &str| {
            frame
                .pointer(path)
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        self.thread = id(frame, "/result/thread/id").or(self.thread.take());
        self.turn = id(frame, "/result/turn/id").or(self.turn.take());
        let Some(params) = frame.get_mut("params").and_then(Value::as_object_mut) else {
            return;
        };
        if params.contains_key("thread") {
            return;
        }
        if let Some(thread) = &self.thread {
            params
                .entry("threadId")
                .or_insert_with(|| Value::from(thread.as_str()));
        }
        if let Some(turn) = &self.turn
            && !params.contains_key("turn")
        {
            params
                .entry("turnId")
                .or_insert_with(|| Value::from(turn.as_str()));
        }
    }
}

/// Run ordered JSON-RPC receive/send steps and return every received frame.
/// A scenario that keeps the server open goes on answering, with an empty
/// result, whatever it is asked after the last step.
///
/// A `wait_ms` among the frames to send holds back the ones after it for that
/// long. A step with an `anyOrder` list of steps in place of its own receives
/// one frame for each of them, in whichever order they come.
///
/// A thread opened under a named permission profile is reported to run under
/// it, as the real server reports it, unless the scenario says otherwise.
/// A userMessage with clientId `$client_user_message_id` echoes the id
/// supplied with the last input, including its absence, and one whose
/// content is `$input` echoes that input.
pub async fn run_scenario<R, W>(
    scenario: &Value,
    mut input: R,
    mut output: W,
) -> Result<Vec<Value>, String>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let steps = scenario
        .get("steps")
        .and_then(Value::as_array)
        .ok_or_else(|| "scenario.steps must be an array".to_string())?;
    let mut line = String::new();
    let mut opened = Opened::default();
    let (mut user_message_id, mut user_input) = (None, None);
    let mut received = Vec::with_capacity(steps.len());
    for (index, step) in steps.iter().enumerate() {
        let mut expected: Vec<&Value> = match step.get("anyOrder").and_then(Value::as_array) {
            Some(steps) => steps.iter().collect(),
            None => vec![step],
        };
        while !expected.is_empty() {
            line.clear();
            if input
                .read_line(&mut line)
                .await
                .map_err(|error| error.to_string())?
                == 0
            {
                return Err(format!("scenario step {index} expected a client frame"));
            }
            let frame: Value = serde_json::from_str(&line).map_err(|error| {
                format!("scenario step {index} received malformed JSON: {error}")
            })?;
            let mut at = None;
            for (candidate, step) in expected.iter().enumerate() {
                if receives(step, &frame, index)? {
                    at = Some(candidate);
                    break;
                }
            }
            let Some(at) = at else {
                let expected: Vec<_> = expected.iter().map(|step| &step["receive"]).collect();
                return Err(format!(
                    "scenario step {index} mismatch\nexpected: {expected:?}\nactual: {frame}"
                ));
            };
            let step = expected.remove(at);
            let request_id = frame.get("id").cloned();
            if let Some(input) = frame.pointer("/params/input") {
                user_input = Some(input.clone());
                user_message_id = frame.pointer("/params/clientUserMessageId").cloned();
            }
            let profile = frame.pointer("/params/permissions").cloned();
            received.push(frame);
            for scripted in step
                .get("send")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(raw) = scripted.get("raw").and_then(Value::as_str) {
                    output
                        .write_all(raw.as_bytes())
                        .await
                        .map_err(|error| error.to_string())?;
                    output
                        .write_all(b"\n")
                        .await
                        .map_err(|error| error.to_string())?;
                    continue;
                }
                if let Some(wait) = scripted.get("wait_ms").and_then(Value::as_u64) {
                    output.flush().await.map_err(|error| error.to_string())?;
                    tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
                    continue;
                }
                let mut frame = scripted.clone();
                if let Some(client_id) = frame.pointer_mut("/params/item/clientId")
                    && client_id.as_str() == Some("$client_user_message_id")
                {
                    *client_id = user_message_id.clone().unwrap_or(Value::Null);
                }
                if let Some(content) = frame.pointer_mut("/params/item/content")
                    && content.as_str() == Some("$input")
                {
                    *content = user_input.clone().unwrap_or(Value::Null);
                }
                if frame.get("id").and_then(Value::as_str) == Some("$request_id") {
                    frame["id"] = request_id.clone().unwrap_or(Value::Null);
                    if let Some(profile) = &profile
                        && let Some(result) = frame.get_mut("result").and_then(Value::as_object_mut)
                    {
                        result
                            .entry("activePermissionProfile")
                            .or_insert_with(|| serde_json::json!({ "id": profile }));
                    }
                }
                opened.stamp(&mut frame);
                output
                    .write_all(frame.to_string().as_bytes())
                    .await
                    .map_err(|error| error.to_string())?;
                output
                    .write_all(b"\n")
                    .await
                    .map_err(|error| error.to_string())?;
            }
            output.flush().await.map_err(|error| error.to_string())?;
        }
        if step.get("close").and_then(Value::as_bool).unwrap_or(false) {
            output.shutdown().await.map_err(|error| error.to_string())?;
            break;
        }
    }
    if scenario
        .get("keepOpen")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        loop {
            line.clear();
            let read = input.read_line(&mut line).await;
            if read.map_err(|error| error.to_string())? == 0 {
                break;
            }
            let frame: Value = serde_json::from_str(&line)
                .map_err(|error| format!("malformed JSON after the last step: {error}"))?;
            if let Some(id) = frame.get("id").filter(|_| frame.get("method").is_some()) {
                let answer = serde_json::json!({"jsonrpc":"2.0","id":id,"result":{}});
                output
                    .write_all(format!("{answer}\n").as_bytes())
                    .await
                    .map_err(|error| error.to_string())?;
                output.flush().await.map_err(|error| error.to_string())?;
            }
            received.push(frame);
        }
    }
    Ok(received)
}

/// Whether `step` is there to receive `frame`.
fn receives(step: &Value, frame: &Value, index: usize) -> Result<bool, String> {
    let expected = step
        .get("receive")
        .ok_or_else(|| format!("scenario step {index} omitted receive"))?;
    let exactly = step
        .get("receiveExact")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Ok(if exactly {
        expected == frame
    } else {
        contains(expected, frame)
    })
}

fn contains(expected: &Value, actual: &Value) -> bool {
    match (expected, actual) {
        (Value::Object(expected), Value::Object(actual)) => expected.iter().all(|(key, value)| {
            actual
                .get(key)
                .is_some_and(|actual| contains(value, actual))
        }),
        (Value::Array(expected), Value::Array(actual)) => {
            expected.len() == actual.len()
                && expected
                    .iter()
                    .zip(actual)
                    .all(|(expected, actual)| contains(expected, actual))
        }
        _ => expected == actual,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn scenario_expectations_match_nested_subsets() {
        let expected = json!({"method":"thread/start","params":{"sandbox":"read-only"}});
        let actual = json!({
            "jsonrpc":"2.0",
            "id":1,
            "method":"thread/start",
            "params":{"sandbox":"read-only","dynamicTools":[]}
        });
        assert!(contains(&expected, &actual));
        assert!(!contains(&json!({"method":"turn/start"}), &actual));
    }
}
