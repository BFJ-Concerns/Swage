//! A remembered skill answer covers the skill in its directory. Activation alone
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

/// The digests of the skill bundle at `relative`, a directory beneath the
/// data root `root`, as a store a release made is carried: the release's
/// SHA-256 and this build's SHA-384, of the files a skill there will run
/// from. A shipped skill runs from the files this build restores at start,
/// so its digests are of those, with the modes start gives them in this data
/// root, whatever the data root's copy holds now.
///
/// `Ok(None)` where no bundle is there to be run: the skill is gone, or its
/// tree is one no answer can cover. A failure to read files that are there
/// is an error, so the carry stops and a later start tries again rather
/// than lose an answer for a skill that has not changed.
pub(crate) fn bundle_digests_as_carried(
    root: &Path,
    relative: &Path,
) -> Result<Option<swage_storage::sqlite::SkillBundleDigests>, String> {
    let Some(name) = crate::shipped_skill_projection::skill_named_by(relative) else {
        return digests_of_bundle(root, &root.join(relative));
    };
    let Some(skill) = crate::shipped_skills::find_by_name(name) else {
        return Ok(None);
    };
    // A file's mode is part of the digest, and a file takes its mode from
    // the directory it is made in as well as the process: the data root's
    // default permissions may differ from those of the system's temporary
    // directory. So the files are laid out, for as long as the comparison
    // takes, in the directory start makes the projection in.
    let restored = tempfile::Builder::new()
        .prefix(".carried-skill-")
        .tempdir_in(crate::shipped_skill_projection::made_in(root))
        .map_err(|error| {
            format!("the files of shipped skill {name} could not be laid out to compare: {error}")
        })?;
    let directory = restored.path().join(name);
    crate::shipped_skill_projection::project(skill, &directory).map_err(|error| {
        format!("the files of shipped skill {name} could not be laid out to compare: {error}")
    })?;
    digests_of_bundle(restored.path(), &directory)
}

fn digests_of_bundle(
    root: &Path,
    directory: &Path,
) -> Result<Option<swage_storage::sqlite::SkillBundleDigests>, String> {
    let unread = |error: std::io::Error| {
        format!(
            "the files of the skill in {} could not be read: {error}. Make them readable and start again; the answer remembered for the skill is kept until then",
            directory.display()
        )
    };
    match std::fs::metadata(directory.join("SKILL.md")) {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Ok(None),
        Err(error) if is_absent(&error) => return Ok(None),
        Err(error) => return Err(unread(error)),
    }
    match bundle::release_and_current(root, directory) {
        Ok((release, current)) => Ok(Some(swage_storage::sqlite::SkillBundleDigests {
            release,
            current,
        })),
        Err(error) if is_absent(&error) || bundle::is_not_a_bundle(&error) => Ok(None),
        Err(error) => Err(unread(error)),
    }
}

/// Whether `error` says nothing is at a path, or a link stands in it where
/// a bundle's walk follows none.
fn is_absent(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    ) || error.raw_os_error() == Some(libc::ELOOP)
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

        let relative = Path::new("general/skills/demo");
        let digests = bundle_digests_as_carried(root.path(), relative)
            .unwrap()
            .unwrap();
        assert_eq!(digests.current.len(), 96);
        assert_eq!(
            digests.current,
            bundle::digest(root.path(), &dir, None).unwrap()
        );
        assert_eq!(digests.release.len(), 64);

        fs::write(dir.join("helper.sh"), "echo added").unwrap();
        assert_ne!(
            bundle_digests_as_carried(root.path(), relative)
                .unwrap()
                .unwrap()
                .release,
            digests.release,
            "a changed bundle is not the one answered for"
        );
        assert_eq!(
            bundle_digests_as_carried(root.path(), Path::new("general")),
            Ok(None)
        );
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

        let digests = bundle_digests_as_carried(root.path(), Path::new("general/skills/demo"))
            .unwrap()
            .unwrap();
        assert_eq!(
            digests.current,
            "8546a1c7997dd82fbb2da9f51e8d0c772579fad4a2a28511f46f534f89032292b785e3b060c9e111c67a5384b9629e88"
        );
        assert_eq!(
            digests.release,
            "241270153d45582f9b147f1a77ecda46ff8bdbdc2ea36e60d186e7e92791258a"
        );
    }

    /// Files that are there but cannot be read stop the carry, so a later
    /// start tries again; a skill that is gone, or a link where its
    /// directory was, is no bundle to run.
    #[test]
    fn a_bundle_that_cannot_be_read_is_an_error_and_a_missing_one_is_none() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("general/skills/demo");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("SKILL.md"), "x").unwrap();
        fs::write(dir.join("helper.sh"), "echo").unwrap();
        let relative = Path::new("general/skills/demo");

        fs::set_permissions(dir.join("helper.sh"), fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(dir.join("helper.sh")).is_err() {
            let refused = bundle_digests_as_carried(root.path(), relative).unwrap_err();
            assert!(refused.contains("could not be read"), "{refused}");
            assert!(refused.contains(&dir.display().to_string()), "{refused}");
        }
        fs::set_permissions(dir.join("helper.sh"), fs::Permissions::from_mode(0o644)).unwrap();
        assert!(
            bundle_digests_as_carried(root.path(), relative)
                .unwrap()
                .is_some()
        );

        symlink(&dir, root.path().join("general/skills/linked")).unwrap();
        assert_eq!(
            bundle_digests_as_carried(root.path(), Path::new("general/skills/linked")),
            Ok(None)
        );
        assert_eq!(
            bundle_digests_as_carried(root.path(), Path::new("general/skills/gone")),
            Ok(None)
        );
    }

    /// A shipped skill runs from the files start restores, so its answer is
    /// compared with those, not with a copy that was damaged or deleted.
    #[tokio::test]
    async fn a_shipped_skill_is_digested_as_start_restores_it() {
        let root = tempfile::tempdir().unwrap();
        crate::shipped_skill_projection::regenerate(root.path())
            .await
            .unwrap();
        let relative = Path::new("generated/shipped-skills/commission");
        let restored = bundle::release_and_current(root.path(), &root.path().join(relative))
            .map(
                |(release, current)| swage_storage::sqlite::SkillBundleDigests { release, current },
            )
            .unwrap();

        let projected = root.path().join(relative);
        fs::write(projected.join("SKILL.md"), "damaged").unwrap();
        assert_eq!(
            bundle_digests_as_carried(root.path(), relative),
            Ok(Some(restored.clone()))
        );
        fs::remove_dir_all(root.path().join("generated")).unwrap();
        assert_eq!(
            bundle_digests_as_carried(root.path(), relative),
            Ok(Some(restored))
        );
        assert_eq!(
            bundle_digests_as_carried(
                root.path(),
                Path::new("generated/shipped-skills/no-such-skill")
            ),
            Ok(None)
        );
    }

    /// Give `directory` a default ACL under which what is made in it is
    /// its owner's alone, as `setfacl -d -m u::rwx,g::-,o::-` would.
    /// `false` where the filesystem keeps no ACLs.
    fn give_owner_only_default_acl(directory: &Path) -> bool {
        use std::os::unix::ffi::OsStrExt as _;

        let mut acl = 2_u32.to_le_bytes().to_vec();
        for (tag, permissions) in [(0x01_u16, 7_u16), (0x04, 0), (0x20, 0)] {
            acl.extend(tag.to_le_bytes());
            acl.extend(permissions.to_le_bytes());
            acl.extend(u32::MAX.to_le_bytes());
        }
        let path = std::ffi::CString::new(directory.as_os_str().as_bytes()).unwrap();
        // SAFETY: both strings are NUL-terminated and `acl` outlives the call.
        unsafe {
            libc::setxattr(
                path.as_ptr(),
                c"system.posix_acl_default".as_ptr(),
                acl.as_ptr().cast(),
                acl.len(),
                0,
            ) == 0
        }
    }

    /// Where the data root's directories give the files made in them other
    /// modes than the system's temporary directory does, a shipped skill
    /// is still digested with the modes start gives its files there, so an
    /// unchanged one keeps its answer.
    #[tokio::test]
    async fn a_shipped_skill_is_digested_with_the_modes_its_data_root_gives() {
        use std::os::unix::fs::PermissionsExt as _;

        let root = tempfile::tempdir().unwrap();
        if !give_owner_only_default_acl(root.path()) {
            eprintln!("skipped: the temporary directory's filesystem keeps no ACLs");
            return;
        }
        crate::shipped_skill_projection::regenerate(root.path())
            .await
            .unwrap();
        let relative = Path::new("generated/shipped-skills/commission");
        let projected = root.path().join(relative);
        assert_eq!(
            fs::metadata(projected.join("SKILL.md"))
                .unwrap()
                .permissions()
                .mode()
                & 0o077,
            0,
            "the data root's default ACL reaches the projection"
        );
        let restored = bundle::release_and_current(root.path(), &projected)
            .map(
                |(release, current)| swage_storage::sqlite::SkillBundleDigests { release, current },
            )
            .unwrap();

        assert_eq!(
            bundle_digests_as_carried(root.path(), relative),
            Ok(Some(restored.clone()))
        );
        fs::remove_dir_all(root.path().join("generated")).unwrap();
        assert_eq!(
            bundle_digests_as_carried(root.path(), relative),
            Ok(Some(restored))
        );
        assert_eq!(
            fs::read_dir(root.path()).unwrap().count(),
            0,
            "the comparison leaves nothing behind in the data root"
        );
    }

    #[tokio::test]
    async fn activation_covers_only_the_active_bundle_and_a_script_runs_as_reviewed() {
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
        assert_ne!(changed, activation);
        assert!(activation.covers(&changed), "trust outlasts the change");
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
