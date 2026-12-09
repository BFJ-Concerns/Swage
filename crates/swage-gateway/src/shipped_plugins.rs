//! Plugins compiled into the binary: the shipped parts that run on the
//! plugin contracts. Each is installed through the same path an operator's
//! package takes, with provenance `shipped`, so it is governed, presented
//! and invoked as any installed plugin — the provenance is the one thing
//! that tells them apart.

use std::path::{Path, PathBuf};

pub(crate) struct ShippedPluginFile {
    pub(crate) path: &'static str,
    pub(crate) contents: &'static str,
}

pub(crate) struct ShippedPlugin {
    pub(crate) name: &'static str,
    pub(crate) files: &'static [ShippedPluginFile],
}

macro_rules! shipped_plugin_file {
    ($path:literal) => {
        ShippedPluginFile {
            path: $path,
            contents: include_str!(concat!("../../../shipped/plugins/", $path)),
        }
    };
}

pub(crate) const SHIPPED_PLUGINS: &[ShippedPlugin] = &[
    ShippedPlugin {
        name: "succession-summariser",
        files: &[
            shipped_plugin_file!("succession-summariser/plugin.toml"),
            shipped_plugin_file!("succession-summariser/plugin.js"),
        ],
    },
    ShippedPlugin {
        name: "context-program",
        files: &[
            shipped_plugin_file!("context-program/plugin.toml"),
            shipped_plugin_file!("context-program/plugin.js"),
        ],
    },
    ShippedPlugin {
        name: "memory-curator",
        files: &[
            shipped_plugin_file!("memory-curator/plugin.toml"),
            shipped_plugin_file!("memory-curator/plugin.js"),
        ],
    },
];

const PROJECTION_DIR: &str = "generated/shipped-plugins";

pub(crate) fn root(data_root: &Path) -> PathBuf {
    data_root.join(PROJECTION_DIR)
}

/// The directory a shipped plugin's package is projected to — the source
/// its install reads, as an operator's package directory is.
pub(crate) fn package_dir(data_root: &Path, name: &str) -> PathBuf {
    root(data_root).join(name)
}

/// Replace the complete projection with the packages compiled into this
/// binary.
pub(crate) async fn regenerate(data_root: &Path) -> std::io::Result<()> {
    let projection_root = root(data_root);
    match tokio::fs::remove_dir_all(&projection_root).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    for plugin in SHIPPED_PLUGINS {
        for file in plugin.files {
            let relative = file
                .path
                .strip_prefix(plugin.name)
                .and_then(|path| path.strip_prefix('/'))
                .expect("catalogue file belongs to its plugin");
            let path = package_dir(data_root, plugin.name).join(relative);
            if let Some(parent) = path.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            tokio::fs::write(&path, file.contents).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn every_shipped_plugin_projects_to_a_package_its_manifest_reads() {
        let root = tempfile::tempdir().unwrap();
        regenerate(root.path()).await.unwrap();
        for plugin in SHIPPED_PLUGINS {
            let package = swage_plugin::read_package(&package_dir(root.path(), plugin.name))
                .expect("the projected package reads");
            assert_eq!(package.manifest.name, plugin.name);
        }
    }

    /// The shipped curator on the slot's contract: handed a
    /// `CuratorInput`, it has the host run one turn over the brief, names no
    /// instructions of its own, and answers with a `CuratorOutput` read off
    /// that turn — the pages of the writes that succeeded, in call order.
    #[tokio::test]
    async fn the_shipped_curator_runs_one_turn_over_the_brief_and_answers_with_the_pass() {
        use std::sync::{Arc, Mutex};

        use serde_json::{Value, json};
        use swage_plugin::{HostCallFailure, PluginHost, PluginManifest, PluginRuntime};
        use swage_protocol::plugin::PluginCallContext;
        use swage_protocol::plugin::isolate::{
            CuratorInput, CuratorOutput, PluginTurnReply, PluginTurnRequest, PluginTurnToolCall,
        };
        use uuid::Uuid;

        #[derive(Default)]
        struct TurnHost(Mutex<Vec<PluginTurnRequest>>);

        #[async_trait::async_trait]
        impl PluginHost for TurnHost {
            async fn call_tool(&self, name: &str, _: Value) -> Result<Value, HostCallFailure> {
                unreachable!("the curator's filler calls no tool, and asked for '{name}'")
            }

            async fn run_turn(
                &self,
                request: PluginTurnRequest,
            ) -> Result<PluginTurnReply, HostCallFailure> {
                self.0.lock().unwrap().push(request);
                let call = |name: &str, reference: &str, succeeded| PluginTurnToolCall {
                    name: name.to_owned(),
                    arguments: json!({ "reference": reference }),
                    succeeded,
                };
                Ok(PluginTurnReply {
                    session_id: Uuid::from_u128(1),
                    turn_id: Uuid::from_u128(2),
                    reply: "Recorded the operator's editor and their dog.".into(),
                    tool_calls: vec![
                        call("memory_read", "general/profile", true),
                        call("memory_write", "general/profile", true),
                        call("memory_write", "general/not a reference", false),
                        call("memory_write", "general/pets", true),
                    ],
                })
            }

            fn log(&self, _: &str) {}
        }

        let manifest = PluginManifest::parse(include_str!(
            "../../../shipped/plugins/memory-curator/plugin.toml"
        ))
        .unwrap();
        let runtime = PluginRuntime::start(
            manifest,
            include_str!("../../../shipped/plugins/memory-curator/plugin.js").to_owned(),
        )
        .await
        .expect("starts");
        let host = Arc::new(TurnHost::default());
        let input = CuratorInput {
            brief: "## Conversation to curate".into(),
        };
        let output = runtime
            .invoke_slot(
                swage_protocol::client::turn_graph::TurnSlot::Curator.as_str(),
                &serde_json::to_value(&input).unwrap(),
                &PluginCallContext {
                    session_id: Uuid::from_u128(1).to_string(),
                    agent_id: crate::memory::MEMORY_CURATOR_AGENT_ID.into(),
                    call_id: None,
                    working_directory: "/".into(),
                    conversation_position: None,
                    reply_request: None,
                },
                host.clone(),
            )
            .await
            .expect("serves");

        assert_eq!(
            *host.0.lock().unwrap(),
            vec![PluginTurnRequest {
                message: input.brief,
                instructions: None,
            }]
        );
        assert_eq!(
            serde_json::from_value::<CuratorOutput>(output).expect("a curator output"),
            CuratorOutput {
                curator_session_id: Uuid::from_u128(1),
                turn_id: Uuid::from_u128(2),
                reply: "Recorded the operator's editor and their dog.".into(),
                entries_written: vec!["general/profile".into(), "general/pets".into()],
            }
        );
    }
}
