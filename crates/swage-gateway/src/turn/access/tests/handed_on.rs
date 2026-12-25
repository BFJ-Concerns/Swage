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

/// A site the conversation decided for its own work is decided again for work
/// handed to it.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_left_open_keeps_no_site_for_work_handed_on() {
    use crate::browser::tests::sites::{hop, policy};
    use swage_tool::session_policy::TurnAttendance;

    let free = PermissionPreset::Unrestricted;
    let policy = policy(free, TurnAttendance::Attended);
    for (limits, asked) in [(Limits::NONE, 0), (sent_by(free, &[]), 1)] {
        let Some(mut turn) = turn(free, None).await else {
            return;
        };
        let browser = turn.state.browser_runtime.host().await.unwrap();
        let page = turn.ctx.session_id().to_owned();
        assert_eq!(hop(&browser, &page, policy, Ok(())).await, (true, 1));
        turn.handed_on = limits.hold(&mut turn.config);
        let turn = turn.next().await;
        assert_eq!(hop(&browser, &page, policy, Ok(())).await, (true, asked));
        turn.end().await;
    }
}
