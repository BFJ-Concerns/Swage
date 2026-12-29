//! Disposable filesystem projection of compiled shipped-skill resources.

use std::path::{Path, PathBuf};

use crate::shipped_skills::{SHIPPED_SKILLS, ShippedSkill};

const PROJECTION_DIR: &str = "generated/shipped-skills";

pub(crate) fn root(data_root: &Path) -> PathBuf {
    data_root.join(PROJECTION_DIR)
}

/// The directory the projection is made in when start restores it: the
/// projection's parent where it is a directory, and otherwise the data root,
/// in which start makes that parent. A file made beneath it takes the modes
/// the projection's files take.
pub(crate) fn made_in(data_root: &Path) -> PathBuf {
    let parent = root(data_root)
        .parent()
        .expect("the projection lies beneath the data root")
        .to_owned();
    if std::fs::metadata(&parent).is_ok_and(|metadata| metadata.is_dir()) {
        parent
    } else {
        data_root.to_owned()
    }
}

pub(crate) fn skill_dir(data_root: &Path, skill_name: &str) -> PathBuf {
    root(data_root).join(skill_name)
}

/// Replace the complete projection with the resources compiled into this binary.
pub(crate) async fn regenerate(data_root: &Path) -> std::io::Result<()> {
    let projection_root = root(data_root);
    match tokio::fs::remove_dir_all(&projection_root).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    let data_root = data_root.to_owned();
    tokio::task::spawn_blocking(move || {
        SHIPPED_SKILLS
            .iter()
            .try_for_each(|skill| project(skill, &skill_dir(&data_root, skill.name)))
    })
    .await
    .map_err(std::io::Error::other)?
}

/// Write `skill`'s files into `directory` as the projection holds them,
/// with the same modes.
pub(crate) fn project(skill: &ShippedSkill, directory: &Path) -> std::io::Result<()> {
    for file in skill.files {
        let relative = file
            .path
            .strip_prefix(skill.name)
            .and_then(|path| path.strip_prefix('/'))
            .expect("catalogue file belongs to its skill");
        let path = directory.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&path, file.contents)?;
        set_executable_if_script(&path)?;
    }
    Ok(())
}

/// The name of the shipped skill whose projected directory is `relative`,
/// a path beneath the data root.
pub(crate) fn skill_named_by(relative: &Path) -> Option<&str> {
    let name = relative.strip_prefix(PROJECTION_DIR).ok()?;
    let mut parts = name.components();
    match (parts.next(), parts.next()) {
        (Some(std::path::Component::Normal(name)), None) => name.to_str(),
        _ => None,
    }
}

#[cfg(unix)]
fn set_executable_if_script(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if path.extension().and_then(|extension| extension.to_str()) == Some("sh") {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

#[cfg(not(unix))]
fn set_executable_if_script(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn regeneration_restores_fresh_and_damaged_shipped_skill_roots() {
        let data_root = tempfile::tempdir().expect("temporary data root");
        regenerate(data_root.path())
            .await
            .expect("first regeneration");
        let projected = skill_dir(data_root.path(), "email").join("references/setup.md");
        let expected = include_str!("../../../shipped/skills/email/references/setup.md");
        assert_eq!(
            std::fs::read(&projected).expect("projected file"),
            expected.as_bytes()
        );

        std::fs::write(&projected, "mutated").expect("mutate projection");
        let stray = root(data_root.path()).join("stray.txt");
        std::fs::write(&stray, "stray").expect("write stray");
        regenerate(data_root.path())
            .await
            .expect("second regeneration");

        assert_eq!(
            std::fs::read(&projected).expect("restored file"),
            expected.as_bytes()
        );
        assert!(
            !stray.exists(),
            "whole-directory replacement removes strays"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_script_a_skill_carries_can_be_run() {
        use std::os::unix::fs::PermissionsExt;

        let file = |path| crate::shipped_skills::ShippedFile {
            path,
            contents: "",
            captured_sources_grant: false,
        };
        let files = Box::leak(Box::new([
            file("tidy/SKILL.md"),
            file("tidy/scripts/tidy.sh"),
        ]));
        let skill = ShippedSkill {
            name: "tidy",
            source: "",
            files,
            on_by_default: false,
        };
        let directory = tempfile::tempdir().expect("temporary skill directory");
        project(&skill, directory.path()).expect("project the skill");
        let runs = |path: &str| {
            let metadata = std::fs::metadata(directory.path().join(path)).expect("projected file");
            metadata.permissions().mode() & 0o111 != 0
        };
        assert!(runs("scripts/tidy.sh"));
        assert!(!runs("SKILL.md"));
    }

    #[tokio::test]
    async fn regeneration_recreates_a_deleted_projection() {
        let data_root = tempfile::tempdir().expect("temporary data root");
        regenerate(data_root.path())
            .await
            .expect("first regeneration");
        tokio::fs::remove_dir_all(root(data_root.path()))
            .await
            .expect("delete projection");
        regenerate(data_root.path())
            .await
            .expect("regenerate after deletion");
        assert_eq!(
            std::fs::read(skill_dir(data_root.path(), "workflow-authoring").join("SKILL.md"))
                .expect("recreated skill"),
            include_str!("../../../shipped/skills/workflow-authoring/SKILL.md").as_bytes()
        );
    }
}
