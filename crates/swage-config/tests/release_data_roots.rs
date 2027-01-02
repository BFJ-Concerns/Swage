//! The configuration a release wrote keeps loading under this build. Each
//! directory under `tests/release_data_roots/` holds the files a release's
//! gateway and Settings wrote beside its store, as that release wrote them:
//! an upgrade between releases keeps a data root's configuration, so a
//! change that refuses one of them, or reads it as saying something else,
//! fails here. Each comes from a Settings save and a local provider's listing
//! read, made by `just record-release-data-root` as the release is cut, and is
//! kept as the gateway wrote it.

#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};

fn recorded_releases() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/release_data_roots")
}

/// A data root holding the files release `version` wrote, copied so that
/// loading can write nothing into the recorded ones.
fn data_root_as(version: &str) -> tempfile::TempDir {
    let recorded = recorded_releases().join(version);
    let root = tempfile::tempdir().expect("a data root");
    for entry in std::fs::read_dir(&recorded).expect("the release's files are recorded") {
        let entry = entry.unwrap();
        // The plugins a release shipped are read by the gateway's own test.
        if entry.path().is_dir() {
            continue;
        }
        std::fs::copy(entry.path(), root.path().join(entry.file_name())).unwrap();
    }
    root
}

fn assert_release_configuration_loads(version: &str) {
    let root = data_root_as(version);

    let config = swage_config::load_running_config_from(root.path())
        .unwrap_or_else(|error| panic!("{version}'s config.toml loads: {error:?}"));
    let listings = swage_config::ModelListings::load(root.path())
        .unwrap_or_else(|problem| panic!("{version}'s model-listings.json loads: {problem}"));

    assert_eq!(config.providers.default, "local");
    let provider = &config.providers.entries["local"];
    assert_eq!(
        provider.base_url.as_deref(),
        Some("http://127.0.0.1:38411/v1")
    );
    assert_eq!(config.models.default, "local/local-chat");
    let chat = &config.models.entries["local/local-chat"];
    assert_eq!(chat.aliases, ["chat"]);
    assert_eq!(chat.generation_preset.as_deref(), Some("short"));
    assert_eq!(
        chat.listed.name.as_deref(),
        Some("Local chat"),
        "what the saved listing declares reaches the model"
    );
    let small = &config.models.withheld["local/local-small"];
    assert!(!small.offered, "a model switched off stays off");
    assert_eq!(small.context_window, Some(8192));
    assert_eq!(config.generation.presets["short"].max_tokens, Some(1024));
    assert_eq!(config.runtime.memory.curator_idle_minutes, 25);
    assert_eq!(config.runtime.tools.shell_timeout_secs, 45);
    assert_eq!(
        listings.providers["local"].models["local-chat"]
            .listed
            .context_window,
        Some(32768)
    );
}

#[test]
fn the_configuration_each_recorded_release_wrote_loads_as_it_was_set() {
    for recorded in std::fs::read_dir(recorded_releases()).unwrap() {
        let version = recorded.unwrap().file_name();
        assert_release_configuration_loads(version.to_str().unwrap());
    }
}

/// The workspace carries the latest release's version until the next is cut,
/// so a release cut without its files recorded fails on its own commit.
#[test]
fn the_latest_releases_configuration_is_recorded() {
    let latest = env!("CARGO_PKG_VERSION");
    assert!(
        recorded_releases().join(latest).is_dir(),
        "release {latest} has no files recorded: run `just record-release-data-root {latest}` on its commit"
    );
}
