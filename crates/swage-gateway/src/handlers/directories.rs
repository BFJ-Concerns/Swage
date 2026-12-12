//! Directory names for the operator's folder picker. Paths belong to the gateway host.
use std::path::{Path, PathBuf};

use axum::extract::Query;
use swage_protocol::client::topic::{DirectoryListing, DirectoryQuery};

use crate::error::{ApiError, Json};

pub async fn list_directories(
    Query(query): Query<DirectoryQuery>,
) -> Result<Json<DirectoryListing>, ApiError> {
    let path = match query.path {
        Some(path) => PathBuf::from(path),
        None => std::env::home_dir()
            .or_else(|| std::env::current_dir().ok())
            .ok_or_else(|| {
                ApiError::internal("Could not locate the gateway home directory.".into())
            })?,
    };
    if !path.is_absolute() {
        return Err(ApiError::validation(
            "Choose an absolute directory path.".into(),
        ));
    }
    tokio::task::spawn_blocking(move || list_directory(&path))
        .await
        .map_err(|error| ApiError::internal(error.to_string()))?
        .map(Json)
}

fn list_directory(path: &Path) -> Result<DirectoryListing, ApiError> {
    let failure = |error: std::io::Error| {
        ApiError::validation(format!("Could not open {}: {error}", path.display()))
    };
    let mut directories = Vec::new();
    for entry in std::fs::read_dir(path).map_err(failure)? {
        let entry = entry.map_err(failure)?;
        let kind = entry.file_type().map_err(failure)?;
        if (kind.is_dir() || (kind.is_symlink() && entry.path().is_dir()))
            && let Ok(name) = entry.file_name().into_string()
        {
            directories.push(name);
        }
    }
    directories.sort();
    Ok(DirectoryListing {
        path: path.to_string_lossy().into_owned(),
        parent: path
            .parent()
            .map(|parent| parent.to_string_lossy().into_owned()),
        directories,
    })
}
