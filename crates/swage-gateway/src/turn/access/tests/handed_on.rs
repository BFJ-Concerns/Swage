//! What a conversation was given is for the person's own work in it. A turn
//! doing work another agent handed on has each thing that agent lacked as the
//! agent would have had to have it: taken, asked for, or refused where nobody
//! attends.

use super::*;

const ONCE: fn() -> Result<AnswerScope, QuestionError> = || Ok(AnswerScope::Once);

/// The limits of an agent that runs as `preset` says and was given `held`.
fn sent_by(preset: PermissionPreset, held: &[&str]) -> Limits {
    Limits::of(RunAccess {
        preset,
        held: held.iter().map(|name| name.parse().unwrap()).collect(),
        ..RunAccess::default()
    })
}

/// What the call was refused for lacking.
fn lacks(answer: Result<Value, ToolError>) -> Value {
    Turn::refusal(answer.unwrap_err())["lacks"].take()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shared_shell_keeps_the_installations_denial_through_handover() {
    let strict = PermissionPreset::Workspace;
    let Some(mut sender) = turn_with(strict, None, None, |config| {
        config.runtime.tools.permissions.deny = vec!["file_read".into()];
    })
    .await
    else {
        return;
    };
    let scope = swage_core::ScopeLocation::topic("edits");
    let folder = scope.data_dir(&sender.state.config_root);
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("config.toml"),
        r#"[tools]
allow = ["file_edit"]
deny = []
"#,
    )
    .unwrap();
    let scoped = crate::turn::load_session_config(&sender.state, &scope, "gateway").unwrap();
    sender.config = crate::turn::apply_workflow_call_tools(
        scoped,
        Some(&["file_write".into()]),
        &sender.state.tool_names(),
    );
    let sender = sender.next().await;
    let record = crate::turn::ToolRuleSources::new(&sender.config, &sender.state.active_config())
        .record(&sender.dispatcher);
    assert_eq!(record.allow, ["shell_list_only"]);
    assert!(record.deny.iter().any(|name| name == "shell_read_only"));
    let limits = sender.reach.as_ref().unwrap().access().hand_on().await;
    let saved = Limits::from_stored(limits.stored().as_ref()).unwrap();
    let helper = turn_under(saved, strict, None, None, |config| {
        config.runtime.tools.permissions.allow = vec!["*".into(), "file_search".into()];
    })
    .await
    .unwrap();
    for turn in [sender, helper] {
        // The integration journey runs ls in the gateway binary. Here
        // check what the sender and the restored account each permit.
        let account = turn.reach.as_ref().unwrap().access().now().await;
        assert_eq!(
            account.standing(&tool_named("shell_list_only")),
            Standing::Has
        );
        let read = turn
            .call("shell_read_only", json!({"command":"rg inside note"}))
            .await;
        assert_eq!(lacks(read)[0]["standing"], "cannot_have");
        turn.end().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn both_shell_questions_keep_the_helpers_wait_and_expiry() {
    use swage_config::model::{RequireApprovalEntry, RequireApprovalOptions};
    use swage_core::ApprovalTimeoutPolicy;

    let strict = PermissionPreset::Workspace;
    let Some(sender) = turn_with(strict, None, None, |config| {
        config.runtime.tools.permissions.require_approval =
            vec![RequireApprovalEntry::Simple("file_list".into())];
    })
    .await
    else {
        return;
    };
    let limits = sender.reach.as_ref().unwrap().access().hand_on().await;
    sender.end().await;
    let helper = turn_under(limits, strict, Some(ONCE), None, |config| {
        let rules = &mut config.runtime.tools.permissions;
        rules.allow = vec!["file_write".into()];
        rules
            .bundles
            .insert("listing".into(), vec!["file_list".into()]);
        rules.require_approval = vec![RequireApprovalEntry::WithOptions(RequireApprovalOptions {
            tool: "listing".into(),
            timeout: Some(43),
            timeout_policy: Some(ApprovalTimeoutPolicy::Interrupt),
        })];
    })
    .await
    .unwrap();
    for (tool, command) in [
        ("shell_list_only", "ls"),
        ("shell_read_only", "rg inside note"),
    ] {
        let error = helper
            .call(tool, json!({"command":command}))
            .await
            .unwrap_err();
        let ToolError::RequiresApproval { call } = error else {
            panic!("{tool}: {error:?}")
        };
        assert_eq!(call.timeout_secs, Some(43), "{tool}");
        assert_eq!(
            call.timeout_policy,
            Some(ApprovalTimeoutPolicy::Interrupt),
            "{tool}"
        );
    }
    helper.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_only_the_conversation_was_given_is_had_as_the_sender_would_have_it() {
    let given = |config: &mut swage_config::ResolvedConfig| {
        config.runtime.tools.permissions.allow = vec!["file_write".into()];
    };
    let free = PermissionPreset::Unrestricted;
    let strict = PermissionPreset::Workspace;
    let write = |turn: &Turn| json!({ "path": turn.own.join("a"), "content": "a" });

    let sender = sent_by(strict, &[]);
    let Some(alone) = turn_under(sender.clone(), free, None, None, given).await else {
        return;
    };
    let refused = alone.call("file_write", write(&alone)).await;
    assert!(!alone.own.join("a").exists());
    assert_eq!(
        lacks(refused),
        json!([{
            "name": "tool:file_write", "standing": "must_ask", "because": "nobody_to_ask",
        }])
    );
    alone.end().await;

    let attended = turn_under(sender, free, Some(ONCE), None, given)
        .await
        .unwrap();
    for _ in 0..2 {
        attended.call("file_write", write(&attended)).await.unwrap();
    }
    let asked = attended
        .ctx
        .person
        .as_ref()
        .unwrap()
        .asked
        .lock()
        .unwrap()
        .len();
    assert_eq!(asked, 1);
    assert_eq!(
        attended.decisions().await,
        decided(&[("tool:file_write", "asked"), ("tool:file_write", "allowed")])
    );
    attended.end().await;

    let sender = sent_by(PermissionPreset::TakesWhatItNeeds, &[]);
    let taken = turn_under(sender, free, None, None, given).await.unwrap();
    taken.call("file_write", write(&taken)).await.unwrap();
    assert_eq!(taken.decisions().await, decided(&[]));
    taken.end().await;

    let sender = sent_by(strict, &["tool:file_write"]);
    let had = turn_under(sender, free, None, None, given).await.unwrap();
    had.call("file_write", write(&had)).await.unwrap();
    assert_eq!(had.decisions().await, decided(&[]));
    had.end().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_only_the_conversation_was_given_is_read_as_the_sender_would_read_it() {
    let read = |turn: &Turn| json!({ "path": turn.notes.join("a") });
    for (sender, person, name) in [
        (None, None, None),
        (
            Some(PermissionPreset::Workspace),
            None,
            Some("nobody_to_ask"),
        ),
        (Some(PermissionPreset::Workspace), Some(ONCE), None),
        (Some(PermissionPreset::TakesWhatItNeeds), None, None),
    ] {
        let limits = sender.map_or(Limits::NONE, |preset| sent_by(preset, &["tool:file_read"]));
        let Some(turn) =
            turn_under(limits, PermissionPreset::Workspace, person, None, |_| {}).await
        else {
            return;
        };
        std::fs::write(turn.notes.join("a"), "a letter").unwrap();
        let notes = Resource::folder(turn.notes.display().to_string(), LocationAccess::Write);
        let turn = turn.next_remembering(&notes).await;
        let answer = turn.call("file_read", read(&turn)).await;
        match name {
            Some(because) => assert_eq!(lacks(answer)[0]["because"], because),
            None => assert!(answer.unwrap().to_string().contains("a letter")),
        }
        let asked = turn
            .ctx
            .person
            .as_ref()
            .map(|person| person.asked.lock().unwrap().len());
        assert_eq!(asked, person.map(|_| 1));
        turn.end().await;
    }
}

/// A site one turn was allowed is decided again for the next, whether that is
/// the conversation's own or work handed to it.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_left_open_keeps_no_site_for_the_next_turn() {
    use crate::browser::tests::sites::{hop, policy};
    use swage_tool::session_policy::TurnAttendance;

    let free = PermissionPreset::Unrestricted;
    let policy = policy(free, TurnAttendance::Attended);
    for limits in [Limits::NONE, sent_by(free, &[])] {
        let Some(mut turn) = turn(free, None).await else {
            return;
        };
        let browser = turn.state.browser_runtime.host().await.unwrap();
        let page = turn.ctx.session_id().to_owned();
        assert_eq!(hop(&browser, &page, policy, Ok(())).await, (true, 1));
        turn.handed_on = limits.hold(&mut turn.config);
        let turn = turn.next().await;
        assert_eq!(hop(&browser, &page, policy, Ok(())).await, (true, 1));
        turn.end().await;
    }
}

/// A tool that does nothing but have a name.
pub(super) struct Named(pub(super) &'static str);

#[async_trait::async_trait]
impl Tool for Named {
    fn name(&self) -> &str {
        self.0
    }
    fn description(&self) -> &str {
        "Does nothing."
    }
    fn parameters(&self) -> Value {
        json!({ "type": "object" })
    }
    fn requires_device_execution(&self) -> bool {
        true
    }
    fn effect(&self, _params: &Value) -> swage_tool::session_policy::CallEffect {
        swage_tool::session_policy::CallEffect::Observe
    }
    async fn execute(&self, _params: Value, _ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        Ok(Value::Null)
    }
}

/// The review of a call stands in for asking about its tool only where the
/// agent that handed on the work was given the tool. One it lacked waits for
/// the person or is refused, whoever listed it to be asked about.
#[tokio::test(flavor = "multi_thread")]
async fn a_listed_tool_the_sender_lacked_is_never_had_with_nobody_asked() {
    #[derive(Debug, PartialEq)]
    enum Came {
        Ran,
        RanOnceAsked,
        ToItsReview,
        ToNothing,
        RefusedOutright,
    }
    use Came::{Ran, RanOnceAsked, RefusedOutright, ToItsReview, ToNothing};

    let strict = PermissionPreset::Workspace;
    let set = |tool: &'static str, given: bool, listed: bool| {
        move |config: &mut swage_config::ResolvedConfig| {
            let permissions = &mut config.runtime.tools.permissions;
            permissions.allow = given.then(|| tool.to_owned()).into_iter().collect();
            permissions.require_approval = listed
                .then(|| serde_json::from_value(json!(tool)).unwrap())
                .into_iter()
                .collect();
        }
    };
    let mut wrong = Vec::new();
    for tool in ["mail", "settings"] {
        for (given, sender_lists, receiver_lists, alone, attended) in [
            (false, false, false, ToNothing, RanOnceAsked),
            (false, true, false, ToNothing, ToItsReview),
            (false, false, true, ToNothing, ToItsReview),
            (false, true, true, ToNothing, ToItsReview),
            (true, false, false, Ran, Ran),
            (true, true, false, ToItsReview, ToItsReview),
            (true, false, true, ToItsReview, ToItsReview),
        ] {
            let sender = set(tool, given, sender_lists);
            let sender = Box::pin(turn_with(strict, None, None, sender)).await;
            let Some(sender) = sender else {
                return;
            };
            let limits = sender.reach.as_ref().unwrap().access().hand_on().await;
            sender.end().await;
            for (person, expected) in [(None, alone), (Some(ONCE), attended)] {
                let receiver = set(tool, true, receiver_lists);
                let turn = turn_under(limits.clone(), strict, person, None, receiver)
                    .await
                    .unwrap();
                let answer = turn.call(tool, json!({})).await;
                let asked = (turn.ctx.person.as_ref())
                    .is_some_and(|person| !person.asked.lock().unwrap().is_empty());
                let came = match answer {
                    Ok(_) if asked => RanOnceAsked,
                    Ok(_) => Ran,
                    Err(ToolError::RequiresApproval { .. }) => ToItsReview,
                    refused => match lacks(refused)[0]["because"].as_str() {
                        Some("nobody_to_ask") => ToNothing,
                        None => RefusedOutright,
                        because => panic!("refused for {because:?}"),
                    },
                };
                if came != expected {
                    let person = if person.is_some() {
                        "attended"
                    } else {
                        "alone"
                    };
                    wrong.push(format!(
                        "{tool}, given {given}, listed by the sender {sender_lists} and the \
                         receiver {receiver_lists}, {person}: {came:?}, not {expected:?}"
                    ));
                }
                turn.end().await;
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
}

/// Which logins the person lets an agent use is theirs to say at any time, so
/// a sender is held to it as it stands when the work runs.
#[tokio::test(flavor = "multi_thread")]
async fn a_login_kept_from_the_sender_is_kept_from_the_work_it_handed_on() {
    let _env = crate::secret::tests::with_secret_env().await;
    let sender = |preset| {
        Limits::of(RunAccess {
            preset,
            agents: vec!["diary".into()],
            held: vec![Resource::here(ResourceItem::Tool {
                name: "shell".into(),
            })],
            ..RunAccess::default()
        })
    };
    let free = PermissionPreset::Unrestricted;
    for (preset, given) in [
        (PermissionPreset::TakesWhatItNeeds, true),
        (PermissionPreset::Workspace, false),
    ] {
        let Some(turn) = turn_under(sender(preset), free, None, None, |_| {}).await else {
            return;
        };
        turn.store_login("bank", "the-bank-password", Some(&["gateway"]), false)
            .await;
        turn.store_login("mail", "a-stored-password", None, false)
            .await;
        turn.store_login("post", "the-post-password", None, true)
            .await;
        for (name, may) in [("bank", false), ("mail", given), ("post", false)] {
            let result = turn
                .shell(&format!("{ASK_FOR_LOGIN} {name} value > /dev/null"), &[])
                .await
                .unwrap();
            assert_eq!(result["success"], may, "{preset:?}, {name}: {result}");
        }
        turn.end().await;
    }
}

/// What a sender had of a login goes with its work, until the person marks
/// the login as one to be asked about first.
#[tokio::test(flavor = "multi_thread")]
async fn a_mark_ends_what_the_sender_had_of_a_login() {
    let _env = crate::secret::tests::with_secret_env().await;
    let strict = PermissionPreset::Workspace;
    let Some(mut turn) = turn(PermissionPreset::Unrestricted, None).await else {
        return;
    };
    let mail = turn
        .store_login(
            "mail",
            "a-stored-password",
            Some(&["agent", "gateway"]),
            false,
        )
        .await;
    let session = turn.ctx.session_id().parse().unwrap();
    let sender = TurnAccess::for_tests(&turn.state, session, strict);
    let kept = sender.hand_on().await.stored();
    turn.handed_on = Limits::from_stored(kept.as_ref())
        .unwrap()
        .hold(&mut turn.config);
    let turn = turn.next().await;
    let fetch = format!("{ASK_FOR_LOGIN} mail value > /dev/null");
    let had = turn.shell(&fetch, &[]).await.unwrap();
    assert_eq!(had["success"], true, "{had}");

    turn.person_changes(mail, |login| login.waits_for_yes = true)
        .await;
    // What it is refused for has to be seen.
    let printed = format!("{ASK_FOR_LOGIN} mail value");
    let withheld = turn.shell(&printed, &[]).await.unwrap();
    assert_eq!(
        withheld[REFUSED]["lacks"],
        json!([{ "name": "login:mail", "standing": "must_ask" }]),
        "{withheld}"
    );
    turn.end().await;
}
