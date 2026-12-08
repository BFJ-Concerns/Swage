use std::collections::HashSet;
use std::time::Duration;

use serde::Deserialize;

use super::DiscoveredModel;
use crate::error::ApiError;

pub(super) const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";

#[derive(Deserialize)]
struct Page {
    data: Vec<Model>,
    #[serde(default)]
    has_more: bool,
    last_id: Option<String>,
}

#[derive(Deserialize)]
struct Model {
    id: String,
    display_name: String,
}

pub(super) async fn discover_models(
    base_url: &str,
    api_key: Option<&str>,
) -> Result<Vec<DiscoveredModel>, ApiError> {
    let mut url = reqwest::Url::parse(base_url.trim())
        .map_err(|_| ApiError::validation("Invalid Anthropic Base URL".into()))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ApiError::validation("Invalid Anthropic Base URL".into()));
    }
    let includes_version = url.path().trim_end_matches('/').ends_with("/v1");
    {
        let mut path = url
            .path_segments_mut()
            .map_err(|()| ApiError::validation("Invalid Anthropic Base URL".into()))?;
        path.pop_if_empty();
        if !includes_version {
            path.push("v1");
        }
        path.push("models");
    }

    // A redirect can carry the custom credential header to another origin.
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(discovery_error)?;
    let mut models = Vec::new();
    let mut cursor = None;
    let mut visited = HashSet::new();
    loop {
        let mut request = client
            .get(url.clone())
            .header("anthropic-version", "2023-06-01");
        if let Some(key) = api_key {
            request = request.header("x-api-key", key);
        }
        if let Some(after_id) = cursor {
            request = request.query(&[("after_id", after_id)]);
        }
        let response = request.send().await.map_err(discovery_error)?;
        if !response.status().is_success() {
            return Err(ApiError::validation(format!(
                "Anthropic model discovery returned HTTP {}",
                response.status()
            )));
        }
        let page: Page = response.json().await.map_err(discovery_error)?;
        models.extend(page.data.into_iter().map(|model| DiscoveredModel {
            id: model.id,
            name: model.display_name,
            context_window: None,
        }));
        if !page.has_more {
            return Ok(models);
        }
        cursor = Some(
            page.last_id
                .filter(|id| !id.is_empty() && visited.insert(id.clone()))
                .ok_or_else(|| {
                    ApiError::validation("Invalid Anthropic model page cursor".into())
                })?,
        );
    }
}

fn discovery_error(error: reqwest::Error) -> ApiError {
    ApiError::validation(format!(
        "Anthropic model discovery failed: {}",
        error.without_url()
    ))
}
