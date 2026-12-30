use serde_json::json;
use swage_storage::store::{AgentDefinitionStore, SessionStore, TaskDefinitionStore, TopicStore};
use swage_storage::{NewTopic, fixtures};

use super::*;
use crate::question::fixture::{Fixture, started};

fn tool(name: &str) -> QuestionSubject {
    QuestionSubject::ToolCall {
        tool: name.into(),
        action: None,
    }
}

async fn asked(gateway: &Fixture, subject: QuestionSubject, call: (&str, Value)) -> String {
    in_words(
        &gateway.state,
        gateway.session_id,
        &gateway.agent_id,
        &subject,
        Some(&(call.0.to_owned(), call.1)),
        "Approval required to execute tool".to_owned(),
    )
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn a_question_names_what_it_is_about_as_the_person_knows_it() {
    let gateway = started().await;
    let topic = TopicStore::create(
        gateway.storage.as_ref(),
        NewTopic {
            name: "Garden notes".into(),
            slug: "garden".into(),
        },
    )
    .await
    .unwrap();
    let question = asked(
        &gateway,
        QuestionSubject::ToolCall {
            tool: "topic".into(),
            action: Some("set_default_agent".into()),
        },
        (
            "agent_definition",
            json!({"action":"clear_default","topic":topic.id}),
        ),
    )
    .await;
    assert!(question.contains("Garden notes"), "{question}");
    let attach = json!({
        "operation": "attach_topic_workspace",
        "path": {"id": topic.id},
        "body": {"path": "/srv/plants", "permissions": ["read", "write"]},
    });
    let question = asked(&gateway, tool("topic"), ("topic", attach)).await;
    for part in ["“Garden notes”", "/srv/plants", "read and change"] {
        assert!(question.contains(part), "{question}");
    }
    assert!(!question.contains(&topic.id.to_string()), "{question}");

    // Told nothing of what it is for, the route gives the folder for changing,
    // and attaching a folder also trusts its instructions.
    for (permissions, words) in [
        (None, "to read and change and follow its instructions?"),
        (
            Some(json!(["read"])),
            "to read and follow its instructions?",
        ),
        (Some(json!([])), "to read and follow its instructions?"),
    ] {
        let mut attach = json!({
            "operation": "attach_topic_workspace",
            "path": {"id": topic.id},
            "body": {"path": "/srv/plants"},
        });
        if let Some(permissions) = permissions {
            attach["body"]["permissions"] = permissions;
        }
        let question = asked(&gateway, tool("topic"), ("topic", attach)).await;
        assert!(question.contains(words), "{question}");
    }

    let edits = |files: &[&str]| {
        let changes: Vec<_> = files.iter().map(|path| json!({"path": path})).collect();
        json!({ "changes": changes })
    };
    let one = edits(&["/srv/a.txt", "/srv/a.txt"]);
    let question = asked(&gateway, tool("file_edit"), ("file_edit", one)).await;
    assert!(
        question.contains("change the file /srv/a.txt?"),
        "{question}"
    );
    let two = edits(&["/srv/a.txt", "/srv/b.txt"]);
    let question = asked(&gateway, tool("file_edit"), ("file_edit", two)).await;
    for file in ["- /srv/a.txt", "- /srv/b.txt"] {
        assert!(question.contains(file), "{question}");
    }

    let folder = tempfile::tempdir().unwrap();
    let attached = crate::service::WorkspaceAttachmentService::from_state(gateway.state.clone())
        .attach_workspace(
            topic.id,
            serde_json::from_value(json!({"path": folder.path()})).unwrap(),
        )
        .await
        .unwrap();
    let there = &home_as_tilde(&attached.path);
    let path = json!({"topic_id": topic.id, "workspace_id": attached.id});
    for (operation, body, new) in [
        (
            "update_topic_workspace_trust",
            json!({"is_trusted": true}),
            "read and change",
        ),
        (
            "update_topic_workspace_trust",
            json!({"is_trusted": false}),
            "taking away access",
        ),
        (
            "relink_topic_workspace",
            json!({"path": "/srv/beds"}),
            "/srv/beds",
        ),
        ("detach_topic_workspace", json!({}), "“Garden notes”"),
    ] {
        let call = json!({"operation": operation, "path": path, "body": body});
        let question = asked(&gateway, tool("topic"), ("topic", call)).await;
        for part in ["“Garden notes”", there, new] {
            assert!(question.contains(part), "{question}");
        }
    }

    // A tool with no words of its own still names what its ids point at.
    let unknown = json!({"action": "tidy_up", "topic_id": topic.id});
    let question = asked(&gateway, tool("broom"), ("broom", unknown)).await;
    assert!(question.contains("tidy up"), "{question}");
    assert!(question.contains("“Garden notes”"), "{question}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_is_named_as_the_definition_the_call_is_about_names_it() {
    let gateway = started().await;
    let session = gateway.storage.get_session(gateway.session_id).await;
    let topic_id = session.unwrap().unwrap().topic_id;
    let heron = |topic_id, name: &str, tools: &str| swage_storage::NewAgentDefinition {
        id: "heron".into(),
        topic_id,
        display_name: name.into(),
        description: "Watches the pond".into(),
        instructions: "Watch the pond.".into(),
        model_id: None,
        tool_permissions: Some(json!({ "allow": [tools] })),
        skills: Vec::new(),
        output_schema: None,
        output_max_retries: None,
        light_work: false,
    };
    for definition in [
        heron(None, "Heron", "web_search"),
        heron(Some(topic_id), "Topic heron", "file_read"),
    ] {
        gateway
            .storage
            .upsert_agent_definition(definition)
            .await
            .unwrap();
    }
    let limits = QuestionSubject::for_resource(&Resource::the_limits());
    for (scope, name) in [("global", "agent Heron"), ("topic", "agent Topic heron")] {
        let delete = json!({"action": "delete", "id": "heron", "scope": scope});
        let question = asked(&gateway, limits.clone(), ("agent_definition", delete)).await;
        assert!(question.contains(name), "{question}");
        assert!(question.contains("changes the tools"), "{question}");

        // A name that comes along renames an agent only as it is updated.
        for (action, tools, renames) in [
            ("update", Some(json!({"allow": ["shell"]})), true),
            ("update", None, true),
            ("delete", None, false),
            ("set_default", None, false),
        ] {
            let mut call = json!({
                "action": action, "id": "heron", "scope": scope, "display_name": "Egret",
            });
            if let Some(tools) = tools {
                call["tool_permissions"] = tools;
            }
            let question = asked(
                &gateway,
                tool("agent_definition"),
                ("agent_definition", call),
            )
            .await;
            let name = name.trim_start_matches("agent ");
            assert!(question.contains(name), "{question}");
            assert_eq!(question.contains("Egret"), renames, "{question}");
        }
    }

    for (topic, named, other) in [
        (Value::Null, "with Heron", "Topic heron"),
        (json!(topic_id), "with Topic heron", "with Heron"),
    ] {
        let call = json!({
            "operation": "set_default_agent",
            "body": {"agent_id": "heron", "topic_id": topic},
        });
        let question = asked(&gateway, tool("topic"), ("topic", call)).await;
        assert!(question.contains(named), "{question}");
        assert!(!question.contains(other), "{question}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_task_whose_tools_would_change_is_asked_about_with_the_tools_it_would_have() {
    let gateway = started().await;
    let review = |tools| swage_storage::NewTaskDefinition {
        id: "review".into(),
        instructions: "Review the change.".into(),
        model_id: None,
        tool_permissions: tools,
        output_schema: None,
        output_max_retries: None,
    };
    let narrowed = json!({"allow": ["file_read"], "deny": [], "bundles": {}});
    gateway
        .storage
        .upsert_task_definition(review(Some(narrowed)))
        .await
        .unwrap();
    let limits = QuestionSubject::for_resource(&Resource::the_limits());
    let edit = json!({"action": "upsert", "id": "review", "instructions": "Review it all."});
    let question = asked(&gateway, limits, ("task_definition", edit)).await;
    assert!(question.contains("change the task “review”"), "{question}");
    assert!(question.contains("- Allow: every tool"), "{question}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_conversation_is_named_by_the_words_it_opened_with() {
    let gateway = started().await;
    let general = gateway.storage.general_scope().await.unwrap();
    let service = crate::service::ConversationService::new(
        gateway.state.storage.clone(),
        gateway.state.topic_store.clone(),
    )
    .with_config(
        gateway.state.active_config(),
        gateway.state.config_root.clone(),
    );
    let other = service.create_session_in_topic(general.id).await.unwrap();
    let thread = crate::thread_selection::resolve_thread_for_session(
        gateway.state.storage.as_ref(),
        other.id,
        None,
    )
    .await
    .unwrap();
    gateway
        .state
        .storage
        .append_message(fixtures::append_message(
            thread.id,
            swage_core::Role::User,
            "When do I prune the roses?",
        ))
        .await
        .unwrap();
    let call = |id: Uuid| {
        json!({
            "operation": "switch_permission_preset",
            "path": {"id": id},
            "body": {"preset": "unrestricted"},
        })
    };
    let limits = QuestionSubject::for_resource(&Resource::the_limits());
    let question = asked(&gateway, limits.clone(), ("conversation", call(other.id))).await;
    assert!(
        question.contains("“When do I prune the roses?”"),
        "{question}"
    );
    assert!(question.contains("asks nothing"), "{question}");
    let question = asked(&gateway, limits, ("conversation", call(gateway.session_id))).await;
    assert!(question.contains("this conversation"), "{question}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_to_the_list_says_what_moves_on_and_off_it() {
    let gateway = started().await;
    let limits = QuestionSubject::for_resource(&Resource::the_limits());
    let call = json!({
        "action": "save",
        "scope": "install",
        "list_baseline": {"waits_for_yes": ["administrator", "private"]},
        "waits_for_yes": ["private", "folder:/srv/accounts"],
    });
    let question = asked(&gateway, limits, ("security_settings", call)).await;
    assert!(
        question.contains("agents no longer ask you before they use administrator rights"),
        "{question}"
    );
    assert!(
        question.contains("agents ask you before they read and change /srv/accounts"),
        "{question}"
    );
    assert!(!question.contains("outside Swage"), "{question}");
}

#[tokio::test(flavor = "multi_thread")]
async fn reading_the_security_settings_is_not_asked_about_as_a_change() {
    let gateway = started().await;
    let subject = tool("security_settings");
    let call = json!({ "action": "read", "scope": "install" });
    let question = asked(&gateway, subject, ("security_settings", call)).await;
    assert!(question.contains("read what limits agents"), "{question}");
    assert!(!question.contains("change"), "{question}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_socket_and_a_plugin_around_model_calls_say_what_they_give() {
    let gateway = started().await;
    let limits = QuestionSubject::for_resource(&Resource::the_limits());
    let call = json!({
        "action": "save",
        "scope": "install",
        "local_sockets": ["/run/docker.sock", "/run/postgresql"],
    });
    let question = asked(&gateway, limits.clone(), ("security_settings", call)).await;
    assert!(
        question.contains(
            "the service at /run/docker.sock on this computer, which gives them administrator \
             rights"
        ),
        "{question}"
    );
    assert!(
        question
            .lines()
            .any(|line| line.ends_with("the service at /run/postgresql on this computer")),
        "{question}"
    );
    let call = json!({
        "operation": "save_provider_wrappers",
        "body": {"wrappers": [{"plugin": "redactor", "wrapper": "mask", "revision": 1}]},
    });
    let question = asked(&gateway, limits, ("settings", call)).await;
    assert!(question.contains("“redactor”"), "{question}");
    assert!(question.contains("outside the sandbox"), "{question}");
}

#[test]
fn a_long_name_is_cut_and_a_path_in_the_home_folder_is_short() {
    let long = "word ".repeat(60);
    let shown = quoted(&long);
    assert!(
        shown.ends_with("…”") && shown.chars().count() < QUOTED + 5,
        "{shown}"
    );
    let home = std::env::var("HOME").unwrap();
    assert_eq!(home_as_tilde(&format!("{home}/notes")), "~/notes");
    assert_eq!(home_as_tilde("/srv/notes"), "/srv/notes");
}

/// Taking away every limit is said as what it gives.
#[tokio::test(flavor = "multi_thread")]
async fn clearing_an_agents_limits_says_that_it_gives_every_tool() {
    let gateway = started().await;
    let clear = json!({"action": "update", "id": "assistant", "tool_permissions": null});
    let limits = QuestionSubject::for_resource(&Resource::the_limits());
    let question = asked(&gateway, limits, ("agent_definition", clear)).await;
    assert!(
        question.contains("every tool your settings allow"),
        "{question}"
    );
    assert!(!question.contains("otherwise"), "{question}");
}

/// Whether a provider's program may work on whatever it is set up with
/// decides what its turns are billed to, which the setting's name leaves out.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_to_what_turns_are_billed_to_says_what_that_is() {
    let gateway = started().await;
    for (chosen, billed) in [
        (json!(true), "not to your plan"),
        (json!(null), "billed to your plan"),
    ] {
        let change = json!({
            "operation": "change_settings",
            "body": {"change": {"providers": {"claude": {"program_setup": chosen}}}},
        });
        let question = asked(&gateway, tool("settings"), ("settings", change)).await;
        for part in ["“claude”", billed] {
            assert!(question.contains(part), "{question}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn preset_schedule_and_schedule_run_questions_describe_what_a_yes_opens() {
    let gateway = started().await;
    let limits = QuestionSubject::for_resource(&Resource::the_limits());

    // UnrestrictedButAsks runs commands inside the sandbox, not outside.
    let switch = json!({
        "operation": "switch_permission_preset",
        "path": {"id": gateway.session_id},
        "body": {"preset": "unrestricted_but_asks"},
    });
    let question = asked(&gateway, limits, ("conversation", switch)).await;
    assert!(question.contains("inside the sandbox"), "{question}");
    assert!(!question.contains("outside the sandbox"), "{question}");

    // Creating a schedule with a script shows the script, its needs and follow-up.
    let create = json!({
        "action": "create",
        "message": "Check backups",
        "script": "rsync -a /srv/a /srv/b",
        "script_needs": ["folder:/srv/b"],
        "script_timeout_secs": 30,
        "script_then": "deliver_output",
        "gate_model": "local:first",
    });
    let question = asked(&gateway, tool("schedule"), ("schedule", create)).await;
    for part in [
        "Check backups",
        "rsync -a /srv/a /srv/b",
        "folder:/srv/b",
        "30 seconds",
        "Swage delivers the output directly.",
        "A check decides whether to wake the agent.",
    ] {
        assert!(question.contains(part), "{question}");
    }

    // Updating a schedule shows the new script and a question from a schedule's run names it.
    let made = crate::tool::Tool::execute(
        &crate::tool::schedule::ScheduleTool,
        json!({
            "action": "create",
            "message": "Nightly backup",
            "timing": "every",
            "every": "every 1 days",
            "session": "fresh",
            "agent_id": gateway.agent_id,
        }),
        &gateway.context(),
    )
    .await
    .unwrap();
    let schedule_id: Uuid = serde_json::from_value(made["schedule"]["id"].clone()).unwrap();
    let update = json!({
        "action": "update",
        "schedule_id": schedule_id,
        "script": "tar -cf /srv/out.tar /srv/in",
        "script_needs": ["folder:/srv/out"],
    });
    let question = asked(&gateway, tool("schedule"), ("schedule", update)).await;
    for part in [
        "“Nightly backup”",
        "tar -cf /srv/out.tar /srv/in",
        "folder:/srv/out",
    ] {
        assert!(question.contains(part), "{question}");
    }

    let run_question = in_words_for_place(
        &gateway.state,
        gateway.session_id,
        &gateway.agent_id,
        Some(schedule_id),
        &tool("shell"),
        Some(&("shell".into(), json!({"command": "df -h"}))),
        "Approval required".into(),
    )
    .await;
    assert!(run_question.contains("“Nightly backup”"), "{run_question}");
    assert!(run_question.contains("df -h"), "{run_question}");
}
