//! The step from the schema release 0.3.0 shipped to the release after it.
//!
//! 0.3.0 kept which Codex thread a conversation was held in, and what the
//! thread was started with, in columns of their own. The next form keeps it
//! as it keeps every installed program's conversation. The ids are left, and
//! with them goes nothing a person had: 0.3.0 went on with a thread only
//! while the Codex process that started it ran, which no upgrade outlasts.
//! The conversation's next turn on Codex starts a new thread, handed
//! everything said, as one on 0.3.0 would have after a restart. The same
//! holds for a thread carried from an earlier release.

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
    ..Step::BY_NAME
};

#[cfg(test)]
mod tests {
    use rusqlite::Connection;

    use super::super::{CARRIED, NoDataRoot, made_by_release};
    use crate::sqlite::carry;

    #[test]
    fn a_conversation_held_on_codex_is_carried_and_starts_a_new_codex_thread() {
        let rows = r#"INSERT INTO topics (id, name, slug, is_general, created_at, updated_at)
                      VALUES ('topic', 'topic', 'topic', 1, 'now', 'now');
                      INSERT INTO sessions (id, topic_id, agent_id, created_at, updated_at)
                      VALUES ('session', 'topic', 'gateway', 'now', 'now');
                      INSERT INTO threads (id, session_id, agent_id, codex_thread_id,
                                           codex_thread_setup_json, created_at, updated_at)
                      VALUES ('held', 'session', 'gateway', 'codex-thread', '{"tools":[]}', 'now', 'now');"#;
        for version in ["0.1.0", "0.2.0", "0.3.0"] {
            let (_directory, path) = made_by_release::store(version, rows);
            let from = CARRIED
                .iter()
                .position(|release| release.version == version)
                .unwrap();
            carry::forward(&path, CARRIED, from, &NoDataRoot).unwrap();
            let kept: Vec<(String, Option<String>)> = Connection::open(path)
                .unwrap()
                .prepare("SELECT id, program_conversation_json FROM threads")
                .unwrap()
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(kept, [("held".to_owned(), None)], "{version}");
        }
    }

    /// What 0.3.0 noted of a conversation Claude Code or Antigravity keeps is
    /// carried as it is, for the next turn to go on with.
    #[test]
    fn a_conversation_another_program_keeps_is_carried_as_it_was_noted() {
        let noted = r#"{"id":"conversation-1","setup":"{\"command\":\"claude\",\"directory\":\"/work\",\"program\":\"Claude Code\",\"provider\":\"claude\",\"roots\":[\"/work\"]}","last_turn_id":"0f8fad5b-d9cb-469f-a165-70867728950e","said_before":""}"#;
        let rows = format!(
            "INSERT INTO topics (id, name, slug, is_general, created_at, updated_at)
             VALUES ('topic', 'topic', 'topic', 1, 'now', 'now');
             INSERT INTO sessions (id, topic_id, agent_id, created_at, updated_at)
             VALUES ('session', 'topic', 'gateway', 'now', 'now');
             INSERT INTO threads (id, session_id, agent_id, program_conversation_json,
                                  created_at, updated_at)
             VALUES ('held', 'session', 'gateway', '{noted}', 'now', 'now');"
        );
        let (_directory, path) = made_by_release::store("0.3.0", &rows);
        let from = CARRIED
            .iter()
            .position(|release| release.version == "0.3.0")
            .unwrap();
        carry::forward(&path, CARRIED, from, &NoDataRoot).unwrap();
        let carried: String = Connection::open(path)
            .unwrap()
            .query_row("SELECT program_conversation_json FROM threads", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(carried, noted);
        serde_json::from_str::<crate::model::ProgramConversation>(&carried).unwrap();
    }
}
