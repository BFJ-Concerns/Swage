//! What the install stands around its calls to model providers:
//! `provider-calls.toml` in the data root.
//!
//! ```toml
//! [[wrappers]]
//! plugin = "sealed-calls"
//! wrapper = "sealed"
//! revision = 3
//! ```
//!
//! Each entry places one provider wrapper an installed plugin provides
//! around every request the gateway sends to every provider it has, one
//! added in Settings included. Where several are placed, a request passes
//! them in the order listed and its reply passes them in reverse, so the
//! last listed is nearest the endpoint.
//!
//! # Who places and removes a wrapper
//!
//! The person at the machine, by editing this file. The gateway reads it
//! once as it starts and nothing it serves writes it: no route of the
//! settings API, no control in Settings and no tool. A change to it takes
//! effect at the next start. It is kept apart from `config.toml` for that
//! reason, since the settings API rewrites that file.
//!
//! An entry names the revision it places. The settings API can still
//! install a new revision of the plugin, or remove it, and neither takes
//! the wrapper off: an entry whose plugin is not installed, is serving
//! another revision, did not load, or declares no such wrapper is a
//! placement that cannot be met, and a provider call under one is stopped
//! with a reason that says which. Whether the plugin is enabled for the
//! install or a topic does not bear on it; that switch governs what a
//! plugin serves in a turn, and this file alone governs what stands around
//! providers.
//!
//! An absent file places nothing. A file that is present and cannot be
//! read as this shape is an error, never an empty placement: the gateway
//! does not start on one, since it could not say what its provider calls
//! are meant to pass through.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{ConfigProblem, ConfigProblemKind};

/// The file's name in the data root.
pub const PROVIDER_CALLS_FILE: &str = "provider-calls.toml";

/// One wrapper placed around the install's provider calls.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlacedWrapper {
    /// The installed plugin that provides the wrapper.
    pub plugin: String,
    /// The wrapper's name in that plugin's `[[provides.provider_wrappers]]`.
    pub wrapper: String,
    /// The plugin revision placed. No other revision stands in for it.
    pub revision: u32,
}

/// The wrappers placed around the install's provider calls, in the order a
/// request passes them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderCallPlacement {
    #[serde(default)]
    pub wrappers: Vec<PlacedWrapper>,
}

impl ProviderCallPlacement {
    pub fn path(root: &Path) -> PathBuf {
        root.join(PROVIDER_CALLS_FILE)
    }

    /// Read the placement kept under `root`. An absent file places nothing;
    /// one that cannot be read, or lists a wrapper twice, is a problem the
    /// caller must not take for an empty placement.
    pub fn load(root: &Path) -> Result<Self, ConfigProblem> {
        let path = Self::path(root);
        let problem = |message: String| ConfigProblem {
            file_path: path.clone(),
            field_path: None,
            kind: ConfigProblemKind::SemanticError { message },
        };
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => {
                return Err(problem(format!(
                    "what stands around provider calls could not be read: {error}"
                )));
            }
        };
        let placement: Self = toml::from_str(&text).map_err(|error| {
            problem(format!(
                "what stands around provider calls could not be read: {}",
                error.message()
            ))
        })?;
        for (position, placed) in placement.wrappers.iter().enumerate() {
            if placement.wrappers[..position]
                .iter()
                .any(|earlier| earlier.plugin == placed.plugin && earlier.wrapper == placed.wrapper)
            {
                return Err(problem(format!(
                    "the wrapper '{}' of plugin '{}' is placed twice",
                    placed.wrapper, placed.plugin
                )));
            }
        }
        Ok(placement)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(text: Option<&str>) -> Result<ProviderCallPlacement, ConfigProblem> {
        let root = tempfile::tempdir().expect("temporary root");
        if let Some(text) = text {
            std::fs::write(ProviderCallPlacement::path(root.path()), text).expect("write file");
        }
        ProviderCallPlacement::load(root.path())
    }

    #[test]
    fn an_absent_file_places_nothing_and_a_listed_wrapper_is_placed_in_order() {
        assert_eq!(load(None).expect("loads"), ProviderCallPlacement::default());
        let placement = load(Some(
            r#"
            [[wrappers]]
            plugin = "attested-calls"
            wrapper = "attested"
            revision = 2

            [[wrappers]]
            plugin = "sealed-calls"
            wrapper = "sealed"
            revision = 3
            "#,
        ))
        .expect("loads");
        assert_eq!(
            placement
                .wrappers
                .iter()
                .map(|placed| (
                    placed.plugin.as_str(),
                    placed.wrapper.as_str(),
                    placed.revision
                ))
                .collect::<Vec<_>>(),
            [
                ("attested-calls", "attested", 2),
                ("sealed-calls", "sealed", 3)
            ]
        );
    }

    #[test]
    fn a_file_that_cannot_be_read_as_a_placement_is_a_problem_not_an_empty_one() {
        for text in [
            "wrappers = 3",
            "[[wrappers]]\nplugin = \"sealed-calls\"\nwrapper = \"sealed\"\n",
            "[[wrappers]]\nplugin = \"sealed-calls\"\nwrapper = \"sealed\"\nrevision = 1\nenabled = false\n",
        ] {
            let problem = load(Some(text)).expect_err("refused");
            assert!(
                problem.to_string().contains(PROVIDER_CALLS_FILE),
                "{problem}"
            );
        }
        let twice = "[[wrappers]]\nplugin = \"a\"\nwrapper = \"w\"\nrevision = 1\n";
        let problem = load(Some(&format!("{twice}{twice}"))).expect_err("refused");
        assert!(problem.to_string().contains("placed twice"), "{problem}");
    }
}
