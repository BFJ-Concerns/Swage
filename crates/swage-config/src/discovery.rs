use crate::RESERVED_WORKFLOW_AGENT_ID;
use crate::error::{ConfigProblem, ConfigProblemKind};
use std::fs;
use std::path::{Path, PathBuf};

/// A topic discovered by scanning the Swage directory skeleton.
#[derive(Debug, Clone, PartialEq)]
pub struct DiscoveredTopic {
    /// Directory name used as the topic identifier.
    pub name: String,
    /// Absolute path to the topic directory.
    pub path: PathBuf,
    /// Names of agents discovered under the topic's `agents/` sub-directory.
    pub agents: Vec<String>,
}

/// Returns the effective Swage root directory, always as an absolute path:
/// a relative `SWAGE_HOME` is read against the directory the process started
/// in, so every path recorded beneath the root names the same place however
/// it is later read.
pub fn effective_root_path() -> PathBuf {
    if let Ok(home_override) = std::env::var("SWAGE_HOME") {
        let root = PathBuf::from(home_override);
        std::path::absolute(&root).unwrap_or(root)
    } else {
        let home = std::env::var("HOME").unwrap_or_else(|_| "/root".to_string());
        PathBuf::from(home).join(".swage")
    }
}

/// Returns the effective Swage root directory, creating it when needed.
/// A root this makes is private to the account, as the conversations,
/// secrets and token it will hold are.
pub fn resolve_root() -> Result<PathBuf, ConfigProblem> {
    let root = effective_root_path();
    if let Err(error) = create_private_dir_all(&root) {
        return Err(ConfigProblem {
            file_path: root.clone(),
            field_path: None,
            kind: ConfigProblemKind::DiscoveryError {
                message: format!(
                    "failed to create Swage root directory '{}': {error}",
                    root.display()
                ),
            },
        });
    }
    if !root.is_dir() {
        return Err(ConfigProblem {
            file_path: root.clone(),
            field_path: None,
            kind: ConfigProblemKind::DiscoveryError {
                message: format!(
                    "Swage root path '{}' exists but is not a directory",
                    root.display()
                ),
            },
        });
    }
    Ok(root)
}

/// Create the directory at `path` and any missing parents, each readable
/// by the account alone; an existing directory keeps its permissions.
#[cfg(unix)]
pub fn create_private_dir_all(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

#[cfg(not(unix))]
pub fn create_private_dir_all(path: &Path) -> std::io::Result<()> {
    fs::create_dir_all(path)
}

fn subdirectory_names(dir: &Path) -> Vec<String> {
    if !dir.exists() {
        return vec![];
    }
    let mut names: Vec<String> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect();
    names.sort();
    names
}

/// Scan `{topic_dir}/agents/` for subdirectories.
pub fn discover_agents(topic_dir: &Path) -> Vec<String> {
    subdirectory_names(&topic_dir.join("agents"))
        .into_iter()
        .filter(|name| name != RESERVED_WORKFLOW_AGENT_ID)
        .collect()
}

/// Scan `{root}/topics/` for subdirectories.
pub fn discover_topics(root: &Path) -> Vec<DiscoveredTopic> {
    subdirectory_names(&root.join("topics"))
        .into_iter()
        .map(|name| {
            let path = root.join("topics").join(&name);
            DiscoveredTopic {
                agents: discover_agents(&path),
                name,
                path,
            }
        })
        .collect()
}

/// Full discovery: returns all topics and their agents under `root`.
pub fn discover(root: &Path) -> Vec<DiscoveredTopic> {
    discover_topics(root)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A data root made where none was is the account's alone.
    #[test]
    fn a_made_root_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("made").join("root");
        create_private_dir_all(&root).unwrap();
        let mode = fs::metadata(&root).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }
}
