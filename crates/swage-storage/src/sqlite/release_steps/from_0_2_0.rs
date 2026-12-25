//! The step from the schema release 0.2.0 shipped to the release after it.
//!
//! 0.2.0 kept which Codex thread a conversation was held in, and what the
//! thread was started with, in columns of their own. The next form keeps it
//! as it keeps every installed program's conversation. The ids are left, and
//! with them goes nothing a person had: 0.2.0 went on with a thread only
//! while the Codex process that started it ran, which no upgrade outlasts.
//! The conversation's next turn on Codex starts a new thread, handed
//! everything said, as one on 0.2.0 would have after a restart. The same
//! holds for a thread carried from an earlier release.
//!
//! 0.2.0 shipped the `project-docs` skill switched on. The next form ships
//! it off, with the other skills that serve people who keep a repository.
//! An install that has it on keeps it, by a row a person can switch off
//! again; one where a person has switched it keeps their choice.

use super::{LeftBehind, Step};

pub(super) const STEP: Step = Step {
    left_behind: &[
        LeftBehind {
            what: "threads.codex_thread_id",
            because: "no restarted gateway goes on with that thread: the next turn on Codex starts a new one, handed all the messages",
        },
        LeftBehind {
            what: "threads.codex_thread_setup_json",
            because: "it describes the thread `codex_thread_id` named",
        },
    ],
    afterwards: KEEP_PROJECT_DOCS_ON,
    ..Step::BY_NAME
};

/// The shipped skill 0.2.0 had on that the next form ships off, kept on.
const KEEP_PROJECT_DOCS_ON: &str = "
    INSERT INTO skill_switches (skill_name, switched_on, changed_at)
    SELECT 'project-docs', 1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
    WHERE NOT EXISTS (SELECT 1 FROM skill_switches WHERE skill_name = 'project-docs');
";

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::super::{CARRIED, NoDataRoot, made_by_release};
    use crate::sqlite::carry;

    fn carried(version: &str, rows: &str) -> (tempfile::TempDir, Connection) {
        let (directory, path) = made_by_release::store(version, rows);
        let from = CARRIED
            .iter()
            .position(|release| release.version == version)
            .unwrap();
        carry::forward(&path, CARRIED, from, &NoDataRoot).unwrap();
        let store = Connection::open(path).unwrap();
        (directory, store)
    }

    #[test]
    fn a_conversation_held_on_codex_is_carried_and_starts_a_new_codex_thread() {
        let rows = r#"INSERT INTO topics (id, name, slug, is_general, created_at, updated_at)
                      VALUES ('topic', 'topic', 'topic', 1, 'now', 'now');
                      INSERT INTO sessions (id, topic_id, agent_id, created_at, updated_at)
                      VALUES ('session', 'topic', 'gateway', 'now', 'now');
                      INSERT INTO threads (id, session_id, agent_id, codex_thread_id,
                                           codex_thread_setup_json, created_at, updated_at)
                      VALUES ('held', 'session', 'gateway', 'codex-thread', '{"tools":[]}', 'now', 'now');"#;
        for version in ["0.1.0", "0.2.0"] {
            let (_directory, store) = carried(version, rows);
            let kept: Vec<(String, Option<String>)> = store
                .prepare("SELECT id, program_conversation_json FROM threads")
                .unwrap()
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(kept, [("held".to_owned(), None)], "{version}");
        }
    }

    /// Whether the carried store has a row for the skill, and what it says.
    fn project_docs(store: &Connection) -> Option<bool> {
        store
            .query_row(
                "SELECT switched_on FROM skill_switches WHERE skill_name = 'project-docs'",
                [],
                |row| row.get(0),
            )
            .ok()
    }

    #[test]
    fn a_carried_install_keeps_project_docs_as_it_had_it() {
        for version in ["0.0.8", "0.1.0", "0.2.0"] {
            let (_directory, store) = carried(version, "");
            assert_eq!(project_docs(&store), Some(true), "{version} had it on");
        }
        let switched_off = "INSERT INTO skill_switches (skill_name, switched_on, changed_at)
             VALUES ('project-docs', 0, 'then');";
        let (_directory, store) = carried("0.2.0", switched_off);
        assert_eq!(
            project_docs(&store),
            Some(false),
            "a person's choice stands"
        );
    }
}
