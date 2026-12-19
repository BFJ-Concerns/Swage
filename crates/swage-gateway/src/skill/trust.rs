//! A remembered skill answer covers a particular bundle. Activation alone
//! grants no permission to execute it. Only an isolated command calling an
//! active skill directly can use the answer.

mod bundle;
mod command;

use std::path::{Path, PathBuf};

use command::Script;
use serde_json::Value;
use swage_core::ToolError;
use swage_protocol::client::question::QuestionSubject;

use super::TurnSkillFiles;
use crate::state::AppState;

/// The digests of the skill bundle in `directory`, beneath the data root
/// `root`, as a store a release made is carried: the release's SHA-256 and
/// this build's SHA-384. `None` where no bounded snapshot of a bundle can be
/// taken there.
pub(crate) fn bundle_digests_as_carried(
    root: &Path,
    directory: &Path,
) -> Option<swage_storage::sqlite::SkillBundleDigests> {
    directory.join("SKILL.md").is_file().then_some(())?;
    Some(swage_storage::sqlite::SkillBundleDigests {
        release: bundle::take::<sha2::Sha256>(root, directory, None).ok()?,
        current: bundle::digest(root, directory, None).ok()?,
    })
}

struct Review {
    subject: QuestionSubject,
    script: Option<(Script, PathBuf)>,
    snapshot: Option<tempfile::TempDir>,
}

impl TurnSkillFiles {
    async fn review(
        &self,
        state: &AppState,
        session: &str,
        tool: &str,
        params: &Value,
        executing: bool,
    ) -> Option<Review> {
        let (name, directory, script) = match tool {
            "skill_activate" => {
                let skills = super::discover_available_for_session(state, session.parse().ok()?)
                    .await
                    .ok()?;
                let name = params["name"].as_str()?;
                let definition = skills.iter().find(|skill| skill.name == name)?;
                (
                    name.to_owned(),
                    definition.source_path.parent()?.to_owned(),
                    None,
                )
            }
            "shell" => {
                let script = Script::parse(params["command"].as_str()?)?;
                let active = self.active.read().expect("skill directories lock poisoned");
                let (name, dir) = active
                    .iter()
                    .find(|(_, dir)| script.path().starts_with(dir))?;
                let relative = script.relative_to(dir)?;
                (name.clone(), dir.clone(), Some((script, relative)))
            }
            _ => return None,
        };
        let root = state.config_root.clone();
        tokio::task::spawn_blocking(move || {
            let relative = directory.strip_prefix(&root).ok()?;
            if !(relative.ends_with(Path::new("skills").join(&name))
                || directory == crate::shipped_skill_projection::skill_dir(&root, &name))
                || !directory.join("SKILL.md").is_file()
            {
                return None;
            }
            let snapshot = if executing && script.is_some() {
                Some(
                    tempfile::Builder::new()
                        .prefix(".skill-")
                        .tempdir_in(root.canonicalize().ok()?)
                        .ok()?,
                )
            } else {
                None
            };
            let digest = bundle::digest(
                &root,
                &directory,
                snapshot.as_ref().map(tempfile::TempDir::path),
            )
            .ok()?;
            if let Some((_, path)) = &script
                && !snapshot
                    .as_ref()
                    .map_or(directory.as_path(), tempfile::TempDir::path)
                    .join(path)
                    .is_file()
            {
                return None;
            }
            Some(Review {
                subject: QuestionSubject::Skill {
                    name,
                    directory: directory.to_str()?.to_owned(),
                    digest,
                },
                script,
                snapshot,
            })
        })
        .await
        .ok()?
    }

    pub(crate) async fn review_subject(
        &self,
        state: &AppState,
        session: &str,
        tool: &str,
        params: &Value,
    ) -> Option<QuestionSubject> {
        Some(
            self.review(state, session, tool, params, false)
                .await?
                .subject,
        )
    }

    /// Revalidate after the approval wait and run only the reviewed copy.
    /// The argument on the call record stays the person's original command.
    pub(crate) async fn prepare_execution(
        &self,
        state: &AppState,
        session: &str,
        tool: &str,
        params: &mut Value,
        expected: &QuestionSubject,
    ) -> Result<(), ToolError> {
        let changed = || {
            ToolError::ExecutionFailed {
                name: tool.to_owned(),
                message: "The skill changed or is no longer available. Retry to review it".into(),
            }
            .before_execution()
        };
        let review = self
            .review(state, session, tool, params, true)
            .await
            .filter(|review| &review.subject == expected)
            .ok_or_else(changed)?;
        if let Some((script, relative)) = review.script {
            let QuestionSubject::Skill {
                directory, digest, ..
            } = review.subject
            else {
                return Err(changed());
            };
            let mut snapshots = self
                .snapshots
                .write()
                .expect("skill snapshots lock poisoned");
            let snapshot = snapshots
                .entry((PathBuf::from(directory), digest))
                .or_insert_with(|| {
                    state.sandbox_grants.changed();
                    review
                        .snapshot
                        .expect("an executing script has a private copy")
                });
            params["command"] = Value::String(
                script
                    .pinned(&snapshot.path().join(relative))
                    .ok_or_else(changed)?,
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::sync::Arc;

    use serde_json::json;

    /// A bundle's digest is SHA-384, and a carried store learns from the
    /// release's SHA-256 of the same bytes whether the bundle is still the
    /// one its remembered answer was given for.
    #[test]
    fn a_bundle_is_digested_with_sha_384_and_known_by_its_release_digest() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("general/skills/demo");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), "---\ndescription: Demo\n---\n").unwrap();

        let digests = bundle_digests_as_carried(root.path(), &dir).unwrap();
        assert_eq!(digests.current.len(), 96);
        assert_eq!(
            digests.current,
            bundle::digest(root.path(), &dir, None).unwrap()
        );
        assert_eq!(digests.release.len(), 64);
        assert_eq!(
            digests.release,
            bundle::take::<sha2::Sha256>(root.path(), &dir, None).unwrap()
        );

        fs::write(dir.join("helper.sh"), "echo added").unwrap();
        assert_ne!(
            bundle_digests_as_carried(root.path(), &dir)
                .unwrap()
                .release,
            digests.release,
            "a changed bundle is not the one answered for"
        );
        assert!(bundle_digests_as_carried(root.path(), &root.path().join("general")).is_none());
    }

    /// `scripts/data-root-algorithms.py` takes a bundle's digest again to
    /// name its algorithm; this is the digest it takes of the same bundle.
    #[test]
    fn a_bundle_digest_is_the_one_the_data_root_check_takes_again() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("general/skills/demo");
        fs::create_dir_all(dir.join("scripts")).unwrap();
        fs::write(dir.join("SKILL.md"), "x").unwrap();
        fs::write(dir.join("scripts/a.sh"), "echo").unwrap();
        for (path, mode) in [
            ("scripts", 0o755),
            ("SKILL.md", 0o644),
            ("scripts/a.sh", 0o644),
        ] {
            fs::set_permissions(dir.join(path), fs::Permissions::from_mode(mode)).unwrap();
        }

        let digests = bundle_digests_as_carried(root.path(), &dir).unwrap();
        assert_eq!(
            digests.current,
            "8546a1c7997dd82fbb2da9f51e8d0c772579fad4a2a28511f46f534f89032292b785e3b060c9e111c67a5384b9629e88"
        );
        assert_eq!(
            digests.release,
            "241270153d45582f9b147f1a77ecda46ff8bdbdc2ea36e60d186e7e92791258a"
        );
    }

    #[tokio::test]
    async fn activation_covers_only_the_active_bundle_at_the_reviewed_version() {
        let root = tempfile::tempdir().unwrap();
        let (state, session) = crate::test_support::make_state_with_storage_and_root(
            Vec::new(),
            Arc::new(crate::test_support::MockStorage::new()),
            Some(root.path().to_owned()),
        )
        .await;
        let dir = root.path().join("general/skills/demo");
        fs::create_dir_all(dir.join("scripts")).unwrap();
        fs::write(
            dir.join("SKILL.md"),
            "---\ndescription: Demo\n---\nDemo instructions\n",
        )
        .unwrap();
        let first = dir.join("scripts/first.sh");
        let helper = dir.join("scripts/helper.sh");
        fs::write(&first, "echo first").unwrap();
        fs::write(&helper, "echo helper").unwrap();

        let session_id = session.to_string();
        let files = TurnSkillFiles::default();
        let activation = files
            .review_subject(
                &state,
                &session_id,
                "skill_activate",
                &json!({"name": "demo"}),
            )
            .await
            .unwrap();
        let call = json!({"command":format!("sh '{}'",first.display())});
        assert!(
            files
                .review_subject(&state, &session_id, "shell", &call)
                .await
                .is_none()
        );
        let skills = super::super::discover_available_for_session(&state, session)
            .await
            .unwrap();
        files.activate(
            &state,
            skills.iter().find(|skill| skill.name == "demo").unwrap(),
        );

        for path in [&first, &helper] {
            let script = files
                .review_subject(
                    &state,
                    &session_id,
                    "shell",
                    &json!({"command":format!("sh '{}'", path.display())}),
                )
                .await
                .unwrap();
            assert!(activation.covers(&script));
        }
        for command in [
            format!("sh '{}-other/scripts/first.sh'", dir.display()),
            format!("sh '{}'; echo extra", first.display()),
            format!("sh '{}/SKILL.md'", dir.display()),
        ] {
            assert!(
                files
                    .review_subject(&state, &session_id, "shell", &json!({"command": command}))
                    .await
                    .is_none()
            );
        }

        let mut approved = call.clone();
        files
            .prepare_execution(&state, &session_id, "shell", &mut approved, &activation)
            .await
            .unwrap();
        let pinned = Script::parse(approved["command"].as_str().unwrap()).unwrap();
        assert_ne!(pinned.path(), first);
        assert!(
            files
                .read_roots(root.path())
                .iter()
                .any(|path| pinned.path().starts_with(path))
        );

        fs::write(&helper, "echo changed").unwrap();
        assert_eq!(
            fs::read_to_string(pinned.path().with_file_name("helper.sh")).unwrap(),
            "echo helper"
        );
        let changed = files
            .review_subject(&state, &session_id, "shell", &call)
            .await
            .unwrap();
        assert!(!activation.covers(&changed));
        let mut pending = call.clone();
        assert!(
            files
                .prepare_execution(&state, &session_id, "shell", &mut pending, &activation)
                .await
                .is_err()
        );
        assert_eq!(pending, call);

        fs::write(&first, "echo other").unwrap();
        assert_ne!(
            files
                .review_subject(&state, &session_id, "shell", &call)
                .await
                .unwrap(),
            changed
        );
        symlink(&first, dir.join("link")).unwrap();
        assert!(
            files
                .review_subject(&state, &session_id, "shell", &call)
                .await
                .is_none()
        );
    }
}
