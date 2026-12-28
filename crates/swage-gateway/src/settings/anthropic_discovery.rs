use std::collections::HashSet;

use serde::Deserialize;

use super::DiscoveredModel;
use crate::error::ApiError;
use swage_protocol::client::settings::{Effort, EffortCapability, ListedCapabilities};

#[derive(Deserialize)]
struct Page {
    data: Vec<Model>,
    #[serde(default)]
    has_more: bool,
    last_id: Option<String>,
}

#[derive(Deserialize)]
struct Model {
    swage: Option<serde_json::Value>,
    id: String,
    display_name: String,
    #[serde(default)]
    capabilities: serde_json::Value,
}

impl Model {
    fn listed(&self) -> ListedCapabilities {
        let supported = |path: &str| {
            self.capabilities
                .pointer(path)
                .and_then(serde_json::Value::as_bool)
        };
        // Anthropic lists each level separately. Absence of the optional
        // xhigh field is not permission to offer it.
        let disabled = supported("/thinking/types/disabled/supported");
        let named = supported("/effort/supported");
        let levels: Vec<_> = Effort::ALL
            .into_iter()
            .filter(|level| {
                named == Some(true)
                    && *level != Effort::Off
                    && supported(&format!("/effort/{}/supported", level.as_str())) == Some(true)
            })
            .collect();
        // Disabled is a separate thinking mode. It promises neither an
        // explicit On mode nor any particular depth of reasoning.
        let effort = if levels.is_empty() {
            match disabled {
                Some(true) => Some(EffortCapability::OffOnly),
                Some(false) => Some(EffortCapability::None),
                None => named.map(|_| EffortCapability::None),
            }
        } else {
            Some(EffortCapability::Levels {
                levels,
                can_disable: disabled.unwrap_or_else(|| {
                    matches!(
                        swage_config::effort_control::anthropic_effort_capability(&self.id),
                        Some(EffortCapability::Levels {
                            can_disable: true,
                            ..
                        })
                    )
                }),
            })
        };
        super::model_listing::read_swage_block(
            self.swage.as_ref(),
            [ListedCapabilities {
                name: super::model_listing::string_value(&self.display_name),
                reads_images: supported("/image_input/supported"),
                reasons: supported("/thinking/supported"),
                effort,
                ..ListedCapabilities::default()
            }],
        )
    }
}

pub(super) async fn discover_models(
    provider: &swage_config::ProviderEndpointConfig,
    api_key: Option<&str>,
    call: super::listing_call::ListingCall,
) -> Result<Vec<DiscoveredModel>, ApiError> {
    let url = super::listing_url(provider)?;

    // A redirect can carry the custom credential header to another origin.
    let client = call.client(&url, reqwest::redirect::Policy::none)?;
    let mut models = Vec::new();
    let mut cursor = None;
    let mut visited = HashSet::new();
    loop {
        let mut request = client
            .get(url.clone())
            .header("anthropic-version", "2023-06-01");
        if let Some(key) = api_key {
            request = request.header("x-api-key", super::listing_call::credential_header(key)?);
        }
        if let Some(after_id) = cursor {
            request = request.query(&[("after_id", after_id)]);
        }
        let response = call.send(request).await?;
        if !response.status().is_success() {
            return Err(call.failed_status(response, api_key.is_some()).await);
        }
        let page: Page = response
            .json()
            .await
            .map_err(|error| call.unreadable(error))?;
        models.extend(page.data.into_iter().map(|model| DiscoveredModel {
            listed: model.listed(),
            id: model.id,
        }));
        if !page.has_more {
            return Ok(models);
        }
        cursor = Some(
            page.last_id
                .filter(|id| !id.is_empty() && visited.insert(id.clone()))
                .ok_or_else(|| {
                    super::listing_call::listing_failure("Invalid Anthropic model page cursor")
                })?,
        );
    }
}

#[test]
fn anthropic_lists_each_level_and_thinking_off_separately() {
    let mut model: Model = serde_json::from_value(serde_json::json!({
        "id": "claude-opus-4-6", "display_name": "Opus",
        "capabilities": {
            "image_input": {"supported":true},
            "thinking":{"supported":true,"types":{"disabled":{"supported":false}}},
            "effort":{"supported":true,"high":{"supported":true},"max":{"supported":false}}
        }
    }))
    .unwrap();
    let listed = model.listed();
    assert_eq!(listed.reads_images, Some(true));
    assert_eq!(
        listed.effort.unwrap().levels_served_as_asked(),
        [Effort::High]
    );
    model.capabilities["thinking"]["types"]["disabled"]["supported"] = true.into();
    assert_eq!(
        model.listed().effort.unwrap().levels_served_as_asked(),
        [Effort::Off, Effort::High]
    );
    for effort in [
        serde_json::json!({"supported":false}),
        serde_json::json!({"supported":true,"unknown":{"supported":true}}),
        serde_json::Value::Null,
    ] {
        model.capabilities["effort"] = effort;
        for disabled in [true, false] {
            model.capabilities["thinking"]["types"]["disabled"]["supported"] = disabled.into();
            let listed = model.listed();
            assert_eq!(listed.reasons, Some(true));
            let control = listed.effort.unwrap();
            assert_eq!(
                control,
                if disabled {
                    EffortCapability::OffOnly
                } else {
                    EffortCapability::None
                }
            );
            let choices = control.choices();
            assert!(choices.switch_on.is_none());
            assert_eq!(choices.serves(Effort::Off), disabled);
            assert!(!choices.serves(Effort::High));
        }
    }
    model.capabilities["thinking"]["supported"] = false.into();
    model.capabilities["thinking"]["types"]["disabled"]["supported"] = true.into();
    assert_eq!(model.listed().reasons, Some(false));
    model.swage = Some(serde_json::json!({"effort":{"control":"none"}}));
    assert_eq!(model.listed().effort, Some(EffortCapability::None));
    model.swage = None;
    model.capabilities = serde_json::Value::Null;
    assert!(model.listed().effort.is_none());
}
