use std::collections::HashSet;
use std::time::Duration;

use serde::Deserialize;

use super::DiscoveredModel;
use crate::error::ApiError;
use swage_protocol::client::settings::ListedCapabilities;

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
    provider: &swage_config::ProviderEndpointConfig,
    api_key: Option<&str>,
) -> Result<Vec<DiscoveredModel>, ApiError> {
    let url = super::listing_url(provider)?;
    let endpoint = super::endpoint_origin(&url);
    let discovery_error = |error: reqwest::Error| {
        ApiError::validation(format!(
            "model discovery at {endpoint} failed: {}",
            error.without_url()
        ))
    };

    // A redirect can carry the custom credential header to another origin.
    let client = swage_provider::http::build_client_for(url.as_str(), || {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30))
    })
    .map_err(|reason| {
        ApiError::validation(format!("model discovery at {endpoint} failed: {reason}"))
    })?;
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
                "model discovery at {endpoint} returned HTTP {}",
                response.status()
            )));
        }
        let page: Page = response.json().await.map_err(discovery_error)?;
        models.extend(page.data.into_iter().map(|model| DiscoveredModel {
            id: model.id,
            listed: ListedCapabilities {
                name: Some(model.display_name),
                ..ListedCapabilities::default()
            },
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
