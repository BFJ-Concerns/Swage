//! The step from the schema release 0.0.8 shipped to the release after it.
//!
//! Every release up to 0.0.8 switched every shipped skill on for every
//! install. The next form ships four of them off (`assembly`,
//! `commission`, `maestro` and `shakedown`, which run the phases of one way
//! of building a project), and keeps whether a skill is switched on in
//! `skill_switches`. An install carried from 0.0.8, or from an earlier
//! release through it, keeps those four on, as it had them, by a row for
//! each that a person can switch off again.
//!
//! A conversation's Codex thread was kept with the tools it was started
//! with. The next form keeps the whole of what it was started with, the
//! settings that confine it included. A carried thread has its tools on
//! record and no settings, so it matches no session and the conversation's
//! next turn starts a new one.

use super::{ColumnValue, LeftBehind, Step};

pub(super) const STEP: Step = Step {
    values: &[ColumnValue {
        table: "threads",
        column: "codex_thread_setup_json",
        value: "CASE WHEN json_valid(codex_tools_json)
                THEN json_object('tools', json(codex_tools_json)) END",
    }],
    left_behind: &[LeftBehind {
        what: "threads.codex_tools_json",
        because: "carried as the `tools` of `codex_thread_setup_json`",
    }],
    afterwards: KEEP_SHIPPED_SKILLS_ON,
    ..Step::BY_NAME
};

/// The shipped skills 0.0.8 had on that the next form ships off, kept on.
const KEEP_SHIPPED_SKILLS_ON: &str = "
    INSERT INTO skill_switches (skill_name, switched_on, changed_at)
    SELECT name, 1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
    FROM (SELECT 'assembly' AS name UNION ALL SELECT 'commission'
          UNION ALL SELECT 'maestro' UNION ALL SELECT 'shakedown');
";

#[cfg(test)]
mod tests {
    use swage_config::ResolvedConfig;
    use swage_core::ScopeLocation;

    use super::super::super::SqliteStorage;
    use super::super::{DataRoot, SkillBundleDigests, made_by_release};
    use crate::store::SkillSwitchStore;

    /// A data root holding nothing the step reads.
    struct Empty;

    impl DataRoot for Empty {
        fn catalogue_config(&self, _: &ScopeLocation, _: &str) -> Result<ResolvedConfig, String> {
            Ok(ResolvedConfig::default())
        }

        fn managed_secret_key(&self) -> Result<Option<String>, String> {
            Ok(None)
        }

        fn skill_bundle_digests(&self, _: &str) -> Result<Option<SkillBundleDigests>, String> {
            Ok(None)
        }
    }

    #[test]
    fn a_carried_codex_thread_has_its_tools_and_no_settings_on_record() {
        let (_directory, path) = made_by_release::store(
            "0.0.8",
            r#"INSERT INTO topics (id, name, slug, is_general, created_at, updated_at)
               VALUES ('topic', 'topic', 'topic', 1, 'now', 'now');
               INSERT INTO sessions (id, topic_id, agent_id, created_at, updated_at)
               VALUES ('session', 'topic', 'gateway', 'now', 'now');
               INSERT INTO threads (id, session_id, agent_id, codex_thread_id, codex_tools_json, created_at, updated_at)
               VALUES ('codex', 'session', 'gateway', 'thread', '[{"name":"file_read"}]', 'now', 'now'),
                      ('other', 'session', 'gateway', NULL, NULL, 'now', 'now');"#,
        );
        drop(SqliteStorage::open_in_data_root(&path, &Empty).unwrap());
        let store = rusqlite::Connection::open(path).unwrap();
        let kept: Vec<(String, Option<String>)> = store
            .prepare("SELECT id, codex_thread_setup_json FROM threads ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            kept,
            [
                (
                    "codex".to_owned(),
                    Some(r#"{"tools":[{"name":"file_read"}]}"#.to_owned())
                ),
                ("other".to_owned(), None),
            ]
        );
    }

    async fn switched_on(version: &str) -> Vec<(String, bool)> {
        let (_directory, path) = made_by_release::store(version, "");
        let carried = SqliteStorage::open_in_data_root(&path, &Empty)
            .unwrap_or_else(|error| panic!("a {version} store carries forward: {error}"));
        carried
            .list_skill_switches()
            .await
            .unwrap()
            .into_iter()
            .map(|switch| (switch.skill_name, switch.switched_on))
            .collect()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_install_carried_from_an_earlier_release_keeps_its_shipped_skills_on() {
        // Project Docs is kept on by the step from 0.1.0, which these take too.
        let kept_on = [
            "assembly",
            "commission",
            "maestro",
            "project-docs",
            "shakedown",
        ]
        .map(|name| (name.to_owned(), true));
        assert_eq!(switched_on("0.0.8").await, kept_on);
        assert_eq!(
            switched_on("0.0.7").await,
            kept_on,
            "a 0.0.7 store reaches this step through 0.0.8's form"
        );

        let fresh = SqliteStorage::in_memory().unwrap();
        assert!(
            fresh.list_skill_switches().await.unwrap().is_empty(),
            "a new install has every skill as it is shipped"
        );
    }
}
