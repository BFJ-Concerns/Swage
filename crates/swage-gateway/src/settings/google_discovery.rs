//! Reading the Gemini API's model listing (`GET /v1beta/models`).
//!
//! The listing names every model the key reaches, including embedding and
//! other models a conversation cannot use; only those that serve
//! `generateContent` are taken. Each declares its display name and its
//! input and output token limits.

use std::collections::HashSet;

use serde::Deserialize;

use super::DiscoveredModel;
use crate::error::ApiError;
use swage_protocol::client::settings::ListedCapabilities;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    #[serde(default)]
    models: Vec<Model>,
    next_page_token: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Model {
    swage: Option<serde_json::Value>,
    name: String,
    display_name: Option<String>,
    input_token_limit: Option<u64>,
    output_token_limit: Option<u64>,
    #[serde(default)]
    supported_generation_methods: Vec<String>,
}

impl Model {
    fn into_discovered(self) -> Option<DiscoveredModel> {
        if !self
            .supported_generation_methods
            .iter()
            .any(|method| method == "generateContent")
        {
            return None;
        }
        let id = self
            .name
            .strip_prefix("models/")
            .unwrap_or(&self.name)
            .to_owned();
        let tokens = |limit: Option<u64>| {
            limit.and_then(|value| u32::try_from(value).ok().filter(|limit| *limit > 0))
        };
        Some(DiscoveredModel {
            id,
            listed: super::model_listing::read_swage_block(
                self.swage.as_ref(),
                [ListedCapabilities {
                    name: self
                        .display_name
                        .as_deref()
                        .and_then(super::model_listing::string_value),
                    context_window: tokens(self.input_token_limit),
                    output_limit: tokens(self.output_token_limit),
                    ..ListedCapabilities::default()
                }],
            ),
        })
    }
}

pub(super) async fn discover_models(
    provider: &swage_config::ProviderEndpointConfig,
    api_key: Option<&str>,
    call: super::listing_call::ListingCall,
) -> Result<Vec<DiscoveredModel>, ApiError> {
    let url = super::listing_url(provider)?;
    let endpoint = call.endpoint();

    // A redirect can carry the credential header to another origin.
    let client = call.client(&url, reqwest::redirect::Policy::none)?;
    let mut models = Vec::new();
    let mut page_token: Option<String> = None;
    let mut visited = HashSet::new();
    loop {
        let mut request = client.get(url.clone()).query(&[("pageSize", "1000")]);
        if let Some(key) = api_key {
            request = request.header(
                "x-goog-api-key",
                super::listing_call::credential_header(key)?,
            );
        }
        if let Some(token) = &page_token {
            request = request.query(&[("pageToken", token)]);
        }
        let page: Page = call.page(request, api_key.is_some()).await?;
        models.extend(page.models.into_iter().filter_map(Model::into_discovered));
        match page.next_page_token.filter(|token| !token.is_empty()) {
            None => return Ok(models),
            Some(token) if visited.insert(token.clone()) => page_token = Some(token),
            Some(_) => {
                return Err(super::listing_call::listing_failure(format!(
                    "model discovery at {endpoint} returned a page token it had already given"
                )));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[tokio::test]
    async fn key_refusal_on_a_later_page_is_distinct_from_an_empty_or_withheld_listing() {
        use super::super::listing_call::{ListingCall, outcome};
        use crate::provider_standing::ListingOutcome;
        use serde_json::json;

        for (page, expected) in [
            (json!({}), ListingOutcome::Read),
            (
                json!({"error":{"code":403,"status":"PERMISSION_DENIED"}}),
                ListingOutcome::Forbidden,
            ),
            (
                json!({"error":{"status":"INVALID_ARGUMENT","message":"This API key cannot list models"}}),
                ListingOutcome::Failed,
            ),
            (
                json!({"error":{"status":"INVALID_ARGUMENT","message":"Please pass a valid API key"}}),
                ListingOutcome::KeyRefused,
            ),
            (
                json!([{"error":{"code":403,"details":[{"reason":"API_KEY_SERVICE_BLOCKED"}],"message":"echoed-secret"}}]),
                ListingOutcome::KeyRefused,
            ),
        ] {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let provider = swage_config::ProviderEndpointConfig {
                protocol: swage_config::Protocol::Google,
                base_url: Some(format!("http://{}", listener.local_addr().unwrap())),
                ..Default::default()
            };
            let endpoint = axum::Router::new().route(
                "/v1beta/models",
                axum::routing::get(move |uri: axum::http::Uri| async move {
                    axum::Json(
                        if uri.query().unwrap_or_default().contains("pageToken=second") {
                            page
                        } else {
                            json!({"nextPageToken":"second"})
                        },
                    )
                }),
            );
            let server =
                tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
            let call = ListingCall::for_provider("google", &provider, None).unwrap();
            let listing = discover_models(&provider, Some("echoed-secret"), call).await;
            server.abort();
            if let Err(error) = &listing {
                assert!(!error.to_string().contains("echoed-secret"), "{error}");
            }
            assert_eq!(
                std::mem::discriminant(&outcome(&listing, false)),
                std::mem::discriminant(&expected)
            );
        }
    }

    #[tokio::test]
    async fn every_page_is_read_and_only_models_that_generate_content_are_taken() {
        let seen = Arc::new(Mutex::new(Vec::<(Option<String>, Option<String>)>::new()));
        let recorded = Arc::clone(&seen);
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let endpoint = axum::Router::new().route(
            "/v1beta/models",
            axum::routing::get(
                move |headers: axum::http::HeaderMap,
                      axum::extract::Query(query): axum::extract::Query<
                    std::collections::HashMap<String, String>,
                >| {
                    let recorded = Arc::clone(&recorded);
                    async move {
                        recorded.lock().unwrap().push((
                            headers
                                .get("x-goog-api-key")
                                .and_then(|value| value.to_str().ok())
                                .map(str::to_owned),
                            query.get("pageToken").cloned(),
                        ));
                        axum::Json(match query.get("pageToken").map(String::as_str) {
                            None => serde_json::json!({
                                "models": [
                                    {
                                        "name": "models/gemini-pro",
                                        "displayName": " Gemini Pro ",
                                        "inputTokenLimit": 1_048_576,
                                        "outputTokenLimit": 65_536,
                                        "supportedGenerationMethods": ["generateContent", "countTokens"]
                                    },
                                    {
                                        "name": "models/text-embedding",
                                        "supportedGenerationMethods": ["embedContent"]
                                    }
                                ],
                                "nextPageToken": "second"
                            }),
                            Some(_) => serde_json::json!({
                                "models": [{
                                    "name": "models/gemini-flash",
                                    "displayName": "  ",
                                    "outputTokenLimit": 256, "inputTokenLimit": 8192,
                                    "swage": {
                                        "context_window": 16384, "output_limit": 0,
                                        "supports_tools": true
                                    },
                                    "supportedGenerationMethods": ["generateContent"]
                                }]
                            }),
                        })
                    }
                },
            ),
        );
        let server = tokio::spawn(async move { axum::serve(listener, endpoint).await.unwrap() });
        let provider = swage_config::ProviderEndpointConfig {
            protocol: swage_config::Protocol::Google,
            base_url: Some(base_url),
            ..swage_config::ProviderEndpointConfig::default()
        };

        let call = super::super::listing_call::ListingCall::for_provider("google", &provider, None)
            .unwrap();
        let models = discover_models(&provider, Some("key"), call).await.unwrap();
        server.abort();

        let ids: Vec<_> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids, ["gemini-pro", "gemini-flash"]);
        assert_eq!(models[0].listed.name.as_deref(), Some("Gemini Pro"));
        assert_eq!(models[0].listed.context_window, Some(1_048_576));
        assert_eq!(models[0].listed.output_limit, Some(65_536));
        assert_eq!(models[1].listed.name, None);
        assert_eq!(models[1].listed.context_window, Some(16384));
        assert_eq!(models[1].listed.output_limit, Some(256));
        assert_eq!(models[1].listed.supports_tools, Some(true));
        assert_eq!(
            *seen.lock().unwrap(),
            [
                (Some("key".to_owned()), None),
                (Some("key".to_owned()), Some("second".to_owned()))
            ]
        );
    }
}
