//! Read and atomically replace a single configuration layer under the settings write lock.
use crate::error::ApiError;
use std::path::Path;
use swage_config::{HierarchyLevel, resolve::load_config_layer};

pub(crate) async fn read_partial(
    path: &Path,
    level: &HierarchyLevel,
) -> Result<swage_config::PartialConfig, ApiError> {
    let path = path.to_path_buf();
    let level = level.clone();
    tokio::task::spawn_blocking(move || load_config_layer(&path, &level))
        .await
        .map_err(|error| ApiError::validation(format!("failed to read config: {error}")))?
        .map(|partial| partial.unwrap_or_default())
        .map_err(invalid_file)
}

pub(crate) fn invalid_file(problems: Vec<swage_config::ConfigProblem>) -> ApiError {
    let problems: Vec<String> = problems.iter().map(ToString::to_string).collect();
    ApiError::validation(format!("invalid settings: {}", problems.join("; ")))
}

/// Write a scope's own file once the loader would read it back.
pub(crate) async fn write_partial(
    path: &Path,
    level: &swage_config::HierarchyLevel,
    partial: &swage_config::PartialConfig,
) -> Result<(), ApiError> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent).await.map_err(|error| {
            ApiError::validation(format!("failed to create config directory: {error}"))
        })?;
    }
    let body = toml::to_string_pretty(partial)
        .map_err(|error| ApiError::validation(format!("failed to serialise settings: {error}")))?;
    swage_config::validation::parse_and_validate_at_level(&body, path, level)
        .map_err(invalid_file)?;
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        swage_client::runtime::write_atomically(&path, body.as_bytes())
    })
    .await
    .map_err(|error| ApiError::internal(format!("config write task failed: {error}")))?
    .map_err(|error| ApiError::validation(format!("failed to write config: {error}")))
}
