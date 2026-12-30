//! What the person takes back, or has wait for their yes, while a turn runs
//! is shut to everything the turn uses from then on, whichever way it comes
//! at it.

use super::listed::{put_on_the_list, take_off_the_list};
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

/// A remembered yes to `file_read` leaves `shell_read_only` asking with the
/// person's chosen wait and expiry; forgetting a yes to `shell_read_only`
/// mid-turn asks again with that same wait and expiry.
#[tokio::test(flavor = "multi_thread")]
async fn forgetting_a_looking_shell_yes_asks_again_with_the_chosen_wait_and_expiry() {
    use swage_config::model::{RequireApprovalEntry, RequireApprovalOptions};
    use swage_core::ApprovalTimeoutPolicy;

    let review = |config: &mut swage_config::ResolvedConfig| {
        config.runtime.tools.permissions.allow = vec!["file_read".into()];
        config.runtime.tools.permissions.require_approval =
            vec![RequireApprovalEntry::WithOptions(RequireApprovalOptions {
                tool: "file_read".into(),
                timeout: Some(27),
                timeout_policy: Some(ApprovalTimeoutPolicy::Interrupt),
            })];
    };
    let Some(turn) = turn_with(
        PermissionPreset::Workspace,
        Some(FOR_THE_CONVERSATION),
        None,
        review,
    )
    .await
    else {
        return;
    };

    // Remembering file_read alone still makes shell_read_only ask with (27, Interrupt).
    let file_read: Resource = "tool:file_read".parse().unwrap();
    let turn = turn.next_remembering(&file_read).await;
    let first_err = turn
        .call("shell_read_only", json!({ "command": "ls" }))
        .await
        .unwrap_err();
    assert!(
        matches!(
            &first_err,
            ToolError::RequiresApproval { call }
                if call.timeout_secs == Some(27)
                    && call.timeout_policy == Some(ApprovalTimeoutPolicy::Interrupt)
        ),
        "expected RequiresApproval with chosen wait and expiry, got: {first_err:?}"
    );

    // Remembering shell_read_only lets it run without asking, and forgetting it
    // mid-turn asks again with the person's chosen wait and expiry.
    let read_shell: Resource = "tool:shell_read_only".parse().unwrap();
    let turn = turn.next_remembering(&read_shell).await;
    turn.call("shell_read_only", json!({ "command": "ls" }))
        .await
        .unwrap();
    assert_eq!(questions(&turn), 0);

    forget_what_is_remembered(&turn.state).await;
    turn.call("shell_read_only", json!({ "command": "ls" }))
        .await
        .unwrap();
    assert_eq!(questions(&turn), 1);
    {
        let timers = turn.ctx.person.as_ref().unwrap().timers.lock().unwrap();
        assert_eq!(
            timers.as_slice(),
            &[(Some(27), Some(ApprovalTimeoutPolicy::Interrupt))]
        );
    }
    turn.end().await;
}

/// Handed-on work follows the same looking-shell rules: denying `file_read`
/// under `*` refuses `shell_read_only` while keeping `shell_list_only`, and
/// reviewing `file_read` marks `shell_read_only` as waiting for a yes.
#[tokio::test(flavor = "multi_thread")]
async fn handed_on_account_follows_looking_shell_denials_and_reviews() {
    let Some(turn) = turn_with(PermissionPreset::Workspace, None, None, |config| {
        let rules = &mut config.runtime.tools.permissions;
        rules.allow = vec!["*".into()];
        rules.deny = vec!["file_read".into(), "hidden".into()];
        // A bundle member stays literal when the run hands its access on.
        rules
            .bundles
            .insert("hidden".into(), vec!["shell_*".into()]);
    })
    .await
    else {
        return;
    };
    let account = turn.reach.as_ref().unwrap().access().now().await;
    assert_eq!(
        account.standing(&tool_named("shell_read_only")),
        Standing::CannotHave
    );
    assert_eq!(
        account.standing(&tool_named("shell_list_only")),
        Standing::Has
    );
    turn.end().await;

    let Some(turn) = turn_with(PermissionPreset::Workspace, None, None, |config| {
        config.runtime.tools.permissions.allow = vec!["file_read".into()];
        config.runtime.tools.permissions.require_approval =
            vec![swage_config::RequireApprovalEntry::Simple(
                "file_read".into(),
            )];
    })
    .await
    else {
        return;
    };
    let account = turn.reach.as_ref().unwrap().access().now().await;
    assert_eq!(
        account.standing(&tool_named("shell_read_only")),
        Standing::MustAsk
    );
    assert_eq!(
        account.standing(&tool_named("shell_list_only")),
        Standing::Has
    );
    turn.end().await;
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

/// What was put on the list and taken off it again waits for nobody. A yes it
/// ended stays ended.
#[tokio::test(flavor = "multi_thread")]
async fn a_thing_taken_off_the_list_at_once_is_asked_about_no_longer() {
    let Some(turn) = turn(PermissionPreset::TakesWhatItNeeds, None).await else {
        return;
    };
    let name = turn.notes_name();
    let needs = Some(std::slice::from_ref(&name));
    turn.write("taken", needs).await.unwrap();
    put_on_the_list(&turn.state, &name).await;
    turn.write("listed", needs).await.unwrap_err();
    take_off_the_list(&turn.state, &name).await;
    assert_eq!(turn.write("ended", None).await.unwrap()["success"], false);
    assert_eq!(turn.write("named", needs).await.unwrap()["success"], true);

    let turn = turn.next().await;
    let needs = Some(std::slice::from_ref(&name));
    assert_eq!(turn.write("later", needs).await.unwrap()["success"], true);
    turn.end().await;
}

/// A program is told once what it may reach, and holds itself to it: a listed
/// service though it may have the machine and its network, and a listed place
/// that is not there yet, which it could make or find made while it works.
#[tokio::test(flavor = "multi_thread")]
async fn a_program_is_told_of_all_that_is_on_the_list() {
    let place = tempfile::tempdir().unwrap();
    let root = place.path().canonicalize().unwrap();
    let service = root.join("engine.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&service).unwrap();
    let absent = [root.join("later.sock"), root.join("private/later")];
    let list = |config: &mut swage_config::ResolvedConfig| {
        config.waits_for_yes.0 = [
            format!("service:{}", service.display()),
            format!("service:{}", absent[0].display()),
            format!("folder:{}", absent[1].display()),
        ]
        .map(|name| name.parse().unwrap())
        .to_vec();
    };
    for preset in [
        PermissionPreset::UnrestrictedButAsks,
        PermissionPreset::TakesWhatItNeeds,
    ] {
        let Some(turn) = turn_with(preset, None, None, list).await else {
            return;
        };
        let reach = turn.reach.as_ref().unwrap().reach().await.unwrap();
        for shut in absent.iter().chain([&service]) {
            assert!(
                reach.masked_paths.contains(shut),
                "{preset:?}: {}",
                shut.display()
            );
        }
        turn.end().await;
    }
}

/// A folder listed for its services is shut to a program with the ones that
/// start in it later, whether or not commands were given the folder. One that
/// is not there yet is shut by where it would be, since that is all the
/// program's sandbox goes by.
#[tokio::test(flavor = "multi_thread")]
async fn a_program_is_shut_out_of_a_listed_folder_of_services() {
    let place = tempfile::tempdir().unwrap();
    let root = place.path().canonicalize().unwrap();
    let services = root.join("run");
    std::fs::create_dir(&services).unwrap();
    std::os::unix::fs::symlink(&services, root.join("linked")).unwrap();
    let running = services.join("engine.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&running).unwrap();
    let later = services.join("later.sock");
    let folder = format!("{}", services.display());
    let through_a_link = format!("{}/linked/later.sock", root.display());
    for preset in [
        PermissionPreset::UnrestrictedButAsks,
        PermissionPreset::TakesWhatItNeeds,
    ] {
        for (listed, given, shut) in [
            (&folder, false, vec![&running, &later]),
            (&folder, true, vec![&running, &later]),
            (&through_a_link, false, vec![&later]),
        ] {
            let adjust = |config: &mut swage_config::ResolvedConfig| {
                config.waits_for_yes.0 = vec![format!("service:{listed}").parse().unwrap()];
                if given {
                    config.sandbox.local_sockets = vec![folder.clone()];
                }
            };
            let Some(turn) = turn_with(preset, None, None, adjust).await else {
                return;
            };
            let reach = turn.reach.as_ref().unwrap().reach().await.unwrap();
            for service in shut {
                assert!(
                    (service.ancestors())
                        .any(|at| reach.masked_paths.iter().any(|shut| shut == at)),
                    "{preset:?}, {listed} listed, given {given}: {}",
                    service.display()
                );
            }
            turn.end().await;
        }
    }
}

/// So is a program that does work handed on, of what its sender would have
/// waited for, though the conversation it works in was given the service.
#[tokio::test(flavor = "multi_thread")]
async fn a_program_is_told_of_a_service_on_the_list_of_whoever_handed_on_the_work() {
    let place = tempfile::tempdir().unwrap();
    let folder = place.path().canonicalize().unwrap();
    let service = folder.join("engine.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&service).unwrap();
    let given = |config: &mut swage_config::ResolvedConfig| {
        config.sandbox.local_sockets = vec![service.display().to_string()];
    };
    for listed in [None, Some(&service), Some(&folder)] {
        let sender = Limits::of(RunAccess {
            // It has every service but those on its list.
            preset: PermissionPreset::UnrestrictedButAsks,
            asks: (listed.iter())
                .map(|path| format!("service:{}", path.display()).parse().unwrap())
                .collect(),
            ..RunAccess::default()
        });
        let preset = PermissionPreset::TakesWhatItNeeds;
        let Some(turn) = turn_under(sender, preset, None, None, given).await else {
            return;
        };
        let reach = turn.reach.as_ref().unwrap().reach().await.unwrap();
        let shut = reach.masked_paths.iter().any(|at| service.starts_with(at));
        assert_eq!(shut, listed.is_some(), "{listed:?}");
        turn.end().await;
    }
}
