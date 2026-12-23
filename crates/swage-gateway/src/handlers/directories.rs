//! Folder names on the gateway's machine, for choosing one to attach to a
//! topic or a plugin package to install.
//!
//! A caller is told the names of folders and nothing of any file. Everyone
//! the access gate admits may list any folder the gateway's own account can
//! read, because the same callers may already attach any of those folders by
//! typing its path. An agent is offered the listing by the `topic` tool, which
//! has the call reviewed as attaching a folder is (`crate::tool::resource`).

use std::path::{Path, PathBuf};

use axum::extract::Query;
use swage_protocol::client::topic::{DirectoryListing, DirectoryQuery};

use crate::error::{ApiError, Json};

#[cfg(test)]
mod tests;

pub async fn list_directories(
    Query(query): Query<DirectoryQuery>,
) -> Result<Json<DirectoryListing>, ApiError> {
    tokio::task::spawn_blocking(move || match query.path.map(PathBuf::from) {
        None => list_directory(&home()?),
        Some(path) if query.nearest => list_nearest(&path),
        Some(path) if path.is_absolute() => list_directory(&path),
        Some(_) => Err(ApiError::validation(
            "Choose an absolute directory path.".into(),
        )),
    })
    .await
    .map_err(|error| ApiError::internal(error.to_string()))?
    .map(Json)
}

fn home() -> Result<PathBuf, ApiError> {
    std::env::home_dir()
        .or_else(|| std::env::current_dir().ok())
        .ok_or_else(|| ApiError::internal("Could not locate the gateway home directory.".into()))
}

/// The listing of `path`, or of the nearest folder above it that opens. A
/// relative path has no folder above it to try, so it gives the home
/// directory.
fn list_nearest(path: &Path) -> Result<DirectoryListing, ApiError> {
    path.ancestors()
        .filter(|ancestor| ancestor.is_absolute())
        .find_map(|ancestor| list_directory(ancestor).ok())
        .map_or_else(|| list_directory(&home()?), Ok)
}

fn list_directory(path: &Path) -> Result<DirectoryListing, ApiError> {
    let failure = |error: std::io::Error| {
        ApiError::validation(format!("Could not open {}: {error}", path.display()))
    };
    let mut directories = Vec::new();
    for entry in std::fs::read_dir(path).map_err(failure)? {
        let entry = entry.map_err(failure)?;
        // An entry that cannot be looked at, or whose name no request could
        // carry back, is not one to choose; the rest of the folder still is.
        let is_directory = entry
            .file_type()
            .is_ok_and(|kind| kind.is_dir() || (kind.is_symlink() && entry.path().is_dir()));
        if is_directory && let Ok(name) = entry.file_name().into_string() {
            directories.push(name);
        }
    }
    directories.sort_by_cached_key(|name| (name.to_lowercase(), name.clone()));
    Ok(DirectoryListing {
        path: path.to_string_lossy().into_owned(),
        parent: path
            .parent()
            .map(|parent| parent.to_string_lossy().into_owned()),
        directories,
    })
}
