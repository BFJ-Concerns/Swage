//! Binary-versioned skills available without operator-authored files.

use uuid::Uuid;

use crate::synthetic_id::synthetic_id;

const SYNTHETIC_ID_DOMAIN: &[u8] = b"swage shipped skill";

pub(crate) struct ShippedFile {
    pub(crate) path: &'static str,
    pub(crate) contents: &'static str,
    pub(crate) captured_sources_grant: bool,
}

pub(crate) struct ShippedSkill {
    pub(crate) name: &'static str,
    pub(crate) source: &'static str,
    pub(crate) files: &'static [ShippedFile],
    /// Whether the skill is on in an install where nobody has switched it
    /// (`crate::skill::switches`). A skill that serves only a niche group
    /// ships off, for the person to switch on.
    pub(crate) on_by_default: bool,
}

macro_rules! shipped_file {
    ($path:literal) => {
        ShippedFile {
            path: $path,
            contents: include_str!(concat!("../../../shipped/skills/", $path)),
            captured_sources_grant: false,
        }
    };
}

macro_rules! shipped_workflow_file {
    ($path:literal, $captured_sources_grant:expr) => {
        ShippedFile {
            path: $path,
            contents: include_str!(concat!("../../../shipped/skills/", $path)),
            captured_sources_grant: $captured_sources_grant,
        }
    };
}

const EMAIL_FILES: &[ShippedFile] = &[
    shipped_file!("email/SKILL.md"),
    shipped_file!("email/references/setup.md"),
];

const RESEARCH_FILES: &[ShippedFile] = &[
    shipped_file!("research/SKILL.md"),
    shipped_workflow_file!("research/workflows/research-sweep.js", true),
];

const WORKFLOW_AUTHORING_FILES: &[ShippedFile] = &[shipped_file!("workflow-authoring/SKILL.md")];

pub(crate) const SHIPPED_SKILLS: &[ShippedSkill] = &[
    ShippedSkill {
        name: "email",
        source: include_str!("../../../shipped/skills/email/SKILL.md"),
        files: EMAIL_FILES,
        on_by_default: false,
    },
    ShippedSkill {
        name: "research",
        source: include_str!("../../../shipped/skills/research/SKILL.md"),
        files: RESEARCH_FILES,
        on_by_default: true,
    },
    ShippedSkill {
        name: "workflow-authoring",
        source: include_str!("../../../shipped/skills/workflow-authoring/SKILL.md"),
        files: WORKFLOW_AUTHORING_FILES,
        on_by_default: true,
    },
];

pub(crate) fn find_by_name(name: &str) -> Option<&'static ShippedSkill> {
    SHIPPED_SKILLS.iter().find(|skill| skill.name == name)
}

pub(crate) fn workflow_files(skill_name: &str) -> impl Iterator<Item = &'static ShippedFile> {
    find_by_name(skill_name)
        .into_iter()
        .flat_map(|skill| skill.files.iter())
        .filter(move |file| {
            file.path.strip_prefix(skill_name).is_some_and(|path| {
                path.starts_with("/workflows/")
                    && std::path::Path::new(path)
                        .extension()
                        .is_some_and(|extension| extension.eq_ignore_ascii_case("js"))
            })
        })
}

pub(crate) fn id(topic_id: Uuid, name: &str) -> Uuid {
    synthetic_id(SYNTHETIC_ID_DOMAIN, topic_id, name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeMap, fs, path::Path};

    fn repository_files(root: &Path) -> BTreeMap<String, Vec<u8>> {
        fn visit(root: &Path, directory: &Path, files: &mut BTreeMap<String, Vec<u8>>) {
            for entry in fs::read_dir(directory).expect("read shipped skills directory") {
                let entry = entry.expect("read shipped skill entry");
                let path = entry.path();
                if path.is_dir() {
                    visit(root, &path, files);
                } else {
                    let relative = path
                        .strip_prefix(root)
                        .expect("shipped file beneath catalogue root")
                        .to_str()
                        .expect("UTF-8 shipped file path")
                        .replace('\\', "/");
                    let previous =
                        files.insert(relative, fs::read(&path).expect("read shipped skill file"));
                    assert!(previous.is_none(), "duplicate shipped file path");
                }
            }
        }

        let mut files = BTreeMap::new();
        visit(root, root, &mut files);
        files
    }

    #[test]
    fn catalogue_embeds_every_shipped_file_byte_for_byte() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../shipped/skills");
        let repo_files = repository_files(&root);
        let mut embedded_files = BTreeMap::new();
        for file in SHIPPED_SKILLS.iter().flat_map(|skill| skill.files.iter()) {
            let previous = embedded_files.insert(file.path.to_owned(), file.contents.as_bytes());
            assert!(previous.is_none(), "duplicate embedded file path");
        }

        assert_eq!(
            embedded_files.keys().collect::<Vec<_>>(),
            repo_files.keys().collect::<Vec<_>>()
        );
        for (path, repo_bytes) in &repo_files {
            assert_eq!(
                embedded_files.get(path).expect("repository file embedded"),
                &repo_bytes.as_slice(),
                "embedded bytes differ for {path}"
            );
        }

        for skill in SHIPPED_SKILLS {
            let embedded_skill = skill
                .files
                .iter()
                .find(|file| file.path == format!("{}/SKILL.md", skill.name))
                .expect("embedded SKILL.md");
            assert_eq!(embedded_skill.contents, skill.source);
        }
    }

    #[test]
    fn every_shipped_workflow_parses() {
        let mut parsed = 0;
        for skill in SHIPPED_SKILLS {
            for file in workflow_files(skill.name) {
                if let Err(error) = swage_workflow::parse_workflow(file.contents) {
                    panic!("shipped workflow {} does not parse: {error}", file.path);
                }
                parsed += 1;
            }
        }
        assert!(parsed > 0, "the catalogue ships no workflow to parse");
    }

    #[test]
    fn identifiers_are_stable_and_domain_separated() {
        let topic = Uuid::from_u128(1);
        assert_eq!(id(topic, "email"), id(topic, "email"));
        assert_ne!(id(topic, "email"), id(Uuid::from_u128(2), "email"));
        assert_ne!(id(topic, "email"), id(topic, "research"));
    }

    #[test]
    fn workflow_catalogue_returns_embedded_auxiliary_sources() {
        let paths = workflow_files("research")
            .map(|file| file.path)
            .collect::<Vec<_>>();
        assert_eq!(paths, ["research/workflows/research-sweep.js"]);
        assert!(workflow_files("workflow-authoring").next().is_none());
    }
}
