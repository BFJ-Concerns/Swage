//! Web search tool — searches the web via a configurable search provider.
//!
//! Currently supports SearxNG (self-hosted meta-search engine). The provider
//! type and endpoint come from the resolved config's
//! `[tools.search]` section. Returns structured results as plain text.

use super::call_limits;
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use swage_config::SearchProviderConfig;
use swage_core::ToolError;
use swage_protocol::client::settings::SearchBackend;
use swage_tool::context::ToolContext;

use crate::tool::Tool;

// ---------------------------------------------------------------------------
// Search provider abstraction
// ---------------------------------------------------------------------------

/// A single search result returned by any provider.
struct SearchResult {
    title: String,
    url: String,
    snippet: String,
}

/// Internal trait so additional providers can be added without touching the
/// tool's execute path.
#[async_trait]
trait SearchProvider: Send + Sync {
    async fn search(
        &self,
        query: &str,
        max_results: usize,
        page: u64,
    ) -> Result<Vec<SearchResult>, ToolError>;
}

// ---------------------------------------------------------------------------
// SearxNG provider
// ---------------------------------------------------------------------------

struct SearxNgProvider {
    base_url: String,
    client: reqwest::Client,
    timeout: std::time::Duration,
}

/// Wire format returned by the SearxNG JSON API.
#[derive(Deserialize)]
struct SearxNgResponse {
    results: Vec<SearxNgResult>,
}

#[derive(Deserialize)]
struct SearxNgResult {
    title: String,
    url: String,
    #[serde(default)]
    content: Option<String>,
}

#[async_trait]
impl SearchProvider for SearxNgProvider {
    async fn search(
        &self,
        query: &str,
        max_results: usize,
        page: u64,
    ) -> Result<Vec<SearchResult>, ToolError> {
        let url = format!("{}/search", self.base_url.trim_end_matches('/'));

        let response = self
            .client
            .get(&url)
            .query(&[
                ("q", query),
                ("format", "json"),
                ("pageno", page.to_string().as_str()),
            ])
            .timeout(self.timeout)
            .send()
            .await
            .map_err(|error| {
                // A peer the guard refused was never sent the query.
                match swage_provider::endpoint_reach::refused_peer_in(&error) {
                    Some(refused) => {
                        search_failure(format!("Search provider not called: {refused}."))
                            .before_execution()
                    }
                    None => search_failure(format!("Failed to reach search provider: {error}")),
                }
            })?;

        if !response.status().is_success() {
            return Err(search_failure(format!(
                "Search provider returned HTTP {}",
                response.status()
            ))
            .after_execution());
        }

        let data: SearxNgResponse = response.json().await.map_err(|e| {
            search_failure(format!("Failed to parse search response: {e}")).after_execution()
        })?;

        let results = data
            .results
            .into_iter()
            .take(max_results)
            .map(|r| SearchResult {
                title: r.title,
                url: r.url,
                snippet: r.content.unwrap_or_default(),
            })
            .collect();

        Ok(results)
    }
}

// ---------------------------------------------------------------------------
// Tool implementation
// ---------------------------------------------------------------------------

const NOT_CONFIGURED: &str =
    "Web search is not configured. Set [tools.search] in your topic config.";

fn search_failure(message: String) -> ToolError {
    ToolError::ExecutionFailed {
        name: "web_search".into(),
        message,
    }
}

pub struct WebSearchTool {
    pub max_output_bytes: usize,
    /// None means web search is not configured — the tool returns an error.
    pub provider_config: Option<SearchProviderConfig>,
    /// Who chose the search backend's address, which bounds the peers a
    /// search may reach ([`swage_provider::endpoint_reach`]).
    pub chosen_by: swage_config::EndpointChosenBy,
}

impl WebSearchTool {
    /// The search tool `config` describes: its backend, and what a search
    /// may reach by who chose the backend's address.
    pub fn for_config(config: &swage_config::ResolvedConfig) -> Self {
        let provider_config = config.runtime.tools.search.clone();
        Self {
            max_output_bytes: config.runtime.tools.max_output_bytes,
            chosen_by: provider_config
                .as_ref()
                .map_or(swage_config::EndpointChosenBy::Person, |search| {
                    config.search_endpoint_chosen_by(search)
                }),
            provider_config,
        }
    }
}

#[async_trait]
impl Tool for WebSearchTool {
    fn continuation_fields(&self) -> &[&str] {
        &["follow_up"]
    }

    fn asked_again(&self, _field: &str, params: &Value, next: &Value) -> Option<Value> {
        super::output_window::from_place(params, next, &["offset_bytes"])
    }

    fn fixed_effect(&self) -> swage_tool::session_policy::CallEffect {
        swage_tool::session_policy::CallEffect::Observe
    }

    fn name(&self) -> &str {
        "web_search"
    }

    fn display_hints(&self) -> swage_tool::tool::ToolDisplayHints {
        swage_tool::tool::ToolDisplayHints {
            summary_param: Some("query"),
        }
    }

    fn cannot_work_here(&self) -> Option<String> {
        self.provider_config
            .is_none()
            .then(|| NOT_CONFIGURED.to_owned())
    }

    fn description(&self) -> &str {
        "Search the web and return the results as text in `output`: for each, its title, \
         its address and a short excerpt. An excerpt is the search service's own and \
         seldom the whole of what a page says; `url_fetch` reads a result's page. Request \
         a later page with `page`. For a cut page, `follow_up` repeats the request to read \
         the next part."
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "max_output_bytes": call_limits::page_schema(),
                "timeout_secs": call_limits::timeout_schema(Some(call_limits::WEB_TIMEOUT)),
                "query": {
                    "type": "string",
                    "description": "What to search for, worded as for a search engine."
                },
                "offset_bytes":{"type":"integer","minimum":0,"description":"Continue a cut results page using next_offset_bytes. The same query and page are requested again."},
                "page": {
                    "type": "integer", "minimum":1,
                    "description": "Search service results page, starting at 1. Omit for the first page."
                },
                "max_results": {
                    "minimum":1,
                    "type": "integer",
                    "description": "The most results from this page. Defaults to ten.",
                    "default": 10
                }
            },
            "required": ["query"], "additionalProperties":false
        })
    }

    fn requires_device_execution(&self) -> bool {
        true
    }

    fn validate_call(&self, params: &Value) -> Result<(), ToolError> {
        call_limits::page_size(params, self.name(), self.max_output_bytes)?;
        call_limits::timeout(params, self.name(), call_limits::WEB_TIMEOUT)?;
        super::output_window::optional_offset_bytes(params, self.name())?;
        let invalid = |message: String| ToolError::InvalidParameters {
            name: self.name().into(),
            message,
        };
        if params["query"].as_str().is_none_or(|s| s.trim().is_empty()) {
            return Err(invalid("Provide a non-empty query".into()));
        }
        for key in ["max_results", "page"] {
            if params
                .get(key)
                .is_some_and(|v| v.as_u64().is_none_or(|n| n == 0))
            {
                return Err(invalid(format!("{key} must be a positive integer")));
            }
        }
        Ok(())
    }

    async fn execute(&self, params: Value, ctx: &dyn ToolContext) -> Result<Value, ToolError> {
        // Require search to be configured.
        let config = self.provider_config.as_ref().ok_or_else(|| {
            ToolError::ExecutionFailed {
                name: self.name().to_owned(),
                message: NOT_CONFIGURED.to_owned(),
            }
            .before_execution()
        })?;

        self.validate_call(&params)?;
        let query = params["query"].as_str().expect("validated query");
        let max_results = params["max_results"].as_u64().unwrap_or(10) as usize;
        let page = params["page"].as_u64().unwrap_or(1);

        // Build a provider from config. Only SearxNG is supported for now.
        let provider: Box<dyn SearchProvider> = match config.provider_type {
            SearchBackend::SearxNg => Box::new(SearxNgProvider {
                base_url: config.base_url.clone(),
                timeout: call_limits::timeout(&params, self.name(), call_limits::WEB_TIMEOUT)?,
                client: swage_provider::endpoint_reach::build_client_for_endpoint(
                    self.chosen_by,
                    &config.base_url,
                    std::convert::identity,
                )
                .map_err(|message| {
                    search_failure(format!("Could not create the search client ({message})"))
                        .before_execution()
                })?,
            }),
        };

        let results = provider.search(query, max_results, page).await?;

        let empty = format!("No results on page {page} for: {query}");
        let mut window = super::output_window::OutputWindow::new(
            super::output_window::optional_offset_bytes(&params, self.name())?,
            call_limits::page_size(&params, self.name(), self.max_output_bytes)?,
        );
        let text = results
            .iter()
            .map(|result| format!("## {}\n{}\n{}\n", result.title, result.url, result.snippet))
            .collect::<Vec<_>>()
            .join("\n");
        window.push(&text);
        super::output_window::page_of_saved(
            ctx,
            self.name(),
            &params,
            window,
            &text,
            "search-results.txt",
            empty,
        )
        .await
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use swage_tool::context::MockToolContext;

    fn unconfigured_tool() -> WebSearchTool {
        WebSearchTool {
            max_output_bytes: 100_000,
            chosen_by: swage_config::EndpointChosenBy::Person,
            provider_config: None,
        }
    }

    fn configured_tool() -> WebSearchTool {
        WebSearchTool {
            max_output_bytes: 100_000,
            chosen_by: swage_config::EndpointChosenBy::Person,
            provider_config: Some(SearchProviderConfig {
                provider_type: SearchBackend::SearxNg,
                base_url: "http://localhost:8080".to_string(),
            }),
        }
    }

    fn ctx() -> MockToolContext {
        MockToolContext::new("agent-test", "sess-test")
    }

    #[tokio::test]
    async fn search_provider_selects_only_searxng() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        let requests = Arc::new(AtomicUsize::new(0));
        let seen = requests.clone();
        use axum::extract::Query;
        use std::collections::HashMap;
        let app = axum::Router::new().route("/search", axum::routing::get(move |Query(args): Query<HashMap<String, String>>| {
            let seen = seen.clone();
            async move {
                assert_eq!(args["pageno"], "2");
                seen.fetch_add(1, Ordering::SeqCst);
                axum::Json(json!({"results": [{"title": "Backend result", "url": "https://result.invalid", "content": null}]}))
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let unsupported = serde_json::from_value::<SearchProviderConfig>(json!({
            "provider_type": "brave", "base_url": base_url
        }))
        .unwrap_err();
        assert!(unsupported.to_string().contains("brave"));
        assert!(unsupported.to_string().contains("searxng"));
        assert_eq!(requests.load(Ordering::SeqCst), 0);

        let tool = WebSearchTool {
            max_output_bytes: 100_000,
            chosen_by: swage_config::EndpointChosenBy::Person,
            provider_config: Some(SearchProviderConfig {
                provider_type: SearchBackend::SearxNg,
                base_url,
            }),
        };
        let result = tool
            .execute(json!({"query": "test","page":2}), &ctx())
            .await;
        server.abort();
        assert!(
            result.unwrap()["output"]
                .as_str()
                .unwrap()
                .contains("Backend result")
        );
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    /// A search service seldom answers the same twice.
    #[tokio::test]
    async fn the_rest_of_a_search_is_the_rest_of_the_same_answer() {
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };

        let requests = Arc::new(AtomicUsize::new(0));
        let changing = Arc::new(AtomicUsize::new(1));
        let (seen, step) = (requests.clone(), changing.clone());
        let app = axum::Router::new().route(
            "/search",
            axum::routing::get(move || {
                let nth = seen.fetch_add(1, Ordering::SeqCst) * step.load(Ordering::SeqCst);
                async move {
                    axum::Json(json!({"results": [
                        {"title": format!("Café {nth}"), "url": "https://a.invalid", "content": "one"},
                        {"title": format!("Tea {nth}"), "url": "https://b.invalid", "content": "two"},
                    ]}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let home = tempfile::tempdir().unwrap();
        let read_through = async |with_file_read: bool, size: usize| {
            let mut tools: Vec<Arc<dyn Tool>> = vec![Arc::new(WebSearchTool {
                max_output_bytes: 100_000,
                chosen_by: swage_config::EndpointChosenBy::Person,
                provider_config: Some(SearchProviderConfig {
                    provider_type: SearchBackend::SearxNg,
                    base_url: base_url.clone(),
                }),
            })];
            if with_file_read {
                tools.push(Arc::new(crate::tool::file_read::FileReadTool {
                    max_output_bytes: 100_000,
                }));
            }
            let dispatcher = crate::tool::ToolDispatcher::allow_all(tools);
            let mut ctx = ctx();
            ctx.working_directory = home.path().to_owned();
            let mut call = json!({"tool": "web_search", "arguments": {
                "query": "tea", "page": 3, "max_output_bytes": size,
            }});
            let mut text = String::new();
            loop {
                let result = dispatcher
                    .dispatch(
                        call["tool"].as_str().unwrap(),
                        call["arguments"].clone(),
                        &ctx,
                        "agent-test",
                    )
                    .await
                    .unwrap()
                    .result;
                text.push_str(result["output"].as_str().unwrap());
                match result.get("follow_up") {
                    Some(next) => call = next.clone(),
                    None => return text,
                }
            }
        };

        let first = read_through(true, 9).await;
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        let place = |text: &str| first.find(text).unwrap_or_else(|| panic!("{first}"));
        assert!(place("Café 0") < place("https://a.invalid"));
        assert!(place("https://a.invalid") < place("Tea 0"));

        // An agent with no tool that opens the saved copy searches again.
        changing.store(0, Ordering::SeqCst);
        assert_eq!(read_through(false, 9).await, first);
        assert!(requests.load(Ordering::SeqCst) > 2);
        server.abort();
    }

    #[tokio::test]
    async fn returns_config_error_when_unconfigured() {
        let err = unconfigured_tool()
            .execute(json!({ "query": "rust programming" }), &ctx())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("[tools.search]"), "got: {err}");
        assert_eq!(
            err.execution_uncertain().execution(),
            swage_protocol::client::conversation::ToolExecution::refused()
        );
    }

    #[tokio::test]
    async fn returns_error_for_missing_query() {
        let err = configured_tool()
            .execute(json!({}), &ctx())
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidParameters { .. }));
        assert!(err.to_string().contains("query"), "got: {err}");
    }

    #[tokio::test]
    async fn tool_metadata() {
        let tool = configured_tool();
        assert_eq!(tool.name(), "web_search");
        for args in [
            json!({"query":" "}),
            json!({"query":"x","page":0}),
            json!({"query":"x","max_results":-1}),
        ] {
            assert!(tool.validate_call(&args).is_err());
        }
        assert!(tool.description().contains("web"));
        let params = tool.parameters();
        assert!(params["properties"]["query"].is_object());
        assert!(params["properties"]["max_results"].is_object());
    }

    #[tokio::test]
    async fn search_provider_http_refusal_is_a_confirmed_failure() {
        use swage_protocol::client::conversation::ToolExecution;

        let app = axum::Router::new().route(
            "/search",
            axum::routing::get(|| async { axum::http::StatusCode::FORBIDDEN }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tool = WebSearchTool {
            max_output_bytes: 100_000,
            chosen_by: swage_config::EndpointChosenBy::Person,
            provider_config: Some(SearchProviderConfig {
                provider_type: SearchBackend::SearxNg,
                base_url: format!("http://{}", listener.local_addr().unwrap()),
            }),
        };
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let tool: std::sync::Arc<dyn Tool> = std::sync::Arc::new(tool);
        let dispatcher = crate::tool::ToolDispatcher::allow_all([tool]);
        let error = dispatcher
            .dispatch("web_search", json!({"query": "test"}), &ctx(), "agent-test")
            .await
            .unwrap_err();
        server.abort();

        assert_eq!(error.execution(), ToolExecution::failed());
        let message = swage_agent::agent::format_tool_error_for_model(&error);
        assert!(message.starts_with("Tool error: `web_search` failed:"));
        assert!(message.contains("Search provider returned HTTP 403"));
    }

    #[tokio::test]
    async fn an_agents_backend_address_reaches_no_private_peer() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use swage_protocol::client::conversation::ToolExecution;

        let requests = std::sync::Arc::new(AtomicUsize::new(0));
        let seen = requests.clone();
        let app = axum::Router::new().route(
            "/search",
            axum::routing::get(move || {
                seen.fetch_add(1, Ordering::SeqCst);
                async { axum::Json(json!({"results": []})) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        // The tool as the gateway registers it, from a configuration whose
        // record says whether an agent set the backend's address.
        let tool = |agent_set: bool| {
            let mut config = swage_config::ResolvedConfig::default();
            config.runtime.tools.search = Some(SearchProviderConfig {
                provider_type: SearchBackend::SearxNg,
                base_url: base_url.clone(),
            });
            if agent_set {
                config
                    .agent_set_endpoints
                    .agent_set(swage_config::SEARCH_ADDRESS_SETTING, base_url.clone());
            }
            WebSearchTool::for_config(&config)
        };

        let refused = tool(true)
            .execute(json!({"query": "test"}), &ctx())
            .await
            .unwrap_err();
        assert_eq!(requests.load(Ordering::SeqCst), 0, "the query was sent");
        assert!(refused.to_string().contains("set by an agent"), "{refused}");
        assert_eq!(
            refused.execution_uncertain().execution(),
            ToolExecution::refused()
        );

        tool(false)
            .execute(json!({"query": "test"}), &ctx())
            .await
            .expect("the person's local backend answers");
        server.abort();
        assert_eq!(requests.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn gracefully_fails_when_provider_unreachable() {
        let tool = WebSearchTool {
            max_output_bytes: 100_000,
            chosen_by: swage_config::EndpointChosenBy::Person,
            provider_config: Some(SearchProviderConfig {
                provider_type: SearchBackend::SearxNg,
                base_url: "http://127.0.0.1:19999".to_string(),
            }),
        };
        let err = tool
            .execute(json!({ "query": "test" }), &ctx())
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::ExecutionFailed { .. }));
    }
}
