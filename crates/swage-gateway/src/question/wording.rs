//! What a question says to the person: what would change, naming each topic,
//! conversation, secret, agent, schedule and folder as they know it.
//!
//! The question is worded once, before it is kept, so the page, a linked
//! chat and Activity all say the same thing ([`in_words`]). The call itself,
//! as the agent made it, stays beside the question for whoever wants to see
//! it. What the asker wrote beneath its own first line, such as what a folder
//! holds or what a plugin would be given, is kept beneath this one.
//!
//! A tool or an operation with no words of its own here is described by its
//! name and the names of the things its call points at, so a new one reads
//! plainly without being added.

use std::path::Path;

use serde_json::{Value, json};
use swage_protocol::client::permission::PermissionPreset;
use swage_protocol::client::question::{LocationAccess, QuestionSubject};
use swage_protocol::client::resource::{Resource, ResourceItem, WaitsForYes};
use swage_protocol::client::runtime_settings;
use swage_protocol::client::schedule::{GateConfig, GateObservation};
use swage_protocol::client::security_settings::{
    EffectiveSecurityChecks, SecuritySettingsResponse, SettingsScope,
};
use swage_protocol::client::settings_labels::{self, SettingLabels};
use swage_protocol::client::topic::default_workspace_permissions;
use swage_tool::permission::{LISTING_SHELL, READ_ONLY_SHELL};
use uuid::Uuid;

use super::keep_change::{Change, PutBack, Way};
use crate::state::AppState;
use crate::tool::{
    agent_definition::changed_tools, tools_question::DefinedTools, workflows::save_parameters,
};

/// How much of a name or a message a question quotes.
const QUOTED: usize = 80;

/// The question about `subject`, raised by `call` (a tool's name and its
/// arguments) of `agent_id` at work in `session_id`. `asked` is the question
/// as its asker put it.
#[cfg(test)]
pub(crate) async fn in_words(
    state: &AppState,
    session_id: Uuid,
    agent_id: &str,
    subject: &QuestionSubject,
    call: Option<&(String, Value)>,
    asked: String,
) -> String {
    in_words_for_place(state, session_id, agent_id, None, subject, call, asked).await
}

/// As [`in_words`], naming the schedule too where the question comes from a
/// schedule's run.
pub(crate) async fn in_words_for_place(
    state: &AppState,
    session_id: Uuid,
    agent_id: &str,
    schedule_id: Option<Uuid>,
    subject: &QuestionSubject,
    call: Option<&(String, Value)>,
    asked: String,
) -> String {
    let schedule = match schedule_id {
        Some(id) => state.storage.get_schedule(id).await.ok().flatten(),
        None => None,
    };
    in_words_for_schedule(
        state,
        session_id,
        agent_id,
        schedule.as_ref(),
        subject,
        call,
        asked,
    )
    .await
}

/// As [`in_words_for_place`], using an already-read [`Schedule`] snapshot so
/// the prompt wording and the `schedule_work` digest stamped into the
/// question's context always come from the same reading.
pub(crate) async fn in_words_for_schedule(
    state: &AppState,
    session_id: Uuid,
    agent_id: &str,
    schedule: Option<&swage_storage::Schedule>,
    subject: &QuestionSubject,
    call: Option<&(String, Value)>,
    asked: String,
) -> String {
    let who = agent_name(state, agent_id, session_id).await;
    let schedule = schedule.map(schedule_name);
    let act = match subject {
        QuestionSubject::Location { path, access } => folder_words(path, *access),
        QuestionSubject::Site { host } => format!("contact {host}"),
        QuestionSubject::Secret { name, site, .. } => {
            format!("enter the secret {} on {site}", quoted(name))
        }
        QuestionSubject::Skill { name, .. } => {
            format!("use the skill {} and run its scripts", quoted(name))
        }
        QuestionSubject::Resource { resource } if !resource.is_the_limits() => {
            resource_words(resource)
        }
        // A call can name another tool for use afterwards. Keep the
        // raising call in the details, but ask about what the yes grants.
        QuestionSubject::ToolCall { tool, action: None }
            if call.is_some_and(|(name, _)| name != tool) =>
        {
            allowed_words(subject)
        }
        QuestionSubject::ToolVersion { tool, .. } if asked.contains("\n\n") => match call {
            Some((name, arguments)) if name == "schedule" => match arguments["action"].as_str() {
                Some("create") => "make a schedule".to_owned(),
                Some("update") => match id_of(&arguments["schedule_id"]) {
                    Some(id) => match state.storage.get_schedule(id).await.ok().flatten() {
                        Some(schedule) => format!(
                            "change the schedule {} ({})",
                            quoted(&schedule.message),
                            short_uuid(schedule.id)
                        ),
                        None => "change a schedule".to_owned(),
                    },
                    None => "change a schedule".to_owned(),
                },
                _ => call_words(state, session_id, name, arguments).await,
            },
            Some((name, arguments)) if name == "workflow_run" => {
                match arguments["name"]
                    .as_str()
                    .filter(|name| !name.trim().is_empty())
                {
                    Some(workflow) => format!("run the workflow {}", quoted(workflow)),
                    None if arguments["source"]
                        .as_str()
                        .is_some_and(|source| !source.trim().is_empty()) =>
                    {
                        "run an inline workflow".to_owned()
                    }
                    None => call_words(state, session_id, name, arguments).await,
                }
            }
            Some((name, params)) if let Some(arguments) = save_parameters(name, params) => {
                match arguments["action"].as_str() {
                    Some("update") => "update a saved workflow".to_owned(),
                    _ => "save a workflow".to_owned(),
                }
            }
            Some((name, arguments)) if name == "agent_definition" => {
                let agent = match (
                    arguments["action"].as_str(),
                    arguments["display_name"].as_str(),
                    arguments["id"].as_str(),
                ) {
                    (Some("create"), Some(display), Some(id)) => {
                        agent_label_with_id(quoted(display), id)
                    }
                    (Some("create"), Some(display), None) => quoted(display),
                    (_, _, Some(id)) if arguments["scope"] != "topic" => {
                        agent_name_in(state, id, Uuid::nil()).await
                    }
                    (_, _, Some(id)) => agent_name(state, id, session_id).await,
                    _ => "an agent".to_owned(),
                };
                match arguments["action"].as_str() {
                    Some("create") => format!("create the agent {agent}"),
                    Some("update") => format!("change the agent {agent}"),
                    Some("delete") => format!("delete the agent {agent}"),
                    _ => call_words(state, session_id, name, arguments).await,
                }
            }
            Some((name, arguments)) if name == "task_definition" => {
                let task = arguments["id"]
                    .as_str()
                    .map(quoted)
                    .unwrap_or_else(|| "a task".to_owned());
                match arguments["action"].as_str() {
                    Some("delete") => format!("delete the task {task}"),
                    Some("upsert") => format!("save the task {task}"),
                    _ => call_words(state, session_id, name, arguments).await,
                }
            }
            Some((name, arguments)) => call_words(state, session_id, name, arguments).await,
            None => format!("use {}", spaced(tool)),
        },
        QuestionSubject::ToolCall { .. }
        | QuestionSubject::ToolVersion { .. }
        | QuestionSubject::Resource { .. } => match call {
            Some((tool, arguments)) => call_words(state, session_id, tool, arguments).await,
            None => return asked,
        },
        QuestionSubject::ScheduleNeeds { .. }
        | QuestionSubject::SignIn { .. }
        | QuestionSubject::Unsandboxed
        | QuestionSubject::Unrestricted
        | QuestionSubject::KeepChange { .. } => return asked,
    };
    let (line, beneath) = match act.split_once('\n') {
        Some((line, beneath)) => (line, Some(beneath)),
        None => (act.as_str(), None),
    };
    let mut question = match schedule {
        Some(schedule) => format!("Let {who} in the schedule {schedule} {line}?"),
        None => format!("Let {who} {line}?"),
    };
    if let Some(beneath) = beneath {
        question.push('\n');
        question.push_str(beneath);
    }
    if let Some((_, note)) = asked.split_once("\n\n") {
        question.push_str("\n\n");
        question.push_str(note);
    }
    question
}

/// A short name is enough only where the person knows where to read the rest.
fn schedule_name(schedule: &swage_storage::Schedule) -> String {
    let name = quoted(&schedule.message);
    let short = short_uuid(schedule.id);
    if name == format!("“{}”", schedule.message) {
        format!("{name} ({short})")
    } else {
        format!("{name} ({short}; full instructions on the Schedules page)")
    }
}

pub(crate) fn schedule_needs(schedule: &swage_storage::Schedule, needs: &[Resource]) -> String {
    let name = schedule_name(schedule);
    let mut question = match needs {
        [one] => format!(
            "Let the schedule {name} {}, every time it runs?",
            resource_words(one)
        ),
        needs => format!(
            "Let the schedule {name} do these, every time it runs?\n\n{}",
            each_on_a_line(needs.iter().map(resource_words))
        ),
    };
    describe_run(&mut question, schedule);
    question
}

/// Whether the stored tool call carries enough arguments for
/// [`in_words_for_schedule`] to name the actual act (such as the shell
/// command, file destination, or target schedule and action) rather than
/// falling back to a generic tool label.
async fn stored_call_names_act(
    state: &AppState,
    session_id: Uuid,
    tool: &str,
    arguments: &Value,
) -> bool {
    let has_text = |key: &str| {
        arguments
            .get(key)
            .and_then(Value::as_str)
            .is_some_and(|text| !text.trim().is_empty())
    };
    match tool {
        "shell" => has_text("command"),
        "file_write" => has_text("path"),
        "file_edit" => arguments["changes"]
            .as_array()
            .is_some_and(|changes| changes.iter().any(|c| c["path"].as_str().is_some())),
        "url_fetch" => has_text("url"),
        "web_search" => has_text("query"),
        "schedule" => schedule_words(state, arguments).await.is_some(),
        "wake_me_later" => has_text("delay") && has_text("message"),
        "workflow_run" => has_text("name") || has_text("source"),
        "workflow_save" | "workflow_scripts" => save_parameters(tool, arguments)
            .is_some_and(|save| matches!(save["action"].as_str(), Some("save" | "update"))),
        "agent_definition" => agent_words(state, session_id, arguments).await.is_some(),
        "task_definition" => task_words(state, arguments).await.is_some(),
        "plugin_package" => has_text("action"),
        _ => arguments.is_object(),
    }
}

/// Re-asking a specific schedule subject after an edit, worded by the same
/// [`in_words_for_schedule`] path as the first asking so every reopenable kind
/// keeps the exact act (such as run/remove/pause/resume and which schedule,
/// the shell command, or the file and its destination), plus any inspected
/// version note and the calling schedule's current work.
///
/// Returns `None` when the stored call no longer says enough to name the act
/// (or a `ToolVersion` lacks its reviewed note), so the caller refuses rather
/// than reopening a blind question.
pub(crate) async fn reopened_schedule_question(
    state: &AppState,
    session_id: Uuid,
    agent_id: &str,
    schedule: &swage_storage::Schedule,
    subject: &QuestionSubject,
    call: Option<&(String, Value)>,
    reviewed_note: Option<&str>,
) -> Option<String> {
    let reviewed_note = reviewed_note.map(str::trim).filter(|n| !n.is_empty());
    match subject {
        QuestionSubject::ToolVersion { .. } => {
            let (tool, arguments) = call?;
            reviewed_note?;
            if !stored_call_names_act(state, session_id, tool, arguments).await {
                return None;
            }
        }
        QuestionSubject::ToolCall { tool, .. } => {
            let (call_tool, arguments) = call?;
            if call_tool == tool
                && !stored_call_names_act(state, session_id, call_tool, arguments).await
            {
                return None;
            }
        }
        QuestionSubject::Resource { resource } if resource.is_the_limits() => return None,
        QuestionSubject::ScheduleNeeds { .. }
        | QuestionSubject::SignIn { .. }
        | QuestionSubject::Unsandboxed
        | QuestionSubject::Unrestricted
        | QuestionSubject::KeepChange { .. } => return None,
        QuestionSubject::Location { .. }
        | QuestionSubject::Site { .. }
        | QuestionSubject::Secret { .. }
        | QuestionSubject::Skill { .. }
        | QuestionSubject::Resource { .. } => {}
    }

    let asked = match reviewed_note {
        Some(note) => format!("Approval required\n\n{note}"),
        None => String::new(),
    };
    let mut question = in_words_for_schedule(
        state,
        session_id,
        agent_id,
        Some(schedule),
        subject,
        call,
        asked,
    )
    .await;
    describe_run(&mut question, schedule);
    Some(question)
}

/// A question and a notice describe the same work, including the full script
/// and full check so a person sees everything they are approving.
fn describe_run(text: &mut String, schedule: &swage_storage::Schedule) {
    describe_run_parts(text, schedule, true);
}

fn describe_run_parts(text: &mut String, schedule: &swage_storage::Schedule, include_check: bool) {
    crate::tool::schedule::append_resolved_work(
        text,
        schedule.script.as_ref(),
        false,
        include_check.then_some(schedule.gate.as_ref()).flatten(),
        false,
    );
    crate::tool::schedule::append_external_delivery_routing(
        text,
        "Sends output to",
        &schedule.delivery_routing,
    );
}

/// What differs between the check a schedule had and the one it has.
fn check_changes(was: Option<&GateConfig>, now: Option<&GateConfig>) -> Option<String> {
    let now = match (was, now) {
        (was, now) if was == now => return None,
        (_, None) => return Some("It no longer checks whether the agent needs to wake.".into()),
        (_, Some(now)) => now,
    };
    let mut parts = Vec::new();
    if was.is_none_or(|was| was.model != now.model) {
        parts.push(match was {
            Some(was) => format!(
                "The check runs on {} in place of {}.",
                quoted(&now.model),
                quoted(&was.model)
            ),
            None => format!("The check runs on {}.", quoted(&now.model)),
        });
    }
    let had = was.and_then(|was| was.criteria.as_deref());
    match now.criteria.as_deref() {
        same if same == had => {}
        Some(criteria) => parts.push(format!(
            "The check wakes the agent where this is so.\n\n{criteria}"
        )),
        None => parts.push(
            "The check now decides from the schedule’s instructions and how its last run went."
                .into(),
        ),
    }
    let files = |check: &GateConfig| -> Vec<String> {
        check
            .observations
            .iter()
            .map(|GateObservation::File { path }| path.clone())
            .collect()
    };
    let (had, has) = (was.map(files).unwrap_or_default(), files(now));
    if had != has {
        parts.push(if has.is_empty() {
            "The check no longer looks at any file.".into()
        } else {
            format!(
                "The check looks at these files.\n\n{}",
                each_on_a_line(has.into_iter())
            )
        });
    }
    Some(parts.join("\n\n"))
}

/// What the person reads when a schedule keeps a yes across a change.
pub(crate) fn schedule_keeps(
    before: &swage_storage::Schedule,
    schedule: &swage_storage::Schedule,
    allowed: &[QuestionSubject],
) -> String {
    let name = schedule_name(schedule);
    let changed = if schedule.message != before.message {
        format!("This schedule has new instructions, and keeps what you allowed it: {name}")
    } else if schedule.script.as_ref().is_some_and(|script| {
        before
            .script
            .as_ref()
            .is_none_or(|was| was.command != script.command)
    }) {
        format!("The schedule {name} has a new script, and keeps what you allowed it.")
    } else if schedule.script == before.script && before.gate.is_some() && schedule.gate.is_some() {
        format!(
            "The check of the schedule {name} has changed. The schedule keeps what you allowed it."
        )
    } else {
        format!("The schedule {name} has changed, and keeps what you allowed it.")
    };
    let mut told = format!(
        "{changed}\n\n{}\n\nYou can take any of these back at any time.",
        each_on_a_line(allowed.iter().map(allowed_words))
    );
    if before.script.is_some() && schedule.script.is_none() {
        told.push_str("\n\nIt no longer runs a script.");
    }
    if let (Some(was), Some(now)) = (&before.script, &schedule.script) {
        if !was.needs.is_empty() && now.needs.is_empty() {
            told.push_str("\n\nThe script no longer requests any extra access.");
        }
        if was.timeout_secs.is_some() && now.timeout_secs.is_none() {
            told.push_str("\n\nThe usual time limit for commands now applies.");
        }
    }
    let check_changed = check_changes(before.gate.as_ref(), schedule.gate.as_ref());
    if let Some(check) = &check_changed {
        told.push_str("\n\n");
        told.push_str(check);
    }
    describe_run_parts(&mut told, schedule, check_changed.is_none());
    told
}

/// What was changed, as the person is asked to keep it.
pub(crate) fn change_words(changes: &[Change]) -> String {
    let has = |wanted: fn(&Way) -> bool| changes.iter().find(|change| wanted(&change.way));
    if let Some(change) = has(|way| matches!(way, Way::ConversationModel(_))) {
        return format!(
            "{} answering in this conversation",
            quoted(model_of(&change.made))
        );
    }
    let model = has(|way| matches!(way, Way::DefaultModel));
    let voice = has(|way| matches!(way, Way::Voice(_))).is_some();
    let behind = has(|way| {
        matches!(
            way,
            Way::Provider(_) | Way::ModelBehind(_) | Way::ModelOffered(_)
        )
    })
    .is_some();
    match (behind, model, voice) {
        (true, _, false) => "the changed model settings".to_owned(),
        (true, _, true) => "the changed model settings and voice".to_owned(),
        (false, Some(_), true) => "the changed model and voice".to_owned(),
        (false, Some(change), false) => format!(
            "{} answering in new conversations",
            quoted(model_of(&change.made))
        ),
        (false, None, _) => "the changed voice".to_owned(),
    }
}

fn model_of(answering: &Value) -> &str {
    answering["model"].as_str().unwrap_or_default()
}

fn answering_words(answering: &Value) -> String {
    let model = quoted(model_of(answering));
    match answering["effort"].as_str() {
        Some(effort) => format!("{model} at {effort} effort"),
        None => model,
    }
}

/// The question whether `changes` stay.
pub(crate) fn keep_change(changes: &[Change], minutes: i64) -> String {
    let within = if minutes == 1 {
        "within a minute".to_owned()
    } else {
        format!("within {minutes} minutes")
    };
    if let [
        Change {
            way: Way::ConversationModel(_),
            was,
            ..
        },
    ] = changes
    {
        return format!(
            "Keep {}?\n\nIt goes back to {} unless you say to keep it {within}.",
            change_words(changes),
            answering_words(was)
        );
    }
    format!(
        "Keep {}?\n\nIt is now:\n{}\n\nUnless you say to keep it {within}, it goes back to:\n{}",
        change_words(changes),
        value_lines(changes, Side::Made),
        value_lines(changes, Side::Was)
    )
}

/// What the person reads once the changes they did not keep are over: what
/// went back, and what stays, why, and what they can do. `None` where there
/// is nothing of either.
pub(crate) fn not_kept(put_back: &PutBack) -> Option<String> {
    outcome(put_back, "since you did not say to keep the change")
}

/// The same of changes the person was never asked about.
pub(crate) fn never_asked(put_back: &PutBack) -> Option<String> {
    outcome(
        put_back,
        "since Swage could not ask you whether to keep an agent's change",
    )
}

fn outcome(put_back: &PutBack, why: &str) -> Option<String> {
    let mut told = Vec::new();
    let (here, settings): (Vec<_>, Vec<_>) = put_back
        .back
        .iter()
        .cloned()
        .partition(|change| matches!(change.way, Way::ConversationModel(_)));
    told.extend(here.iter().map(|change| {
        format!(
            "This conversation is answered by {} again, {why}.",
            answering_words(&change.made)
        )
    }));
    // Swage chose the default before, and chooses again from what is offered.
    let (chosen_anew, as_before): (Vec<_>, Vec<_>) = settings.into_iter().partition(|change| {
        change.way == Way::DefaultModel && model_of(&change.made) != model_of(&change.was)
    });
    if !as_before.is_empty() {
        told.push(format!(
            "These are as they were again, {why}:\n\n{}",
            value_lines(&as_before, Side::Was)
        ));
    }
    told.extend(chosen_anew.iter().map(|change| {
        let now = match model_of(&change.made) {
            "" => "No model is offered now, so none answers in new conversations. Add one in \
                   Settings, under Providers"
                .to_owned(),
            model => format!("Swage has chosen {} for new conversations", quoted(model)),
        };
        match model_of(&change.was) {
            "" => format!("{now}, {why}."),
            was => format!("{now}, {why} and {}.", no_longer_offered(was)),
        }
    }));
    told.extend(put_back.stayed.iter().map(stays));
    (!told.is_empty()).then(|| told.join("\n\n"))
}

/// Why a model cannot answer again, to stand within a sentence.
pub(crate) fn no_longer_offered(model: &str) -> String {
    format!("{} is no longer offered", quoted(model))
}

/// That a change stays because it could not be put back, with why and what the
/// person can do.
pub(crate) fn stays((change, why): &(Change, String)) -> String {
    let because = match why.trim().trim_end_matches('.') {
        "" => String::new(),
        why => format!(", because {why}"),
    };
    let model = quoted(model_of(&change.made));
    match &change.way {
        Way::ConversationModel(_) => format!(
            "{model} still answers in this conversation: it could not be changed back{because}. \
             You can choose another model beneath the message box, or ask for one here."
        ),
        Way::DefaultModel => format!(
            "{model} still answers in new conversations: it could not be changed back{because}. \
             You can choose another default model in Settings, under Providers."
        ),
        Way::Voice(_) => format!(
            "An agent's change to the voice stays: it could not be changed back{because}. You \
             can change it in Settings, under Voice. It is now:\n{}",
            value_lines(std::slice::from_ref(change), Side::Made)
        ),
        Way::Provider(_) | Way::ModelBehind(_) | Way::ModelOffered(_) => format!(
            "An agent's change to the settings of a model stays: it could not be changed \
             back{because}. You can change it in Settings, under Providers. It is now:\n{}",
            value_lines(std::slice::from_ref(change), Side::Made)
        ),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Side {
    Was,
    Made,
}

/// One side of `changes`, a line for each setting that differs between the
/// two, named as the Settings pages name it. A key is told apart from another
/// and never shown, and an address is shown by its server alone, since it can
/// hold a key.
fn value_lines(changes: &[Change], side: Side) -> String {
    let labels = &settings_labels::SETTINGS_DOCUMENT;
    let mut lines = Vec::new();
    for Change { way, was, made } in changes {
        let (shown, other) = match side {
            Side::Was => (was, made),
            Side::Made => (made, was),
        };
        let mut settings = json!({});
        match way {
            Way::DefaultModel => {
                let model = Some(model_of(shown)).filter(|model| !model.is_empty());
                settings["default_model"] = json!(model);
            }
            Way::Voice(field) => {
                let is_address = runtime_settings::address_fields()
                    .iter()
                    .any(|path| path.as_slice() == ["voice", field.as_str()]);
                settings["voice"][field] = if is_address {
                    json!(server_of(shown, other, side))
                } else {
                    shown.clone()
                };
            }
            Way::ConversationModel(_) => {
                lines.push(format!(
                    "- Model of this conversation: {}",
                    answering_words(shown)
                ));
                continue;
            }
            Way::ModelBehind(_) if shown.is_null() || other.is_null() => continue,
            Way::ModelBehind(key) => {
                for field in ["provider_id", "model_id"] {
                    if shown[field] != other[field] {
                        settings["models"][key][field] = shown[field].clone();
                    }
                }
            }
            Way::ModelOffered(key) if shown.is_null() || other.is_null() => {
                lines.push(format!("- Model {}: {}", quoted(key), presence(shown)));
                continue;
            }
            Way::ModelOffered(key) => {
                settings["models"][key]["offered"] = shown["offered"].clone();
            }
            Way::Provider(id) if shown.is_null() || other.is_null() => {
                lines.push(format!("- Provider {}: {}", quoted(id), presence(shown)));
                continue;
            }
            Way::Provider(id) => {
                for field in ["protocol", "api", "adapter"] {
                    if shown[field] != other[field] {
                        settings["providers"][id][field] = shown[field].clone();
                    }
                }
                if shown["base_url"] != other["base_url"] {
                    settings["providers"][id]["base_url"] =
                        json!(server_of(&shown["base_url"], &other["base_url"], side));
                }
                let key = |row: &Value| {
                    [
                        row["api_key_secret_ref"].clone(),
                        row["api_key_env"].clone(),
                    ]
                };
                if key(shown) != key(other) {
                    settings["providers"][id]["api_key"] = json!(match side {
                        _ if key(shown).iter().all(Value::is_null) => "none",
                        Side::Was => "the one before",
                        Side::Made => "a new one",
                    });
                }
            }
        }
        if settings.as_object().is_some_and(|named| !named.is_empty()) {
            lines.push(setting_lines(labels, &settings));
        }
    }
    lines.join("\n")
}

fn presence(row: &Value) -> &'static str {
    if row.is_null() { "removed" } else { "set up" }
}

/// The server the address `shown` leads to, told apart from the `other`
/// address where that is on the same one.
fn server_of(shown: &Value, other: &Value, side: Side) -> Option<String> {
    let server = |address: &Value| address.as_str().and_then(crate::settings::told_base_url);
    let here = server(shown)?;
    if server(other).as_ref() != Some(&here) {
        return Some(here);
    }
    Some(match side {
        Side::Was => format!("the address before, at {here}"),
        Side::Made => format!("another address at {here}"),
    })
}

fn each_on_a_line(items: impl Iterator<Item = String>) -> String {
    items
        .map(|item| format!("- {item}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// What an answer remembered as `subject` lets an agent do.
fn allowed_words(subject: &QuestionSubject) -> String {
    match subject {
        QuestionSubject::Secret { name, site, .. } => {
            format!("enter the secret {} on {site}", quoted(name))
        }
        QuestionSubject::Skill { name, .. } => format!("use the skill {}", quoted(name)),
        QuestionSubject::ToolCall {
            tool,
            action: Some(action),
        } => format!("use {} to {}", spaced(tool), spaced(action)),
        QuestionSubject::ToolVersion { tool, .. } => {
            format!("repeat the same {} call on the same version", spaced(tool))
        }
        subject => subject.resource().map_or_else(
            || spaced(subject.kind().as_str()),
            |resource| resource_words(&resource),
        ),
    }
}

/// What using `resource` is, after "let the agent".
pub(crate) fn resource_words(resource: &Resource) -> String {
    let act = match &resource.item {
        ResourceItem::Folder { path, access } => folder_words(path, *access),
        ResourceItem::Tool { name } => format!("use the “{name}” tool"),
        ResourceItem::Login { name, .. } => format!("use the login {}", quoted(name)),
        ResourceItem::Setting { name } => format!("change {}", spaced(name)),
        ResourceItem::Site { host } => format!("contact {host}"),
        ResourceItem::LocalService { path } => {
            format!(
                "use the service at {} on this computer",
                home_as_tilde(path)
            )
        }
        ResourceItem::AdministratorCommand { call } => {
            let swage_protocol::client::resource::AdministratorCommand {
                destination,
                login,
                command,
                script,
                digest,
                ..
            } = call.as_ref();
            let target = destination.as_ref().map_or_else(
                || "this computer".to_owned(),
                |host| format!("{} over SSH", quoted(host)),
            );
            let with = login.as_ref().map_or_else(
                || "without a password".to_owned(),
                |name| format!("with the password from {}", quoted(name)),
            );
            let mut action = match script {
                Some(path) => format!("the shell script {path:?}"),
                None if command.is_empty() => "any command".to_owned(),
                None => command
                    .iter()
                    .map(|arg| format!("{arg:?}"))
                    .collect::<Vec<_>>()
                    .join(" "),
            };
            if let Some(version) = digest {
                action = format!("{action} (script version {version})");
            }
            format!("run {action} as administrator on {target} {with}")
        }
        ResourceItem::Administrator => "use administrator rights".to_owned(),
        ResourceItem::Unconfined => "run things outside Swage’s limits".to_owned(),
    };
    match &resource.machine {
        Some(machine) => format!("{act} on {machine}"),
        None => act,
    }
}

fn folder_words(path: &str, access: LocationAccess) -> String {
    let folder = home_as_tilde(path);
    match access {
        LocationAccess::Read => format!("read {folder}"),
        LocationAccess::Write => format!("read and change {folder}"),
    }
}

/// What `tool` called with `arguments` would do. What does not fit in a
/// sentence goes on the lines after the first.
pub(crate) async fn call_words(
    state: &AppState,
    session_id: Uuid,
    tool: &str,
    arguments: &Value,
) -> String {
    let text = |key: &str| arguments[key].as_str().filter(|text| !text.is_empty());
    let path = |key: &str| text(key).map(home_as_tilde);
    if let Some(command) =
        text("command").filter(|_| ["shell", READ_ONLY_SHELL, LISTING_SHELL].contains(&tool))
    {
        return format!("run this command\n\n{command}");
    }
    match tool {
        "file_write" => {
            if let Some(file) = path("path") {
                return format!("write the file {file}");
            }
        }
        "file_edit" => {
            let mut files: Vec<_> = arguments["changes"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|change| change["path"].as_str())
                .map(home_as_tilde)
                .collect();
            let mut seen = std::collections::HashSet::new();
            files.retain(|file| seen.insert(file.clone()));
            match files.as_slice() {
                [] => {}
                [file] => return format!("change the file {file}"),
                files => {
                    return format!(
                        "change these files\n\n{}",
                        each_on_a_line(files.iter().cloned())
                    );
                }
            }
        }
        "url_fetch" => {
            if let Some(url) = text("url") {
                return format!("fetch {url}");
            }
        }
        "web_search" => {
            if let Some(query) = text("query") {
                return format!("search the web for {}", quoted(query));
            }
        }
        "security_settings" => return security_words(state, session_id, arguments).await,
        "agent_definition" => {
            if let Some(words) = agent_words(state, session_id, arguments).await {
                return words;
            }
        }
        "task_definition" => {
            if let Some(words) = task_words(state, arguments).await {
                return words;
            }
        }
        "schedule" => {
            if let Some(words) = schedule_words(state, arguments).await {
                return words;
            }
        }
        "wake_me_later" => {
            if let (Some(delay), Some(message)) = (text("delay"), text("message")) {
                return format!("wake this conversation in {delay}\n\n{message}");
            }
        }
        "workflow_run" => {
            let mut words = if let Some(name) = text("name") {
                format!("run the workflow {}", quoted(name))
            } else if let Some(source) = text("source") {
                format!("run an inline workflow\n\nInline workflow script:\n\n{source}")
            } else {
                String::new()
            };
            if !words.is_empty() {
                if let Some(args) = arguments.get("args").filter(|v| !v.is_null()) {
                    let formatted =
                        serde_json::to_string_pretty(args).unwrap_or_else(|_| args.to_string());
                    words.push_str(&format!("\n\nArguments:\n\n{formatted}"));
                }
                if let Some(budget) = arguments.get("budget").filter(|v| !v.is_null()) {
                    let formatted =
                        serde_json::to_string_pretty(budget).unwrap_or_else(|_| budget.to_string());
                    words.push_str(&format!("\n\nBudget:\n\n{formatted}"));
                }
                return words;
            }
        }
        _ => {}
    }
    if let Some(operation) = text("operation")
        && let Some(summary) = crate::tool::resource::approval_summary(tool, operation)
    {
        return operation_words(state, session_id, operation, summary, arguments).await;
    }
    let act = match text("action").or_else(|| text("operation")) {
        Some(action) => format!("use {} to {}", spaced(tool), spaced(action)),
        None => format!("use {}", spaced(tool)),
    };
    with_names(state, act, arguments).await
}

/// What one operation of a tool made from a screen's routes would do.
/// `summary` is the route's own line.
async fn operation_words(
    state: &AppState,
    session_id: Uuid,
    operation: &str,
    summary: &str,
    arguments: &Value,
) -> String {
    let (path, body) = (&arguments["path"], &arguments["body"]);
    let topic = async |id: &Value| match id_of(id) {
        Some(id) => topic_name(state, id)
            .await
            .map(|name| format!("{name} ({})", short_uuid(id))),
        None => None,
    };
    let conversation = async |id: &Value| match id_of(id) {
        Some(id) if id == session_id => "this conversation".to_owned(),
        Some(id) => conversation_name(state, id).await.map_or_else(
            || format!("conversation {}", short_uuid(id)),
            |name| format!("the conversation {name} ({})", short_uuid(id)),
        ),
        None => "a conversation".to_owned(),
    };
    // The routes to one folder of a topic call the topic's id `topic_id`.
    let in_topic = async || {
        let id = path.get("topic_id").unwrap_or(&path["id"]);
        topic(id)
            .await
            .map_or_else(|| "a topic".to_owned(), |name| format!("the topic {name}"))
    };
    let attached = async || match id_of(&path["workspace_id"]) {
        Some(id) => attached_folder(state, id).await,
        None => None,
    };
    let folder = || {
        body["path"]
            .as_str()
            .map_or_else(|| "a folder".to_owned(), home_as_tilde)
    };
    match operation {
        "attach_topic_workspace" => {
            // As the route reads them, which has its own rule for none given.
            let permissions = serde_json::from_value::<Vec<String>>(body["permissions"].clone())
                .unwrap_or_else(|_| default_workspace_permissions());
            let writes = permissions.iter().any(|permission| permission == "write");
            format!(
                "give every conversation in {} the folder {}, to {} and follow its instructions",
                in_topic().await,
                folder(),
                if writes { "read and change" } else { "read" }
            )
        }
        "relink_topic_workspace" => format!(
            "give every conversation in {} the folder {} in place of {}",
            in_topic().await,
            folder(),
            attached()
                .await
                .unwrap_or_else(|| "one it has now".to_owned())
        ),
        "update_topic_workspace_trust" => {
            let attachment = match id_of(&path["workspace_id"]) {
                Some(id) => state
                    .storage
                    .get_workspace_attachment(id)
                    .await
                    .ok()
                    .flatten(),
                None => None,
            };
            let folder_label = attachment
                .as_ref()
                .map(|ws| format!("the folder {}", home_as_tilde(&ws.path)))
                .unwrap_or_else(|| "a folder".to_owned());
            let writes = attachment.as_ref().is_none_or(|ws| {
                ws.permissions
                    .iter()
                    .any(|permission| permission == "write")
            });
            let access = if writes { "read and change" } else { "read" };
            if body["is_trusted"] == false {
                format!(
                    "stop trusting {folder_label} of {}, stopping its instructions and taking away access to it",
                    in_topic().await
                )
            } else {
                format!(
                    "trust {folder_label} of {}, following its instructions and letting agents {access} it",
                    in_topic().await
                )
            }
        }
        "set_default_agent" => {
            let place = match topic(&body["topic_id"]).await {
                Some(name) => format!("new conversations in the topic {name}"),
                None => "new conversations".to_owned(),
            };
            // With no topic named, the choice is the installation's, which
            // takes the definition every topic sees.
            let chosen_for = id_of(&body["topic_id"]).unwrap_or_default();
            match body["agent_id"].as_str() {
                Some(agent) => format!(
                    "start {place} with {}",
                    agent_name_in(state, agent, chosen_for).await
                ),
                None => format!("start {place} with the agent they would otherwise have"),
            }
        }
        "create_channel_link_code" => {
            "make a code that links a chat to Swage: whoever sends it can talk to Swage as you do"
                .to_owned()
        }
        "propose_turn_graph" => "change what runs at each step of every reply".to_owned(),
        "activate_turn_graph_revision" => format!(
            "put back revision {} of what runs at each step of every reply",
            path["revision"]
        ),
        "submit_turn" => format!(
            "send a message to {}, which its agent takes as yours\n\n{}",
            conversation(&body["conversation_id"]).await,
            body["message"].as_str().unwrap_or_default()
        ),
        "switch_permission_preset" => {
            let preset = serde_json::from_value::<PermissionPreset>(body["preset"].clone())
                .map_or_else(|_| "another setting".to_owned(), preset_words);
            let asking = if body["ask_before_changes"] == true {
                "It asks you before it changes anything."
            } else {
                "It does not ask you before each change."
            };
            format!(
                "set {} to {preset}\n\n{asking}",
                conversation(&path["id"]).await
            )
        }
        "change_settings" => format!(
            "change these settings\n\n{}{}",
            setting_lines(&settings_labels::SETTINGS_DOCUMENT, &body["change"]),
            billing_words(&body["change"])
        ),
        "save_provider_wrappers" => {
            let plugins: Vec<_> = body["wrappers"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|wrapper| wrapper["plugin"].as_str())
                .map(quoted)
                .collect();
            if plugins.is_empty() {
                "take every plugin away from around what Swage sends to a model".to_owned()
            } else {
                format!(
                    "have these plugins, and no others, read and change everything Swage sends \
                     to a model, outside the sandbox: {}",
                    plugins.join(", ")
                )
            }
        }
        _ => {
            let summary = summary.trim_end_matches('.');
            let act = match summary.chars().next() {
                Some(first) => {
                    first.to_lowercase().collect::<String>() + &summary[first.len_utf8()..]
                }
                None => spaced(operation),
            };
            with_names(state, act, arguments).await
        }
    }
}

/// What the turns of each provider would be billed to once `change` says
/// whether its program may work on whatever it is set up with.
fn billing_words(change: &Value) -> String {
    let providers = change["providers"].as_object().into_iter().flatten();
    providers
        .filter_map(|(id, provider)| Some((id, provider.get("program_setup")?)))
        .map(|(id, chosen)| {
            let id = quoted(id);
            if chosen == true {
                format!(
                    "\n\nThe turns of {id} would then run on whatever its program is set up with \
                     on this computer, such as a gateway, an API key or a cloud account, and be \
                     billed there and not to your plan."
                )
            } else {
                format!("\n\nThe turns of {id} would then be billed to your plan, or not run.")
            }
        })
        .collect()
}

/// How freely each preset lets an agent work, as a person reads it.
fn preset_words(preset: PermissionPreset) -> String {
    let then = match preset {
        PermissionPreset::Workspace => "it asks you for the rest",
        PermissionPreset::TakesWhatItNeeds => "it asks you only for what is on your list",
        PermissionPreset::UnrestrictedButAsks => {
            "it runs commands inside the sandbox and asks you only for what is on your list"
        }
        PermissionPreset::Unrestricted => "it asks nothing and runs commands outside the sandbox",
    };
    format!("“{}”, where {then}", preset.describe())
}

async fn security_words(state: &AppState, session_id: Uuid, arguments: &Value) -> String {
    let topic = match arguments["scope"].as_str() {
        Some("topic") => match id_of(&arguments["topic_id"]) {
            Some(id) => Some(id),
            None => match state.storage.get_session(session_id).await {
                Ok(Some(session)) => Some(session.topic_id),
                _ => None,
            },
        },
        _ => None,
    };
    let place = limited_place(state, topic).await;
    if arguments["action"] == "read" {
        return format!("read what limits agents in {place}");
    }
    let mut lines = Vec::new();
    for (key, value) in arguments.as_object().into_iter().flatten() {
        match key.as_str() {
            "scope" | "topic_id" | "action" | "list_baseline" => {}
            "waits_for_yes" => {
                let read = &arguments["list_baseline"]["waits_for_yes"];
                lines.extend(list_words(state, topic, value, read).await);
            }
            _ => lines.extend(security_lines(key, value)),
        }
    }
    limits_changed(&place, &lines)
}

/// What a save of the security settings changed, using the two readings from
/// the save rather than the list the agent saw earlier, or `None` where it
/// changed nothing. A hand edit can leave what is written apart from what is
/// in force until a restart loads it. A change to what is written is told as
/// that, with the part of it that waits for the restart, and so is a change
/// that brought into force what was written already.
pub(crate) async fn saved_security(
    state: &AppState,
    before: &SecuritySettingsResponse,
    saved: &SecuritySettingsResponse,
) -> Option<String> {
    let topic = match &saved.scope {
        SettingsScope::Topic { topic_id } => Some(*topic_id),
        _ => None,
    };
    let was_set = serde_json::json!(before.overrides);
    let is_set = serde_json::json!(saved.overrides);
    let was_in_force = serde_json::json!(before.effective);
    let in_force = serde_json::json!(saved.effective);
    let is_written = serde_json::json!(written(saved));
    let mut lines = Vec::new();
    for (key, now) in in_force.as_object().into_iter().flatten() {
        let rewritten = was_set[key] != is_set[key];
        let took_effect = was_in_force[key] != *now;
        if !rewritten && !took_effect {
            continue;
        }
        if key == "waits_for_yes" {
            lines.extend(saved_list_changes(before, saved));
            continue;
        }
        let value = if rewritten { &is_set[key] } else { now };
        let waits = rewritten && is_written[key] != *now;
        let mut told = security_lines(key, value);
        match &mut told[..] {
            _ if !waits => {}
            // A list told a line to an entry waits as a whole.
            [_, _, ..] => told.push(format!("- all of these apply {AFTER_A_RESTART}")),
            told => {
                let how_much = if took_effect { "all of it " } else { "" };
                for line in told {
                    line.push_str(&format!(" ({how_much}{AFTER_A_RESTART})"));
                }
            }
        }
        lines.extend(told);
    }
    if lines.is_empty() {
        return None;
    }
    let place = limited_place(state, topic).await;
    Some(limits_changed(&place, &lines))
}

/// What a restart would put in force, which is what is written.
fn written(reading: &SecuritySettingsResponse) -> &EffectiveSecurityChecks {
    reading
        .after_restart
        .as_ref()
        .map_or(&reading.effective, |later| &later.checks)
}

/// When a change that is written and not yet in force comes to apply.
const AFTER_A_RESTART: &str = "once you restart Swage";

/// What a save moved on and off the list of what waits for the person's yes,
/// in what is in force and then in what is written alone, which a restart
/// loads.
fn saved_list_changes(
    before: &SecuritySettingsResponse,
    saved: &SecuritySettingsResponse,
) -> Vec<String> {
    let in_force = &saved.effective.waits_for_yes;
    let moved = [
        (true, &before.effective.waits_for_yes, in_force),
        (
            false,
            &written(before).waits_for_yes,
            &written(saved).waits_for_yes,
        ),
    ];
    let mut told: Vec<&WaitsForYes> = Vec::new();
    let mut lines = Vec::new();
    for (now, from, to) in moved {
        let moves = [(false, from, to), (true, to, from)];
        for (asks, has, lacks) in moves {
            for entry in has.iter().filter(|entry| !lacks.contains(entry)) {
                if told.contains(&entry) {
                    continue;
                }
                told.push(entry);
                lines.push(match (now, asks) {
                    (true, asks) => list_line(asks, entry),
                    (false, asks) => format!(
                        "- {AFTER_A_RESTART}, agents {} you before they {}{}",
                        if asks { "ask" } else { "do not ask" },
                        entry_words(entry),
                        if in_force.contains(entry) == asks {
                            ", as now"
                        } else {
                            ""
                        }
                    ),
                });
            }
        }
    }
    if lines.is_empty() {
        lines.push(LIST_STAYS.to_owned());
    }
    lines
}

/// Where a topic's settings hold, or the installation's.
async fn limited_place(state: &AppState, topic: Option<Uuid>) -> String {
    match topic {
        Some(id) => topic_name(state, id)
            .await
            .map_or_else(|| "a topic".to_owned(), |name| format!("the topic {name}")),
        None => "everything in Swage".to_owned(),
    }
}

fn limits_changed(place: &str, lines: &[String]) -> String {
    format!(
        "change what limits agents in {place}\n\n{}",
        lines.join("\n")
    )
}

/// What the security setting `key` does once it is `value`. The list of what
/// waits for a yes is told by what moves on and off it instead.
fn security_lines(key: &str, value: &Value) -> Vec<String> {
    match key {
        "permission_preset" => {
            let preset = serde_json::from_value::<PermissionPreset>(value.clone())
                .map_or_else(|_| "as they would otherwise be".to_owned(), preset_words);
            vec![format!("- new conversations start with {preset}")]
        }
        "ask_before_changes" if value.is_boolean() => vec![
            if value == true {
                "- new conversations ask you before an agent changes anything"
            } else {
                "- new conversations do not ask you before each change"
            }
            .to_owned(),
        ],
        "local_sockets" if value.as_array().is_some_and(|given| !given.is_empty()) => value
            .as_array()
            .into_iter()
            .flatten()
            .map(socket_words)
            .collect(),
        _ => vec![setting_lines(
            &settings_labels::SECURITY_SETTINGS,
            &serde_json::json!({ key: value }),
        )],
    }
}

/// What a command is let do by `socket` on the list of those it may reach.
fn socket_words(socket: &Value) -> String {
    let path = socket.as_str().unwrap_or_default();
    // Whoever may talk to a container engine can have it do anything here.
    let engine = ["docker", "podman"].iter().any(|name| path.contains(name));
    format!(
        "- commands may use the service at {} on this computer{}",
        home_as_tilde(path),
        if engine {
            ", which gives them administrator rights"
        } else {
            ""
        }
    )
}

/// What saving `list` for the topic, or for everything, moves on and off the
/// list of what waits for the person's yes.
async fn list_words(
    state: &AppState,
    topic: Option<Uuid>,
    list: &Value,
    baseline: &Value,
) -> Vec<String> {
    let scope = topic.map_or(SettingsScope::Install, |topic_id| SettingsScope::Topic {
        topic_id,
    });
    let read = async |scope| {
        crate::security_settings::read_security_settings(state, scope)
            .await
            .map(|settings| settings.effective.waits_for_yes)
            .unwrap_or_default()
    };
    // The call edits what the agent read. Do not describe an entry added
    // since as a removal the person is being asked to approve.
    let before = match serde_json::from_value::<Vec<WaitsForYes>>(baseline.clone()) {
        Ok(original) => original,
        Err(_) => read(scope).await,
    };
    let after = match serde_json::from_value::<Option<Vec<WaitsForYes>>>(list.clone()) {
        Ok(Some(list)) => list,
        // Cleared, so what is beneath decides.
        Ok(None) if topic.is_some() => read(SettingsScope::Install).await,
        Ok(None) => WaitsForYes::shipped(),
        // The save will refuse it; the question shows it as it came.
        Err(_) => {
            return vec![setting_lines(
                &settings_labels::SECURITY_SETTINGS,
                &serde_json::json!({ "waits_for_yes": list }),
            )];
        }
    };
    list_changes(&before, &after)
}

const LIST_STAYS: &str = "- what waits for your yes stays as it is";

fn entry_words(entry: &WaitsForYes) -> String {
    match entry {
        WaitsForYes::PrivatePlaces => {
            "open private keys, stored logins or Swage’s own data".to_owned()
        }
        WaitsForYes::Resource(resource) => resource_words(resource),
    }
}

fn list_line(asks: bool, entry: &WaitsForYes) -> String {
    let says = if asks { "ask you" } else { "no longer ask you" };
    format!("- agents {says} before they {}", entry_words(entry))
}

fn list_changes(before: &[WaitsForYes], after: &[WaitsForYes]) -> Vec<String> {
    let moved = |asks: bool, has: &[WaitsForYes], lacks: &[WaitsForYes]| {
        has.iter()
            .filter(|entry| !lacks.contains(entry))
            .map(|entry| list_line(asks, entry))
            .collect::<Vec<_>>()
    };
    let mut lines = moved(false, before, after);
    lines.extend(moved(true, after, before));
    if lines.is_empty() {
        lines.push(LIST_STAYS.to_owned());
    }
    lines
}

async fn agent_words(state: &AppState, session_id: Uuid, arguments: &Value) -> Option<String> {
    let action = arguments["action"].as_str()?;
    if let Some(name) = arguments["topic"].as_str() {
        let topic = crate::tool::agent_definition::named_topic(state, name)
            .await
            .ok()?;
        let place = format!(
            "new conversations in the topic {}",
            quoted(topic.display_name())
        );
        return match action {
            "set_default" => {
                let agent = agent_name_in(state, arguments["id"].as_str()?, topic.id).await;
                Some(format!("start {place} with {agent}"))
            }
            "clear_default" => Some(format!(
                "start {place} with the installation’s starting agent"
            )),
            _ => None,
        };
    }
    let place = if arguments["scope"] == "topic" {
        "new conversations in this topic"
    } else {
        "new conversations"
    };
    if action == "clear_default" {
        return Some(format!(
            "start {place} with the agent they would otherwise have"
        ));
    }
    let id = arguments["id"].as_str()?;
    let given = arguments["display_name"].as_str().map(quoted);
    let agent = match &given {
        // An agent that is not there yet has the name it is made with. Every
        // other action takes the one that is there, whatever name comes along.
        Some(name) if action == "create" => agent_label_with_id(name.clone(), id),
        // The definition the call is about, which the topic may have one of
        // its own in front of.
        _ if arguments["scope"] != "topic" => agent_name_in(state, id, Uuid::nil()).await,
        _ => agent_name(state, id, session_id).await,
    };
    let renamed = given.filter(|_| action == "update");
    let scope_line = if arguments["scope"] == "topic" {
        "- Scope: for this topic"
    } else {
        "- Scope: for every topic"
    };
    let existing =
        crate::tool::agent_definition::stored_for_session(state, session_id, arguments).await;
    Some(match action {
        "set_default" => format!("start {place} with {agent}"),
        "update" if arguments.get("tool_permissions").is_some() => {
            let mut text = format!(
                "{}\n\n{}\n{scope_line}",
                match renamed {
                    Some(name) =>
                        format!("call the agent {agent} {name} and change which tools it may use"),
                    None => format!("change which tools {agent} may use"),
                },
                tool_lines(
                    DefinedTools::new(
                        Value::Null,
                        None,
                        Some(arguments["tool_permissions"].clone())
                            .filter(|tools| !tools.is_null()),
                    ),
                    "every tool your settings allow"
                )
            );
            let other = crate::tool::agent_definition::format_agent_changes(
                arguments,
                existing.as_ref(),
                false,
            );
            if !other.is_empty() {
                text.push('\n');
                text.push_str(&other);
            }
            text
        }
        "update" => {
            let mut text = match renamed {
                Some(name) => format!("change the agent {agent}, and call it {name}"),
                None => format!("change the agent {agent}"),
            };
            text.push_str("\n\n");
            text.push_str(scope_line);
            let other = crate::tool::agent_definition::format_agent_changes(
                arguments,
                existing.as_ref(),
                true,
            );
            if !other.is_empty() {
                text.push('\n');
                text.push_str(&other);
            }
            text
        }
        "create" => {
            let act = format!("create the agent {agent}");
            match changed_tools(state, session_id, arguments).await {
                Ok(Some(tools)) => {
                    let mut text = format!(
                        "{act}, which changes the tools its conversations have\n\n{}\n{scope_line}",
                        tool_lines(tools, "every tool your settings allow")
                    );
                    let other = crate::tool::agent_definition::format_agent_changes(
                        arguments,
                        existing.as_ref(),
                        false,
                    );
                    if !other.is_empty() {
                        text.push('\n');
                        text.push_str(&other);
                    }
                    text
                }
                _ => {
                    let mut text = format!("{act}\n\n{scope_line}");
                    let other = crate::tool::agent_definition::format_agent_changes(
                        arguments,
                        existing.as_ref(),
                        true,
                    );
                    if !other.is_empty() {
                        text.push('\n');
                        text.push_str(&other);
                    }
                    text
                }
            }
        }
        action => {
            let act = format!("{} the agent {agent}", spaced(action));
            match changed_tools(state, session_id, arguments).await {
                Ok(Some(tools)) => format!(
                    "{act}, which changes the tools its conversations have\n\n{}\n{scope_line}",
                    tool_lines(tools, "every tool your settings allow")
                ),
                _ => format!("{act}\n\n{scope_line}"),
            }
        }
    })
}

/// A task by its id, which is the only name it has.
async fn task_words(state: &AppState, arguments: &Value) -> Option<String> {
    let id = arguments["id"].as_str()?;
    let task = quoted(id);
    let tools = crate::tool::task_definition::changed_tools(state, arguments)
        .await
        .ok()
        .flatten()?;
    let existing = state.storage.get_task_definition(id).await.ok().flatten();
    let mut text = format!(
        "change the task {task}, which changes the tools whoever does it has\n\n{}",
        tool_lines(tools, "every tool the agent that hands it on has")
    );
    let other =
        crate::tool::task_definition::format_task_changes(arguments, existing.as_ref(), false);
    if !other.is_empty() {
        text.push('\n');
        text.push_str(&other);
    }
    Some(text)
}

/// The tools a definition would allow, or `without`, for one with no list.
fn tool_lines(tools: DefinedTools, without: &str) -> String {
    match tools.after {
        Some(tools) => setting_lines(&settings_labels::FIELD_NAMES, &tools),
        None => format!("- Allow: {without}"),
    }
}

async fn schedule_words(state: &AppState, arguments: &Value) -> Option<String> {
    let action = arguments["action"].as_str()?;
    let person_zone = state.storage.person_time_zone().await.ok().flatten();
    if action == "create" {
        let mut text = format!("make a schedule\n\n{}", arguments["message"].as_str()?);
        describe_schedule_call(&mut text, arguments, None, person_zone.as_deref());
        return Some(text);
    }
    let schedule = state
        .storage
        .get_schedule(id_of(&arguments["schedule_id"])?)
        .await
        .ok()
        .flatten()?;
    let run = match action {
        "stop_script" => match crate::schedule::running_script_run_id(state, schedule.id) {
            Some(run_id) => state.storage.get_schedule_run(run_id).await.ok().flatten(),
            None => None,
        },
        "send_again" => match id_of(&arguments["run_id"]) {
            Some(run_id) => state.storage.get_schedule_run(run_id).await.ok().flatten(),
            None => None,
        },
        _ => None,
    };
    let act = match action {
        "update" => "change",
        "remove" => "delete",
        "run_now" => "run",
        "stop_script" => "stop the running script of",
        "send_again" if run.as_ref().is_some_and(|run| run.sending_notice) => {
            "send the failure notice again for"
        }
        "send_again" => "send the output again for",
        action => action,
    };
    let mut text = if matches!(action, "stop_script" | "send_again") {
        match run.as_ref().and_then(|run| run.instructions.as_deref()) {
            Some(instructions) => format!(
                "{act} the schedule {} ({})",
                quoted(instructions),
                short_uuid(schedule.id)
            ),
            None => match &run {
                Some(run) => format!(
                    "{act} run {} of schedule {}",
                    short_uuid(run.id),
                    short_uuid(schedule.id)
                ),
                None => format!("{act} the schedule ({})", short_uuid(schedule.id)),
            },
        }
    } else {
        format!(
            "{act} the schedule {} ({})",
            quoted(&schedule.message),
            short_uuid(schedule.id)
        )
    };
    if action == "update" {
        if let Some(message) = arguments["message"].as_str()
            && message != schedule.message
        {
            text.push_str("\n\nCurrent instructions:\n\n");
            text.push_str(&schedule.message);
            text.push_str("\n\nNew instructions:\n\n");
            text.push_str(message);
        }
        describe_schedule_call(
            &mut text,
            arguments,
            Some(&schedule),
            person_zone.as_deref(),
        );
    }
    Some(text)
}

/// Append the full untruncated script and check details a `schedule` create
/// or update call resolves to, including inherited script/check on partial
/// edits.
fn describe_schedule_call(
    text: &mut String,
    arguments: &Value,
    existing: Option<&swage_storage::Schedule>,
    person_zone: Option<&str>,
) {
    let removed_script = arguments["remove_script"] == true;
    let resulting_script = if removed_script {
        None
    } else {
        let command = arguments["script"].as_str().or_else(|| {
            existing
                .and_then(|s| s.script.as_ref())
                .map(|s| s.command.as_str())
        });
        command.map(|command| {
            let needs: Vec<String> = arguments
                .get("script_needs")
                .and_then(|v| serde_json::from_value::<Vec<String>>(v.clone()).ok())
                .or_else(|| {
                    existing
                        .and_then(|s| s.script.as_ref())
                        .map(|s| s.needs.clone())
                })
                .unwrap_or_default();
            let timeout_secs = match arguments.get("script_timeout_secs") {
                Some(Value::Null) => None,
                Some(v) => v.as_u64(),
                None => existing
                    .and_then(|s| s.script.as_ref())
                    .and_then(|s| s.timeout_secs),
            };
            let then = match arguments["script_then"].as_str() {
                Some("deliver_output") => {
                    swage_protocol::client::schedule::ScriptFollowUp::DeliverOutput
                }
                Some("wake_agent") => swage_protocol::client::schedule::ScriptFollowUp::WakeAgent,
                _ => existing
                    .and_then(|s| s.script.as_ref())
                    .map(|s| s.then)
                    .unwrap_or(swage_protocol::client::schedule::ScriptFollowUp::WakeAgent),
            };
            swage_protocol::client::schedule::ScheduleScript {
                command: command.to_owned(),
                then,
                timeout_secs,
                needs,
            }
        })
    };
    let cleared_gate = arguments["gate_action"].as_str() == Some("clear");
    let resulting_gate = if cleared_gate {
        None
    } else if arguments["gate_action"].as_str() == Some("set")
        || (existing.is_none() && arguments["gate_model"].as_str().is_some())
    {
        arguments["gate_model"]
            .as_str()
            .filter(|m| !m.trim().is_empty())
            .map(|model| GateConfig {
                model: model.to_owned(),
                criteria: arguments["gate_criteria"]
                    .as_str()
                    .filter(|c| !c.trim().is_empty())
                    .map(str::to_owned),
                observations: arguments["gate_observe_files"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(|path| GateObservation::File {
                        path: path.trim().to_owned(),
                    })
                    .collect(),
            })
    } else {
        existing.and_then(|s| s.gate.clone())
    };
    crate::tool::schedule::append_call_timing(text, arguments, existing, person_zone);
    crate::tool::schedule::append_resolved_work(
        text,
        resulting_script.as_ref(),
        removed_script,
        resulting_gate.as_ref(),
        cleared_gate,
    );
    crate::tool::schedule::append_call_delivery_routing(text, arguments, existing);
}

/// `act`, then the things the call's ids and names point at.
async fn with_names(state: &AppState, act: String, arguments: &Value) -> String {
    let mut names = Vec::new();
    for part in [arguments, &arguments["path"], &arguments["body"]] {
        for (key, value) in part.as_object().into_iter().flatten() {
            let name = match id_of(value) {
                Some(id) => name_of(state, id).await,
                None if ["name", "display_name", "title"].contains(&key.as_str()) => {
                    value.as_str().map(quoted)
                }
                None => None,
            };
            if let Some(name) = name
                && !names.contains(&name)
            {
                names.push(name);
            }
        }
    }
    if names.is_empty() {
        act
    } else {
        format!("{act}: {}", names.join(", "))
    }
}

/// What the person calls the thing `id` is, whichever kind it is.
async fn name_of(state: &AppState, id: Uuid) -> Option<String> {
    let short = short_uuid(id);
    if let Some(name) = topic_name(state, id).await {
        return Some(format!("the topic {name} ({short})"));
    }
    if let Some(name) = conversation_name(state, id).await {
        return Some(format!("the conversation {name} ({short})"));
    }
    if let Ok(Some(secret)) = state.storage.get_secret(id).await {
        return Some(format!("the secret {}", quoted(&secret.name)));
    }
    if let Ok(Some(schedule)) = state.storage.get_schedule(id).await {
        return Some(format!(
            "the schedule {} ({short})",
            quoted(&schedule.message)
        ));
    }
    if let Some(path) = attached_folder(state, id).await {
        return Some(format!("the folder {path}"));
    }
    if let Ok(Some(page)) = state.storage.get_page(id).await {
        return Some(format!("{} ({short})", quoted(&page.title)));
    }
    None
}

/// Where the folder attached as `id` is.
async fn attached_folder(state: &AppState, id: Uuid) -> Option<String> {
    let attached = state.storage.get_workspace_attachment(id).await;
    Some(home_as_tilde(&attached.ok().flatten()?.path))
}

async fn topic_name(state: &AppState, id: Uuid) -> Option<String> {
    let topic = state.topic_store.get(id).await.ok().flatten()?;
    Some(quoted(topic.display_name()))
}

/// A conversation by the words it opened with, which is how the sidebar
/// shows one.
pub(crate) async fn conversation_name(state: &AppState, id: Uuid) -> Option<String> {
    let thread =
        crate::thread_selection::resolve_thread_for_session(state.storage.as_ref(), id, None)
            .await
            .ok()?;
    let messages = state
        .storage
        .list_messages_by_thread(thread.id)
        .await
        .ok()?;
    let first = messages
        .iter()
        .find(|message| message.role == swage_core::Role::User)?;
    Some(quoted(&first.content))
}

/// The agent as the person knows it.
pub(crate) async fn agent_name(state: &AppState, agent_id: &str, session_id: Uuid) -> String {
    let topic_id = match state.storage.get_session(session_id).await {
        Ok(Some(session)) => {
            if let swage_storage::SessionOrigin::WorkflowWorker { run_id } = session.origin {
                let name = crate::workflow::session_agent_display_name(
                    state.storage.as_ref(),
                    agent_id,
                    session.topic_id,
                )
                .await
                .unwrap_or_else(|_| "Workflow worker".into());
                if let Ok(Some(run)) = state.storage.get_workflow_run(run_id).await {
                    return format!(
                        "{name} on {} ({})",
                        crate::workflow::RunName::of(state, &run),
                        short_uuid(run_id)
                    );
                }
                return name;
            }
            session.topic_id
        }
        _ => Uuid::nil(),
    };
    agent_name_in(state, agent_id, topic_id).await
}

/// The agent's name as conversations of the topic see it, or of no topic
/// where `topic_id` is nil.
pub(crate) async fn agent_name_in(state: &AppState, agent_id: &str, topic_id: Uuid) -> String {
    crate::service::effective_agent_definitions(state.storage.as_ref(), topic_id)
        .await
        .ok()
        .into_iter()
        .flatten()
        .find(|known| known.definition.id == agent_id && !known.is_builtin)
        .map_or_else(
            || {
                if agent_id == crate::service::BUILTIN_ASSISTANT_ID {
                    "the assistant".to_owned()
                } else {
                    format!("the agent {agent_id}")
                }
            },
            |known| agent_label_with_id(known.definition.display_name, agent_id),
        )
}

fn agent_label_with_id(label: String, agent_id: &str) -> String {
    if agent_id == crate::service::BUILTIN_ASSISTANT_ID
        || label == agent_id
        || label == format!("“{agent_id}”")
        || label == format!("the agent {agent_id}")
        || label.ends_with(&format!("({agent_id})"))
    {
        label
    } else {
        format!("{label} ({agent_id})")
    }
}

fn short_uuid(id: Uuid) -> String {
    id.simple().to_string()[..8].to_owned()
}

/// Each setting in `change` on a line of its own, named as `labels` names
/// it, with the value it takes.
fn setting_lines(labels: &SettingLabels, change: &Value) -> String {
    fn collect(labels: &SettingLabels, at: &mut Vec<String>, value: &Value, out: &mut Vec<String>) {
        let takes = match value {
            Value::Object(fields) if !fields.is_empty() => {
                for (name, value) in fields {
                    at.push(name.clone());
                    collect(labels, at, value, out);
                    at.pop();
                }
                return;
            }
            Value::Null => "as it would otherwise be".to_owned(),
            Value::Bool(on) => if *on { "on" } else { "off" }.to_owned(),
            Value::Array(items) if items.is_empty() => "none".to_owned(),
            Value::Array(items) => items
                .iter()
                .map(|item| {
                    item.as_str()
                        .map_or_else(|| item.to_string(), str::to_owned)
                })
                .collect::<Vec<_>>()
                .join(", "),
            Value::String(text) => text.clone(),
            other => other.to_string(),
        };
        out.push(format!("- {}: {takes}", labels.label(at)));
    }
    let mut out = Vec::new();
    collect(labels, &mut Vec::new(), change, &mut out);
    out.join("\n")
}

fn id_of(value: &Value) -> Option<Uuid> {
    value.as_str()?.trim().parse().ok()
}

fn spaced(name: &str) -> String {
    name.replace(['_', '-'], " ")
}

/// `text` in quotation marks, on one line and cut where it is long.
fn quoted(text: &str) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= QUOTED {
        return format!("“{line}”");
    }
    let cut: String = line.chars().take(QUOTED).collect();
    format!("“{}…”", cut.trim_end())
}

/// `path` as a person writes it, with `~` for their own folder.
fn home_as_tilde(path: &str) -> String {
    std::env::var_os("HOME")
        .and_then(|home| {
            let rest = Path::new(path).strip_prefix(&home).ok()?;
            Some(if rest.as_os_str().is_empty() {
                "your home folder".to_owned()
            } else {
                format!("~/{}", rest.display())
            })
        })
        .unwrap_or_else(|| path.to_owned())
}

#[cfg(test)]
mod tests;
