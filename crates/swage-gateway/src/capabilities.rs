use serde::{Deserialize, Serialize};

use swage_protocol::client::host::WorkflowCapabilitiesResponse;

use crate::state::AppState;

/// The image references an adapter can put on its provider's wire. An
/// inline `data:` URL is carried as bytes by every adapter that maps image
/// parts; the difference between protocols is what they do with a reference
/// to an image held elsewhere.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImageReferences {
    /// The provider fetches an ordinary web URL itself, so any reference
    /// the client submits reaches the model.
    AnyUrl,
    /// The program takes image bytes alongside the text.
    Inline,
    /// The provider fetches nothing: a reference resolves only when the
    /// provider's own file service issued it, under this URL prefix. Any
    /// other reference is a URI the provider cannot resolve, so it is
    /// refused at admission rather than sent as an unusable reference.
    InlineOrHostedFile { file_service_prefix: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorkflowCapabilities {
    pub text: bool,
    /// The image references the adapter maps, or `None` where it maps no
    /// image parts at all. One value answers both "may a client attach an
    /// image?" and "which references survive the wire", so the vision claim
    /// and the accepted forms cannot drift apart.
    pub images: Option<ImageReferences>,
    pub embeddings: bool,
    pub image_generation: bool,
    /// The model, by its catalogue name, whose images are refused because a
    /// check of Swage's own found that it reads none.
    pub found_to_read_no_images: Option<String>,
}

impl Default for WorkflowCapabilities {
    fn default() -> Self {
        Self {
            text: true,
            images: None,
            embeddings: false,
            image_generation: false,
            found_to_read_no_images: None,
        }
    }
}

impl WorkflowCapabilities {
    /// What the adapter for a protocol actually puts on the wire. An image
    /// claim is made only where the adapter maps `ContentPart::ImageUrl`
    /// (`Protocol::carries_images`), and only for the references that
    /// adapter's provider can resolve: the intake gate refuses everything
    /// else rather than letting the adapter drop it or forward it unusable,
    /// so a claim here is a promise the adapter's message conversion keeps.
    pub fn for_protocol(protocol: swage_config::Protocol) -> Self {
        let images = protocol.carries_images().then(|| match protocol {
            swage_config::Protocol::ClaudeSubscription | swage_config::Protocol::Antigravity => {
                ImageReferences::Inline
            }
            // Gemini inlines a data URL as `inlineData`, but `fileData.fileUri`
            // addresses a resource already uploaded to the Google File API —
            // it is not a fetch instruction for an arbitrary web image.
            swage_config::Protocol::Google => ImageReferences::InlineOrHostedFile {
                file_service_prefix: swage_provider::google::FILE_SERVICE_PREFIX.to_string(),
            },
            // The other adapters' providers fetch an ordinary image URL
            // themselves.
            _ => ImageReferences::AnyUrl,
        });
        Self {
            images,
            ..Self::default()
        }
    }

    /// What a turn under `config` can be given: its adapter's ceiling,
    /// narrowed to no images where the model it is served by reads none.
    /// A configuration naming no routed model falls back to its default
    /// provider's protocol.
    pub fn for_config(config: &swage_config::ResolvedConfig) -> Self {
        let mut capabilities = Self::for_protocol(config.default_provider_protocol());
        if let Some(model) = config
            .session_model()
            .filter(|model| !model.reads_images.answer)
        {
            capabilities.images = None;
            if model.reads_images.source == swage_config::CapabilitySource::Check {
                capabilities.found_to_read_no_images = Some(model.model);
            }
        }
        capabilities
    }

    /// Why an image is refused where the model reads none, or `None` where
    /// it reads them. What Swage found for itself can be wrong, so the
    /// person is told whose finding it is and where to overrule it.
    pub fn images_refused(&self) -> Option<String> {
        if self.vision() {
            return None;
        }
        Some(match &self.found_to_read_no_images {
            Some(model) => format!(
                "the selected model does not read images: Swage found this by checking {model}. \
                 If it is wrong, open the model's row in Settings → Providers and set Reads \
                 images yourself, or press Check again"
            ),
            None => "the selected model does not read images".to_owned(),
        })
    }

    /// Whether the adapter maps image parts at all.
    pub fn vision(&self) -> bool {
        self.images.is_some()
    }

    /// Whether the adapter can put this particular image reference on the
    /// wire in a form its provider resolves.
    pub fn accepts_image_reference(&self, url: &str) -> bool {
        match &self.images {
            None => false,
            Some(ImageReferences::AnyUrl) => true,
            Some(ImageReferences::Inline) => inline_image(url).is_some(),
            Some(ImageReferences::InlineOrHostedFile {
                file_service_prefix,
            }) => inline_data(url).is_some() || url.starts_with(file_service_prefix.as_str()),
        }
    }
}

/// Split an inline base64 reference without fetching an external URL.
fn inline_data(url: &str) -> Option<(&str, &str)> {
    let (metadata, data) = url.strip_prefix("data:")?.split_once(',')?;
    let mime = metadata.strip_suffix(";base64")?;
    (!mime.is_empty() && !data.is_empty()).then_some((mime, data))
}

pub(crate) fn inline_image(url: &str) -> Option<(&str, &str)> {
    inline_data(url).filter(|(mime, _)| mime.starts_with("image/"))
}

pub async fn workflow_capabilities(state: &AppState) -> WorkflowCapabilitiesResponse {
    let voice = state.active_voice_provider().capabilities();
    let capabilities = state.default_workflow_capabilities();
    WorkflowCapabilitiesResponse {
        text: capabilities.text,
        vision: capabilities.vision(),
        embeddings: capabilities.embeddings,
        image_generation: capabilities.image_generation,
        tts: voice.synthesis,
        transcription: voice.transcription,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A vision claim is a promise the adapter keeps: only the protocols
    /// whose adapter maps `ContentPart::ImageUrl` may claim it.
    #[test]
    fn vision_is_claimed_only_where_the_adapter_maps_image_parts() {
        use swage_config::Protocol;
        for protocol in [
            Protocol::OpenAi,
            Protocol::OpenAiResponses,
            Protocol::OpenRouter,
            Protocol::Anthropic,
            Protocol::Google,
        ] {
            assert!(
                WorkflowCapabilities::for_protocol(protocol.clone()).vision(),
                "{protocol:?} maps image parts"
            );
        }
        assert!(
            !WorkflowCapabilities::for_protocol(Protocol::Codex).vision(),
            "Codex has no documented app-server image input"
        );
    }

    /// The per-model answer narrows the adapter's claim: a text-only model
    /// behind an adapter that carries images is given none.
    #[test]
    fn a_model_that_reads_no_images_narrows_the_claim() {
        use swage_config::{
            ModelCapabilitiesConfig, ModelEndpointConfig, Protocol, ProviderEndpointConfig,
            ResolvedConfig,
        };
        let config = |reads_images| {
            let mut config = ResolvedConfig::default();
            config.models.default = "m".into();
            config.models.entries.insert(
                "m".into(),
                ModelEndpointConfig {
                    provider_id: "p".into(),
                    model_id: "m".into(),
                    capabilities: ModelCapabilitiesConfig {
                        reads_images,
                        ..ModelCapabilitiesConfig::default()
                    },
                    ..ModelEndpointConfig::default()
                },
            );
            config.providers.entries.insert(
                "p".into(),
                ProviderEndpointConfig {
                    protocol: Protocol::OpenAi,
                    ..ProviderEndpointConfig::default()
                },
            );
            config
        };
        assert!(WorkflowCapabilities::for_config(&config(None)).vision());
        assert!(WorkflowCapabilities::for_config(&config(Some(true))).vision());
        assert!(!WorkflowCapabilities::for_config(&config(Some(false))).vision());
    }

    /// The claim covers the references the provider can actually resolve.
    /// Gemini fetches nothing: a `fileData.fileUri` outside the Google File
    /// API is a reference the model never resolves, so the claim excludes it.
    #[test]
    fn google_claims_only_the_references_gemini_can_resolve() {
        let google = WorkflowCapabilities::for_protocol(swage_config::Protocol::Google);

        assert!(
            google.accepts_image_reference("data:image/png;base64,cG5nLWJ5dGVz"),
            "an inline data URL travels as bytes"
        );
        assert!(
            google.accepts_image_reference(
                "https://generativelanguage.googleapis.com/v1beta/files/abc123"
            ),
            "a Google File API resource is what fileUri addresses"
        );
        assert!(
            !google.accepts_image_reference("https://example.test/cat.png"),
            "Gemini does not fetch an ordinary web image URL"
        );
        assert!(
            !google.accepts_image_reference("data:image/png,not-base64"),
            "only base64 data URLs can be inlined"
        );
    }

    /// The providers that fetch a URL themselves accept any reference.
    #[test]
    fn url_fetching_protocols_accept_any_image_reference() {
        for protocol in [
            swage_config::Protocol::OpenAi,
            swage_config::Protocol::OpenAiResponses,
            swage_config::Protocol::OpenRouter,
            swage_config::Protocol::Anthropic,
        ] {
            let capabilities = WorkflowCapabilities::for_protocol(protocol.clone());
            assert!(
                capabilities.accepts_image_reference("https://example.test/cat.png"),
                "{protocol:?} fetches an image URL itself"
            );
        }
        assert!(
            !WorkflowCapabilities::for_protocol(swage_config::Protocol::Codex)
                .accepts_image_reference("data:image/png;base64,cG5nLWJ5dGVz"),
            "a protocol that maps no image parts accepts no reference"
        );
    }
}
