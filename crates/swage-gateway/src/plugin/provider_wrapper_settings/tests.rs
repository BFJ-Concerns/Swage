//! What a save answers when the file is edited by hand while it is under
//! way, with each order of events made at a named point of the save.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::http::StatusCode;
use swage_config::ProviderCallPlacement;
use swage_config::provider_calls::save_steps::{self, SaveStep};
use swage_protocol::client::plugin::{ProviderWrapperChoice, SaveProviderWrappersRequest};
use swage_storage::SqliteStorage;
use swage_storage::store::AuditStore;

use super::{read, save};
use crate::config_change::RouteCaller;
use crate::plugin::provider_wrapper::PLACEMENT_ENTITY;
use crate::plugin::provider_wrapper::tests::{gateway, placed};
use crate::state::AppState;

const GUARDED: (&str, &str) = (
    r#"
    name = "guarded-calls"
    version = "1"
    description = "Stands around each request to a provider."
    script = "plugin.js"
    [[provides.provider_wrappers]]
    name = "guarded"
    "#,
    r#"swage.provide.providerWrapper("guarded", {
        request() {
            return { action: "continue" };
        },
    });"#,
);

/// A list an editor leaves in the file, of a wrapper no save here places.
const BY_HAND: &str =
    "# typed by hand\n[[wrappers]]\nplugin = \"by-hand\"\nwrapper = \"w\"\nrevision = 7\n";

struct Fixture {
    state: AppState,
    storage: Arc<SqliteStorage>,
    path: PathBuf,
}

impl Fixture {
    /// A gateway whose file places nothing, as its start leaves it.
    async fn new() -> Self {
        let (state, storage) = gateway(
            "http://127.0.0.1:9/v1",
            &[GUARDED],
            vec![placed("guarded-calls", "guarded", 1)],
        )
        .await;
        ProviderCallPlacement::settle(&state.config_root).unwrap();
        let path = ProviderCallPlacement::path(&state.config_root);
        Self {
            state,
            storage,
            path,
        }
    }

    /// A save of one wrapper, made from the empty list that was read.
    fn request() -> SaveProviderWrappersRequest {
        SaveProviderWrappersRequest {
            wrappers: vec![ProviderWrapperChoice {
                plugin: "guarded-calls".into(),
                wrapper: "guarded".into(),
                revision: 1,
            }],
            replaces: Some(Vec::new()),
            replace_unreadable: None,
        }
    }

    /// How many saves of the list the audit trail holds.
    async fn recorded(&self) -> usize {
        self.storage
            .list_audit_events()
            .await
            .unwrap()
            .iter()
            .filter(|event| event.entity_kind == PLACEMENT_ENTITY)
            .count()
    }
}

/// As an editor that writes the file itself does.
fn edit_in_place(path: &Path, text: &'static str) -> impl FnOnce() + Send + 'static {
    let path = path.to_path_buf();
    move || std::fs::write(&path, text).unwrap()
}

/// As most editors save: the text goes to a new file, which takes the path.
fn replace_by_rename(path: &Path) -> impl FnOnce() + Send + 'static {
    let path = path.to_path_buf();
    move || {
        let new = path.with_extension("toml.editor");
        std::fs::write(&new, BY_HAND).unwrap();
        std::fs::rename(&new, &path).unwrap();
    }
}

/// A save that nothing gets in the way of answers with the list as the path
/// holds it, which is what a reading of the list then shows.
#[tokio::test(flavor = "multi_thread")]
async fn a_save_answers_with_the_list_the_path_holds() {
    let fixture = Fixture::new().await;
    let answer = save(
        &fixture.state,
        Fixture::request(),
        RouteCaller::default().config_change(),
    )
    .await
    .unwrap();
    assert_eq!(answer, read(&fixture.state).await.unwrap());
    assert_eq!(answer.saved[0].plugin, "guarded-calls");
    assert_eq!(fixture.recorded().await, 1);
}

/// Whenever an editor's save lands while the list is being saved, and
/// whichever way the editor writes, the hand edit is what the path holds
/// afterwards, the answer does not say the list was saved, and no save is
/// recorded. From the write onwards the answer names what the file now
/// lists.
#[tokio::test(flavor = "multi_thread")]
async fn a_save_an_editor_overtakes_keeps_the_edit_and_says_what_the_file_holds() {
    for (step, by_rename) in [
        (SaveStep::Compared, false),
        (SaveStep::Compared, true),
        (SaveStep::Covered, false),
        (SaveStep::Written, false),
        (SaveStep::Written, true),
    ] {
        let fixture = Fixture::new().await;
        if by_rename {
            save_steps::at(
                &fixture.state.config_root,
                step,
                replace_by_rename(&fixture.path),
            );
        } else {
            save_steps::at(
                &fixture.state.config_root,
                step,
                edit_in_place(&fixture.path, BY_HAND),
            );
        }
        let refusal = save(
            &fixture.state,
            Fixture::request(),
            RouteCaller::default().config_change(),
        )
        .await
        .expect_err("the list saved is not the one at the path");
        let order = format!("{step:?}, by rename: {by_rename}: {refusal}");

        assert_eq!(refusal.status(), StatusCode::CONFLICT, "{order}");
        assert_eq!(
            std::fs::read_to_string(&fixture.path).unwrap(),
            BY_HAND,
            "{order}"
        );
        assert!(refusal.message().contains("by-hand"), "{order}");
        assert_eq!(fixture.recorded().await, 0, "{order}");
        let shown = read(&fixture.state).await.unwrap();
        assert_eq!(shown.saved[0].plugin, "by-hand", "{order}");
    }
}

/// An edit that leaves the file unreadable as a list is told of as that,
/// and not as a list that places nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_save_overtaken_by_an_unfinished_edit_says_the_file_cannot_be_read() {
    let fixture = Fixture::new().await;
    let unfinished = "[[wrappers]]\nplugin = \"by-hand\"\nwrapper = ";
    save_steps::at(
        &fixture.state.config_root,
        SaveStep::Written,
        edit_in_place(&fixture.path, unfinished),
    );
    let refusal = save(
        &fixture.state,
        Fixture::request(),
        RouteCaller::default().config_change(),
    )
    .await
    .expect_err("the list saved is not the one at the path");
    assert_eq!(refusal.status(), StatusCode::CONFLICT);
    assert_eq!(std::fs::read_to_string(&fixture.path).unwrap(), unfinished);
    let shown = read(&fixture.state).await.unwrap();
    let problem = shown.problem.expect("the file cannot be read as a list");
    assert!(refusal.message().contains(&problem), "{refusal}");
}

/// An edit made once the list is written and before the save has answered
/// is what the answer is about: the save happened and is recorded, and the
/// answer does not give the saved list as the one at the path.
#[tokio::test(flavor = "multi_thread")]
async fn an_edit_made_before_the_save_answers_is_what_the_answer_reports() {
    let fixture = Fixture::new().await;
    let (written, resume) = crate::settings::config_write_pause::before_write(fixture.path.clone());
    let saving = {
        let state = fixture.state.clone();
        tokio::spawn(async move {
            save(
                &state,
                Fixture::request(),
                RouteCaller::default().config_change(),
            )
            .await
        })
    };
    written.await.unwrap();
    edit_in_place(&fixture.path, BY_HAND)();
    resume.send(()).unwrap();

    let refusal = saving
        .await
        .unwrap()
        .expect_err("the list saved is no longer the one at the path");
    assert_eq!(refusal.status(), StatusCode::CONFLICT);
    assert!(refusal.message().contains("by-hand"), "{refusal}");
    assert_eq!(std::fs::read_to_string(&fixture.path).unwrap(), BY_HAND);
    assert_eq!(fixture.recorded().await, 1);
}

/// While another program holds the file's lock, as somebody editing under
/// `flock` does, a save changes nothing and says the file is locked.
#[tokio::test(flavor = "multi_thread")]
async fn a_save_is_refused_while_another_program_holds_the_files_lock() {
    let fixture = Fixture::new().await;
    let before = std::fs::read(&fixture.path).unwrap();
    let editor = std::fs::File::open(&fixture.path).unwrap();
    editor.lock().unwrap();
    let refusal = save(
        &fixture.state,
        Fixture::request(),
        RouteCaller::default().config_change(),
    )
    .await
    .expect_err("the file is locked");
    assert_eq!(refusal.status(), StatusCode::CONFLICT);
    assert!(refusal.message().contains("lock"), "{refusal}");
    assert_eq!(std::fs::read(&fixture.path).unwrap(), before);
    assert_eq!(fixture.recorded().await, 0);

    editor.unlock().unwrap();
    save(
        &fixture.state,
        Fixture::request(),
        RouteCaller::default().config_change(),
    )
    .await
    .expect("saved once the lock is let go");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unconfirmed_write_is_attributed_and_settings_are_refreshed() {
    let f = Fixture::new().await;
    let mut events = f.state.broadcast.subscribe();
    save_steps::on_attempt(&f.state.config_root, SaveStep::ReadBack, || {
        Err(std::io::Error::other("read failed"))
    });
    let error = save(
        &f.state,
        Fixture::request(),
        RouteCaller::default().config_change(),
    )
    .await
    .unwrap_err();
    assert_eq!(
        read(&f.state).await.unwrap().saved[0].plugin,
        "guarded-calls"
    );
    let record = f
        .storage
        .list_audit_events()
        .await
        .unwrap()
        .into_iter()
        .find(|event| event.entity_kind == PLACEMENT_ENTITY)
        .expect("record the uncertain write");
    assert_eq!(record.metadata["source"], "operator_http");
    assert_eq!(record.metadata["outcome"], "uncertain");
    assert_eq!(error.status(), StatusCode::CONFLICT);
    assert!(matches!(
        events.try_recv(),
        Ok(swage_protocol::client::websocket::ServerEvent::SettingsChanged)
    ));
}

/// The list the person saved must not slip under an install which has
/// already checked the effect of replacing that revision.
#[tokio::test(flavor = "multi_thread")]
async fn a_save_during_an_upgrade_cannot_add_the_superseded_revision() {
    let fixture = Fixture::new().await;
    let source = tempfile::tempdir().unwrap();
    std::fs::write(source.path().join("plugin.toml"), GUARDED.0).unwrap();
    std::fs::write(source.path().join("plugin.js"), GUARDED.1).unwrap();
    let (copying, resume) =
        crate::settings::config_write_pause::before_write(source.path().to_owned());
    let upgrade = fixture.state.plugins.install(source.path(), &[], None);
    let save_during_copy = async {
        copying.await.unwrap();
        let caller = RouteCaller::default();
        let save = save(&fixture.state, Fixture::request(), caller.config_change());
        let (result, ()) = tokio::join!(biased; save, async { resume.send(()).unwrap() });
        result
    };
    let (installed, saved) = tokio::time::timeout(crate::test_support::HANG_BOUND, async {
        tokio::join!(upgrade, save_during_copy)
    })
    .await
    .unwrap();
    assert_eq!(installed.unwrap().revision, 2);
    assert!(saved.is_err());
    assert!(read(&fixture.state).await.unwrap().saved.is_empty());
    assert_eq!(fixture.recorded().await, 0);
}
