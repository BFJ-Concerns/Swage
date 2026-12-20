//! The step from the schema release 0.0.7 shipped to the release after it.
//!
//! A remembered answer for a skill covers the skill's bundle while the
//! bundle's digest is the one the answer was given for. 0.0.7 took that
//! digest with SHA-256; the next form takes it with SHA-384, which
//! `remembered_answers` holds it to. The bundle is in the data root and not
//! in the store, so the step asks the data root for the bundle's digests as
//! it stands now. Where its SHA-256 is still the one remembered, the bundle
//! is the one answered for and the answer takes the SHA-384 in its place.
//! Where it is not, or no bundle is there, the answer covered nothing this
//! build would run, and is left behind with its whole subject in the audit
//! trail, so the person is asked again when the skill is next used. Where
//! the data root cannot say, because a skill's files are there and could
//! not be read, the step fails and the store is left for the next start.
//!
//! 0.0.7 switched every shipped skill on for every install. The next form
//! ships four of them off (`assembly`, `commission`, `maestro` and
//! `shakedown`, which run the phases of one way of building a project), and
//! keeps whether a skill is switched on in `skill_switches`. An install
//! carried from 0.0.7 keeps those four on, as it had them, by a row for
//! each that a person can switch off again.

use rusqlite::{Connection, params};
use swage_protocol::client::question::QuestionSubject;

use super::super::carry::Failure;
use super::{DataRoot, Step};

pub(super) const STEP: Step = Step {
    afterwards: KEEP_SHIPPED_SKILLS_ON,
    from_data_root: Some(take_skill_digests_again),
    ..Step::BY_NAME
};

/// The shipped skills 0.0.7 had on that the next form ships off, kept on.
const KEEP_SHIPPED_SKILLS_ON: &str = "
    INSERT INTO skill_switches (skill_name, switched_on, changed_at)
    SELECT name, 1, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
    FROM (SELECT 'assembly' AS name UNION ALL SELECT 'commission'
          UNION ALL SELECT 'maestro' UNION ALL SELECT 'shakedown');
";

/// A remembered answer for a skill, as 0.0.7 stored it.
struct Remembered {
    id: String,
    session: Option<String>,
    subject: String,
}

fn take_skill_digests_again(conn: &Connection, data_root: &dyn DataRoot) -> Result<(), Failure> {
    let remembered = conn
        .prepare(
            "SELECT id, session_id, subject FROM remembered_answers
             WHERE json_extract(subject, '$.kind') = 'skill'
             ORDER BY id",
        )?
        .query_map([], |row| {
            Ok(Remembered {
                id: row.get(0)?,
                session: row.get(1)?,
                subject: row.get(2)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    for answer in remembered {
        let subject: QuestionSubject = serde_json::from_str(&answer.subject)
            .map_err(|error| Failure(format!("remembered answer {}: {error}", answer.id)))?;
        let QuestionSubject::Skill {
            name,
            directory,
            digest,
        } = subject
        else {
            return Err(Failure(format!(
                "remembered answer {} is kind skill and does not read as one",
                answer.id
            )));
        };
        let digests = data_root
            .skill_bundle_digests(&directory)
            .map_err(Failure)?;
        match digests {
            Some(digests) if digests.release == digest => {
                let carried = QuestionSubject::Skill {
                    name: name.clone(),
                    directory,
                    digest: digests.current,
                };
                let carried =
                    serde_json::to_string(&carried).map_err(|error| Failure(error.to_string()))?;
                conn.execute(
                    "UPDATE remembered_answers SET subject = ?1 WHERE id = ?2",
                    params![carried, answer.id],
                )?;
                record(
                    conn,
                    &answer,
                    "remembered_skill_answer_carried",
                    &format!(
                        "the answer remembered for skill {name} took its bundle's digest again with SHA-384"
                    ),
                )?;
            }
            _ => {
                conn.execute(
                    "DELETE FROM remembered_answers WHERE id = ?1",
                    params![answer.id],
                )?;
                record(
                    conn,
                    &answer,
                    "remembered_skill_answer_left_behind",
                    &format!(
                        "the answer remembered for skill {name} was left behind: the skill's files are no longer the ones it was given for"
                    ),
                )?;
            }
        }
    }
    Ok(())
}

/// Record what the step decided about a remembered answer, with the
/// subject the release stored.
fn record(
    conn: &Connection,
    answer: &Remembered,
    event_kind: &str,
    summary: &str,
) -> Result<(), Failure> {
    let metadata = serde_json::json!({
        "carried_from": "0.0.7",
        "release_subject": serde_json::from_str::<serde_json::Value>(&answer.subject)
            .map_err(|error| Failure(error.to_string()))?,
    });
    conn.execute(
        "INSERT INTO audit_events
             (id, session_id, entity_kind, entity_id, event_kind, summary, metadata_json, created_at)
         VALUES (?1, ?2, 'remembered_answer', ?3, ?4, ?5, ?6, ?7)",
        params![
            uuid::Uuid::new_v4().to_string(),
            answer.session,
            answer.id,
            event_kind,
            summary,
            metadata.to_string(),
            chrono::Utc::now().to_rfc3339(),
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use swage_config::ResolvedConfig;
    use swage_core::ScopeLocation;
    use swage_protocol::client::question::QuestionSubject;

    use super::super::super::SqliteStorage;
    use super::super::{DataRoot, SkillBundleDigests, made_by_release};

    const UNCHANGED: &str = "/data/general/skills/unchanged";
    const CHANGED: &str = "/data/general/skills/changed";
    const GONE: &str = "/data/general/skills/gone";

    /// A data root holding two skills, one as it was answered for and one
    /// edited since; a third skill's directory is gone.
    struct HoldsSkills;

    impl DataRoot for HoldsSkills {
        fn catalogue_config(&self, _: &ScopeLocation, _: &str) -> Result<ResolvedConfig, String> {
            Ok(ResolvedConfig::default())
        }

        fn managed_secret_key(&self) -> Result<Option<String>, String> {
            Ok(None)
        }

        fn skill_bundle_digests(
            &self,
            directory: &str,
        ) -> Result<Option<SkillBundleDigests>, String> {
            Ok(match directory {
                UNCHANGED => Some(SkillBundleDigests {
                    release: "a".repeat(64),
                    current: "b".repeat(96),
                }),
                CHANGED => Some(SkillBundleDigests {
                    release: "c".repeat(64),
                    current: "d".repeat(96),
                }),
                _ => None,
            })
        }
    }

    fn subject(name: &str, directory: &str, digest: String) -> String {
        serde_json::to_string(&QuestionSubject::Skill {
            name: name.into(),
            directory: directory.into(),
            digest,
        })
        .unwrap()
    }

    fn rows() -> String {
        let mut rows = String::new();
        for (id, name, directory) in [
            ("answer-unchanged", "unchanged", UNCHANGED),
            ("answer-changed", "changed", CHANGED),
            ("answer-gone", "gone", GONE),
        ] {
            rows.push_str(&format!(
                "INSERT INTO remembered_answers (id, subject, created_at)
                 VALUES ('{id}', '{}', '2026-12-01T09:00:00Z');\n",
                subject(name, directory, "a".repeat(64)),
            ));
        }
        rows.push_str(
            "INSERT INTO remembered_answers (id, subject, created_at)
             VALUES ('answer-tool', '{\"kind\":\"tool_call\",\"tool\":\"shell\"}', '2026-12-01T09:00:00Z');\n",
        );
        rows
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_remembered_skill_answer_takes_its_bundle_digest_again_with_sha_384() {
        let (_directory, path) = made_by_release::store("0.0.7", &rows());

        let storage = SqliteStorage::open_in_data_root(&path, &HoldsSkills)
            .expect("a 0.0.7 store carries forward and opens");

        let (answers, recorded) = storage
            .with_conn(|conn| {
                let pairs = |query: &str| {
                    conn.prepare(query)?
                        .query_map([], |row| {
                            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                        })?
                        .collect::<Result<Vec<_>, _>>()
                };
                Ok((
                    pairs("SELECT id, subject FROM remembered_answers ORDER BY id")?,
                    pairs(
                        "SELECT entity_id, event_kind FROM audit_events
                         WHERE event_kind LIKE 'remembered_skill_answer_%'
                         ORDER BY entity_id",
                    )?,
                ))
            })
            .await
            .unwrap();

        assert_eq!(
            answers,
            [
                (
                    "answer-tool".to_owned(),
                    "{\"kind\":\"tool_call\",\"tool\":\"shell\"}".to_owned()
                ),
                (
                    "answer-unchanged".to_owned(),
                    subject("unchanged", UNCHANGED, "b".repeat(96))
                ),
            ]
        );
        assert_eq!(
            recorded,
            [
                ("answer-changed", "remembered_skill_answer_left_behind"),
                ("answer-gone", "remembered_skill_answer_left_behind"),
                ("answer-unchanged", "remembered_skill_answer_carried"),
            ]
            .map(|(id, kind)| (id.to_owned(), kind.to_owned()))
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_install_carried_from_0_0_7_keeps_its_shipped_skills_on() {
        use crate::store::SkillSwitchStore;

        let (_directory, path) = made_by_release::store("0.0.7", "");
        let carried = SqliteStorage::open_in_data_root(&path, &HoldsSkills)
            .expect("a 0.0.7 store carries forward and opens");
        let switched_on: Vec<_> = carried
            .list_skill_switches()
            .await
            .unwrap()
            .into_iter()
            .map(|switch| (switch.skill_name, switch.switched_on))
            .collect();
        assert_eq!(
            switched_on,
            ["assembly", "commission", "maestro", "shakedown"].map(|name| (name.to_owned(), true))
        );

        let fresh = SqliteStorage::in_memory().unwrap();
        assert!(
            fresh.list_skill_switches().await.unwrap().is_empty(),
            "a new install has every skill as it is shipped"
        );
    }

    /// The form holds a skill's answer to a SHA-384 digest, so an answer
    /// under any other cannot be stored by mistake.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_skill_answer_under_a_sha_256_digest_is_refused() {
        let directory = tempfile::tempdir().unwrap();
        let storage = SqliteStorage::open(&directory.path().join("swage.db")).unwrap();
        let refused = storage
            .with_conn(|conn| {
                conn.execute(
                    "INSERT INTO remembered_answers (id, subject, created_at)
                     VALUES ('answer', ?1, '2026-12-19T09:00:00Z')",
                    [subject("demo", UNCHANGED, "a".repeat(64))],
                )
            })
            .await;
        assert!(refused.is_err());
    }
}
