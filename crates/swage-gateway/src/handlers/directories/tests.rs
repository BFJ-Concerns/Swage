//! What the route lists of the gateway's machine, and where it opens when
//! the folder asked for cannot be.

use std::path::Path;

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use tower::ServiceExt;

use super::super::test_support::make_router;

async fn list(query: &[(&str, &str)]) -> (StatusCode, Value) {
    let query = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(query)
        .finish();
    let response = make_router()
        .0
        .oneshot(
            Request::get(format!("/api/directories?{query}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

fn text(path: &Path) -> &str {
    path.to_str().unwrap()
}

#[tokio::test]
async fn a_folder_lists_its_folders_and_none_of_its_files() {
    let root = tempfile::TempDir::new().unwrap();
    for name in ["beta", "Alpha", "Zulu", ".hidden"] {
        std::fs::create_dir(root.path().join(name)).unwrap();
    }
    std::fs::write(root.path().join("notes.txt"), "a file").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        symlink(root.path().join("beta"), root.path().join("linked")).unwrap();
        symlink(root.path().join("gone"), root.path().join("dangling")).unwrap();
    }

    let (status, listing) = list(&[("path", text(root.path()))]).await;

    assert_eq!(status, StatusCode::OK, "{listing}");
    assert_eq!(listing["path"], text(root.path()));
    assert_eq!(listing["parent"], text(root.path().parent().unwrap()));
    let mut expected = vec![".hidden", "Alpha", "beta"];
    if cfg!(unix) {
        expected.push("linked");
    }
    expected.push("Zulu");
    assert_eq!(listing["directories"], json!(expected));
}

#[tokio::test]
async fn a_folder_that_cannot_be_opened_is_refused_by_name() {
    let root = tempfile::TempDir::new().unwrap();
    let gone = root.path().join("gone");
    let (status, refusal) = list(&[("path", text(&gone))]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refusal}");
    assert!(refusal.to_string().contains(text(&gone)), "{refusal}");

    let (status, refusal) = list(&[("path", "projects")]).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refusal}");
}

#[tokio::test]
async fn the_nearest_folder_stands_in_for_one_that_cannot_be_opened() {
    let root = tempfile::TempDir::new().unwrap();
    std::fs::create_dir(root.path().join("moved")).unwrap();
    std::fs::write(root.path().join("notes.txt"), "a file").unwrap();
    for asked in ["gone", "gone/deeper", "notes.txt"] {
        let asked = root.path().join(asked);
        let (status, listing) = list(&[("path", text(&asked)), ("nearest", "true")]).await;
        assert_eq!(status, StatusCode::OK, "{listing}");
        assert_eq!(listing["path"], text(root.path()), "{}", asked.display());
        assert_eq!(listing["directories"], json!(["moved"]));
    }

    let moved = root.path().join("moved");
    let (_, listing) = list(&[("path", text(&moved)), ("nearest", "true")]).await;
    assert_eq!(listing["path"], text(&moved), "one that opens is listed");
}

#[tokio::test]
async fn a_path_with_no_folder_above_it_opens_where_no_path_does() {
    let (status, home) = list(&[]).await;
    assert_eq!(status, StatusCode::OK, "{home}");
    if let Some(expected) = std::env::home_dir() {
        assert_eq!(home["path"], text(&expected));
    }
    let (status, listing) = list(&[("path", "projects"), ("nearest", "true")]).await;
    assert_eq!(status, StatusCode::OK, "{listing}");
    assert_eq!(listing["path"], home["path"]);
}
