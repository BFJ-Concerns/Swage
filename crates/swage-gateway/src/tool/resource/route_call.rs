//! One operation, sent to its route's handler inside the process.
//!
//! [`request`] makes the request the screen would send for the operation
//! from the call's arguments, and [`send`] gives it to the handler through
//! `crate::server::agent_router` with the calling agent attached, then
//! reads the answer back as the tool's result or its error.

use axum::{
    body::Body,
    http::{Extensions, Method as HttpMethod, Request, header},
};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Map, Value, json};
use swage_core::ToolError;
use swage_protocol::client::error::ApiErrorBody;
use swage_protocol::client::routes::{Method, Route};
use tower::ServiceExt;

use crate::config_change::AgentCaller;
use crate::state::AppState;

/// The request for `route` with the call's `path` and `query` values and
/// `body`. An error says what the call must change, for the model to read.
pub(super) fn request(
    route: &Route,
    path: &Map<String, Value>,
    query: &Map<String, Value>,
    body: Option<&Value>,
) -> Result<Request<Body>, String> {
    let operation = route.operation_id;
    let mut uri = route.path.to_owned();
    for parameter in &route.path_parameters {
        let value = path
            .get(parameter.name)
            .and_then(scalar_text)
            .ok_or_else(|| format!("`{operation}` needs `{}` in `path`.", parameter.name))?;
        uri = uri.replace(
            &format!("{{{}}}", parameter.name),
            &utf8_percent_encode(&value, NON_ALPHANUMERIC).to_string(),
        );
    }
    if let Some(unknown) = path.keys().find(|name| {
        !route
            .path_parameters
            .iter()
            .any(|parameter| parameter.name == name.as_str())
    }) {
        return Err(format!("`{operation}` takes no `{unknown}` in `path`."));
    }

    let mut pairs = url::form_urlencoded::Serializer::new(String::new());
    for parameter in &route.query_parameters {
        let supplied = query.get(&parameter.name).filter(|value| !value.is_null());
        match supplied.and_then(scalar_text) {
            Some(value) => {
                pairs.append_pair(&parameter.name, &value);
            }
            None if parameter.required || supplied.is_some() => {
                return Err(format!(
                    "`{operation}` needs `{}` in `query`.",
                    parameter.name
                ));
            }
            None => {}
        }
    }
    if let Some(unknown) = query.keys().find(|name| {
        !route
            .query_parameters
            .iter()
            .any(|parameter| parameter.name == **name)
    }) {
        return Err(format!("`{operation}` takes no `{unknown}` in `query`."));
    }
    let pairs = pairs.finish();
    if !pairs.is_empty() {
        uri.push('?');
        uri.push_str(&pairs);
    }

    let builder = Request::builder()
        .method(match route.method {
            Method::Get => HttpMethod::GET,
            Method::Post => HttpMethod::POST,
            Method::Put => HttpMethod::PUT,
            Method::Delete => HttpMethod::DELETE,
        })
        .uri(uri);
    let request = match (body, route.request.is_some()) {
        (Some(_), false) => return Err(format!("`{operation}` takes no `body`.")),
        (None, true) if !route.request_optional => {
            return Err(format!(
                "`{operation}` needs a `body`. Call it with `explain` set to true for the body's schema."
            ));
        }
        (Some(body), true) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string())),
        (None, _) => builder.body(Body::empty()),
    };
    request.map_err(|error| format!("`{operation}` could not be addressed: {error}"))
}

/// A path or query value as the text a URL carries. A null counts as left
/// out; a list or an object is no such value.
fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        Value::Null | Value::Array(_) | Value::Object(_) => None,
    }
}

/// Give `request` to its handler on `caller`'s behalf and read the answer.
///
/// On success keep the handler's response extensions beside its JSON (or
/// `status` alone for an empty body) for the tool's reading of the answer.
/// A failure carries the wire contract's error body, and is
/// reported as every configuration tool reports its service's failure
/// (`crate::tool::configuration_failure`).
pub(super) async fn send(
    tool: &'static str,
    state: &AppState,
    caller: AgentCaller,
    mut request: Request<Body>,
) -> Result<(Value, Extensions), ToolError> {
    let unread = |detail: String| ToolError::ExecutionFailed {
        name: tool.to_owned(),
        message: format!(
            "The operation answered, but its answer could not be read ({detail}). Read the item again before repeating a change."
        ),
    };
    request.extensions_mut().insert(caller);
    let response = match crate::server::agent_router(state.clone())
        .oneshot(request)
        .await
    {
        Ok(response) => response,
        Err(never) => match never {},
    };
    let (parts, body) = response.into_parts();
    let status = parts.status;
    let bytes = axum::body::to_bytes(body, usize::MAX)
        .await
        .map_err(|error| unread(error.to_string()))?;
    if status.is_success() {
        let value = if bytes.is_empty() {
            json!({ "status": "done" })
        } else {
            serde_json::from_slice(&bytes).map_err(|error| unread(error.to_string()))?
        };
        return Ok((value, parts.extensions));
    }
    let failure: ApiErrorBody =
        serde_json::from_slice(&bytes).map_err(|_| unread(format!("HTTP {status}")))?;
    Err(crate::tool::configuration_failure(
        tool,
        failure.code,
        failure.message,
    ))
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use swage_protocol::client::routes::routes;

    use super::*;

    fn route(operation: &str) -> Route {
        routes()
            .into_iter()
            .find(|route| route.operation_id == operation)
            .expect("the operation is in the manifest")
    }

    fn object(value: Value) -> Map<String, Value> {
        value.as_object().expect("an object").clone()
    }

    #[test]
    fn a_request_is_the_one_the_screen_sends_for_the_route() {
        let request = request(
            &route("revoke_secret"),
            &object(json!({ "id": 3 })),
            &Map::new(),
            None,
        )
        .expect("the call is complete");

        assert_eq!(request.method(), HttpMethod::POST);
        assert_eq!(request.uri().to_string(), "/api/secrets/3/revoke");
        assert!(request.headers().get(header::CONTENT_TYPE).is_none());
    }

    #[test]
    fn a_path_value_cannot_reach_another_route() {
        let request = request(
            &route("get_turn_graph_revision"),
            &object(json!({ "revision": "1/activate" })),
            &Map::new(),
            None,
        )
        .expect("the call is complete");

        assert_eq!(
            request.uri().to_string(),
            "/api/turn-graph/revisions/1%2Factivate"
        );
    }

    #[test]
    fn an_incomplete_call_is_told_what_it_lacks() {
        let empty = Map::new();
        let cases = [
            (
                request(&route("get_turn_graph_revision"), &empty, &empty, None),
                "needs `revision` in `path`",
            ),
            (
                request(
                    &route("get_turn_graph"),
                    &object(json!({ "revision": 1 })),
                    &empty,
                    None,
                ),
                "takes no `revision` in `path`",
            ),
            (
                request(&route("propose_turn_graph"), &empty, &empty, None),
                "needs a `body`",
            ),
            (
                request(&route("get_turn_graph"), &empty, &empty, Some(&json!({}))),
                "takes no `body`",
            ),
        ];
        for (result, expected) in cases {
            let message = result.expect_err("the call is incomplete");
            assert!(message.contains(expected), "{message}");
        }
    }
}
