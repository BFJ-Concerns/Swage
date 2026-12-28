//! What the person takes back while a turn runs is shut to everything the turn
//! uses from then on, whichever way it comes at it.

use super::*;

const FOR_THE_CONVERSATION: fn() -> Result<AnswerScope, QuestionError> =
    || Ok(AnswerScope::Session);

fn questions(turn: &Turn) -> usize {
    let person = turn.ctx.person.as_ref();
    person.map_or(0, |person| person.asked.lock().unwrap().len())
}

/// A tool the person reviews, and one the run was not given: each goes
/// without a question by their yes for the conversation, and only while it
/// stands.
#[tokio::test(flavor = "multi_thread")]
async fn a_tool_whose_yes_is_forgotten_is_asked_about_again() {
    let reviewed = |config: &mut swage_config::ResolvedConfig| {
        config.runtime.tools.permissions.require_approval =
            vec![swage_config::RequireApprovalEntry::Simple("mail".into())];
    };
    let not_given = |config: &mut swage_config::ResolvedConfig| {
        config.runtime.tools.permissions.allow = vec!["file_read".into()];
    };
    let mail: Resource = "tool:mail".parse().unwrap();
    for (case, adjust) in [
        (
            "reviewed",
            reviewed as fn(&mut swage_config::ResolvedConfig),
        ),
        ("not given", not_given),
    ] {
        let answer = Some(FOR_THE_CONVERSATION);
        let Some(turn) = turn_with(PermissionPreset::Workspace, answer, None, adjust).await else {
            return;
        };
        let turn = turn.next_remembering(&mail).await;
        turn.call("mail", json!({})).await.unwrap();
        assert_eq!(questions(&turn), 0, "{case}");
        for asked in 1..=2 {
            forget_what_is_remembered(&turn.state).await;
            for _ in 0..2 {
                turn.call("mail", json!({})).await.unwrap();
                assert_eq!(questions(&turn), asked, "{case}");
            }
        }
        turn.end().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_folder_whose_yes_is_forgotten_is_shut_to_the_file_tools_too() {
    let Some(turn) = turn(PermissionPreset::Workspace, None).await else {
        return;
    };
    let notes: Resource = turn.notes_name().parse().unwrap();
    let turn = turn.next_remembering(&notes).await;
    let write = |name: &str| json!({ "path": turn.notes.join(name), "content": "written" });
    turn.call("file_write", write("before")).await.unwrap();
    forget_what_is_remembered(&turn.state).await;
    let after = turn.call("file_write", write("after")).await;
    assert!(after.is_err(), "{after:?}");
    assert!(!turn.notes.join("after").exists());
    turn.end().await;
}
