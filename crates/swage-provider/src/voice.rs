//! Voice provider abstraction for speech-to-text and text-to-speech.
//!
//! Keeps audio support behind one runtime boundary so the gateway and clients
//! do not need provider-specific branching.

use std::sync::RwLock;

use async_trait::async_trait;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use swage_core::ProviderError;

use swage_config::MaskedString;

use crate::provider::ProviderConfig;

/// Declares which voice features a configured runtime can actually use.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceCapabilities {
    pub transcription: bool,
    pub synthesis: bool,
    pub default_voice: Option<String>,
    #[serde(default)]
    pub supported_voices: Vec<String>,
    /// Why transcription or synthesis is unavailable. `None` when both are available.
    #[serde(default)]
    pub unavailable_reason: Option<String>,
}

impl VoiceCapabilities {
    pub fn unsupported(reason: impl Into<String>) -> Self {
        Self {
            transcription: false,
            synthesis: false,
            default_voice: None,
            supported_voices: Vec::new(),
            unavailable_reason: Some(reason.into()),
        }
    }
}

/// Request payload for speech-to-text.
#[derive(Debug, Clone)]
pub struct TranscriptionRequest {
    pub audio_bytes: Vec<u8>,
    pub mime_type: String,
}

/// Result of speech-to-text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptionResponse {
    pub text: String,
}

/// Request payload for text-to-speech.
#[derive(Debug, Clone)]
pub struct SpeechRequest {
    pub text: String,
    pub voice: Option<String>,
    pub format: Option<String>,
}

/// Result of text-to-speech.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpeechResponse {
    pub audio_bytes: Vec<u8>,
    pub mime_type: String,
    pub voice: String,
}

#[async_trait]
pub trait VoiceProvider: Send + Sync {
    fn capabilities(&self) -> VoiceCapabilities;

    async fn transcribe(
        &self,
        request: TranscriptionRequest,
    ) -> Result<TranscriptionResponse, ProviderError>;

    async fn synthesise(&self, request: SpeechRequest) -> Result<SpeechResponse, ProviderError>;
}

/// Default runtime when no configured provider exposes voice features.
pub struct UnsupportedVoiceProvider {
    reason: String,
}

impl UnsupportedVoiceProvider {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
        }
    }
}

#[async_trait]
impl VoiceProvider for UnsupportedVoiceProvider {
    fn capabilities(&self) -> VoiceCapabilities {
        VoiceCapabilities::unsupported(self.reason.clone())
    }

    async fn transcribe(
        &self,
        _request: TranscriptionRequest,
    ) -> Result<TranscriptionResponse, ProviderError> {
        Err(ProviderError::InvalidRequest {
            message: self.reason.clone(),
        })
    }

    async fn synthesise(&self, _request: SpeechRequest) -> Result<SpeechResponse, ProviderError> {
        Err(ProviderError::InvalidRequest {
            message: self.reason.clone(),
        })
    }
}

/// The models an endpoint serves for each audio API. Voice never borrows the
/// chat model: an unset id leaves that capability unavailable.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VoiceModelRoutes {
    pub transcription_model: Option<String>,
    pub speech_model: Option<String>,
}

/// OpenAI-compatible voice provider.
///
/// Uses the standard `/audio/transcriptions` and `/audio/speech` endpoints,
/// requesting each with the model its route names.
pub struct OpenAiVoiceProvider {
    api_key: Option<MaskedString>,
    base_url: String,
    /// The provider by its configured id, as the call wrapper is told it.
    provider: String,
    call_wrapper: Option<std::sync::Arc<dyn crate::call_wrapper::CallWrapper>>,
    routes: VoiceModelRoutes,
    speech_status: RwLock<SpeechStatus>,
}

enum SpeechStatus {
    Unverified,
    Available,
    Failed(String),
}

impl OpenAiVoiceProvider {
    /// Builds the provider from an endpoint's credentials and base URL plus
    /// the audio model routes. The endpoint config's chat model is not used.
    pub fn new(endpoint: ProviderConfig, routes: VoiceModelRoutes) -> Self {
        Self {
            provider: endpoint.provider_id_or(VOICE_ADAPTER).to_owned(),
            call_wrapper: endpoint.call_wrapper().cloned(),
            api_key: endpoint.api_key,
            base_url: endpoint.base_url,
            routes,
            speech_status: RwLock::new(SpeechStatus::Unverified),
        }
    }

    fn unavailable_reason(&self) -> Option<String> {
        let unset: Vec<&str> = [
            ("transcription_model", &self.routes.transcription_model),
            ("speech_model", &self.routes.speech_model),
        ]
        .into_iter()
        .filter(|(_, model)| model.is_none())
        .map(|(key, _)| key)
        .collect();
        if unset.is_empty() {
            return None;
        }
        Some(format!(
            "set {} in the [voice] settings to a model the default provider serves",
            unset
                .iter()
                .map(|key| format!("`{key}`"))
                .collect::<Vec<_>>()
                .join(" and ")
        ))
    }

    fn route_model<'a>(&self, model: &'a Option<String>) -> Result<&'a str, ProviderError> {
        model
            .as_deref()
            .ok_or_else(|| ProviderError::InvalidRequest {
                message: self
                    .unavailable_reason()
                    .unwrap_or_else(|| "voice model is not configured".to_string()),
            })
    }

    fn http_client(&self) -> Result<reqwest::Client, ProviderError> {
        crate::http::build_provider_client(
            &self.provider,
            &self.base_url,
            self.call_wrapper.as_ref(),
            std::convert::identity,
            reqwest::redirect::Policy::default,
        )
    }

    /// Send `request` through what stands around the provider's calls.
    async fn send(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, ProviderError> {
        crate::call_wrapper::send(
            swage_protocol::plugin::provider_call::ProviderCallPurpose::Speech,
            self.call_wrapper.as_ref(),
            &self.provider,
            &self.base_url,
            request,
        )
        .await
        .map_err(|error| match error {
            crate::call_wrapper::SendError::Transport(error) => ProviderError::Network {
                provider: self.provider.clone(),
                message: error.to_string(),
            },
            crate::call_wrapper::SendError::Connection(error) => ProviderError::Network {
                provider: self.provider.clone(),
                message: error.to_string(),
            },
            stopped => stopped.into(),
        })
    }

    fn auth_headers(&self) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(ref key) = self.api_key
            && let Ok(value) = HeaderValue::from_str(&format!("Bearer {}", key.expose_secret()))
        {
            headers.insert(AUTHORIZATION, value);
        }
        headers
    }

    async fn request_speech(
        &self,
        model: &str,
        request: SpeechRequest,
    ) -> Result<SpeechResponse, ProviderError> {
        let voice = request.voice.unwrap_or_else(|| {
            self.capabilities()
                .default_voice
                .unwrap_or_else(|| "alloy".into())
        });
        let format = request.format.unwrap_or_else(|| "wav".to_string());
        let mime_type = match format.as_str() {
            "mp3" => "audio/mpeg",
            "flac" => "audio/flac",
            "opus" => "audio/ogg",
            _ => "audio/wav",
        }
        .to_string();

        let request = self
            .http_client()?
            .post(format!(
                "{}/audio/speech",
                self.base_url.trim_end_matches('/')
            ))
            .headers({
                let mut headers = self.auth_headers();
                headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
                headers
            })
            .json(&serde_json::json!({
                "model": model,
                "input": request.text,
                "voice": voice,
                "response_format": format,
            }));
        let response = self.send(request).await?;

        let status = response.status();
        if !status.is_success() {
            let (body, read_error) = crate::http::read_failure_body(response).await;
            if let Some(error) = read_error {
                return Err(read_failure(error, &self.base_url));
            }
            return Err(ProviderError::HttpError {
                status: status.as_u16(),
                body: crate::call_wrapper::mask_address_credentials(&body, &self.base_url),
            });
        }

        let bytes = response
            .bytes()
            .await
            .map_err(|error| read_failure(error, &self.base_url))?;

        Ok(SpeechResponse {
            audio_bytes: bytes.to_vec(),
            mime_type,
            voice,
        })
    }

    fn supported_voices() -> Vec<String> {
        [
            "alloy", "ash", "ballad", "coral", "echo", "fable", "nova", "onyx", "sage", "shimmer",
        ]
        .into_iter()
        .map(str::to_string)
        .collect()
    }
}

/// The adapter's name, where the provider's configuration gives no id.
const VOICE_ADAPTER: &str = "openai-voice";

/// A reply that could not be read: stopped by what stands around the call,
/// or not what the endpoint should have sent.
fn read_failure(error: reqwest::Error, address: &str) -> ProviderError {
    crate::http::body_read_failure(error, address, ProviderError::InvalidResponse)
}

/// The transcription request's `multipart/form-data` body, held whole in
/// memory so that what stands around the call can be handed it, and its
/// `Content-Type`.
fn transcription_form(
    model: &str,
    mime_type: &str,
    audio: &[u8],
) -> Result<(HeaderValue, Vec<u8>), ProviderError> {
    let invalid_mime = || ProviderError::InvalidRequest {
        message: format!("invalid audio mime type: {mime_type}"),
    };
    let media_type: mime_guess::Mime = mime_type.parse().map_err(|_| invalid_mime())?;
    if media_type.subtype().as_str().is_empty() || HeaderValue::from_str(mime_type).is_err() {
        return Err(invalid_mime());
    }
    let boundary = format!("swage-{}", uuid::Uuid::new_v4().simple());
    let mut body = Vec::with_capacity(audio.len() + model.len() + 512);
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"input-audio\"\r\nContent-Type: {mime_type}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(audio);
    body.extend_from_slice(
        format!(
            "\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{model}\r\n--{boundary}--\r\n"
        )
        .as_bytes(),
    );
    let content_type = HeaderValue::from_str(&format!("multipart/form-data; boundary={boundary}"))
        .map_err(|_| invalid_mime())?;
    Ok((content_type, body))
}

#[derive(Deserialize)]
struct OpenAiTranscriptionResponse {
    text: String,
}

#[async_trait]
impl VoiceProvider for OpenAiVoiceProvider {
    fn capabilities(&self) -> VoiceCapabilities {
        let speech_status = self.speech_status.read().unwrap_or_else(|e| e.into_inner());
        VoiceCapabilities {
            transcription: self.routes.transcription_model.is_some(),
            synthesis: self.routes.speech_model.is_some()
                && matches!(*speech_status, SpeechStatus::Available),
            default_voice: Some("alloy".to_string()),
            supported_voices: Self::supported_voices(),
            unavailable_reason: match (&self.routes.speech_model, &*speech_status) {
                (Some(model), SpeechStatus::Unverified) => Some(format!(
                    "speech model `{model}` has not been checked. Check the Speech model in Voice settings"
                )),
                (_, SpeechStatus::Failed(reason)) => Some(reason.clone()),
                _ => self.unavailable_reason(),
            },
        }
    }

    async fn transcribe(
        &self,
        request: TranscriptionRequest,
    ) -> Result<TranscriptionResponse, ProviderError> {
        let model = self.route_model(&self.routes.transcription_model)?;
        let (content_type, form) =
            transcription_form(model, &request.mime_type, &request.audio_bytes)?;
        let request = self
            .http_client()?
            .post(format!(
                "{}/audio/transcriptions",
                self.base_url.trim_end_matches('/')
            ))
            .headers(self.auth_headers())
            .header(CONTENT_TYPE, content_type)
            .body(form);
        let response = self.send(request).await?;

        let status = response.status();
        if !status.is_success() {
            let body = crate::http::failure_text(response, &self.base_url).await?;
            return Err(ProviderError::HttpError {
                status: status.as_u16(),
                body,
            });
        }

        let parsed: OpenAiTranscriptionResponse =
            crate::http::reply_json(response, &self.base_url, ProviderError::InvalidResponse)
                .await?;
        Ok(TranscriptionResponse { text: parsed.text })
    }

    async fn synthesise(&self, request: SpeechRequest) -> Result<SpeechResponse, ProviderError> {
        let model = self.route_model(&self.routes.speech_model)?;
        let result = self.request_speech(model, request).await;
        let mut status = self
            .speech_status
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *status = match &result {
            Ok(_) => SpeechStatus::Available,
            Err(error) => SpeechStatus::Failed(error.to_string()),
        };
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsupported_capabilities_are_empty() {
        let provider = UnsupportedVoiceProvider::new("voice is unavailable");
        let capabilities = provider.capabilities();
        assert!(!capabilities.transcription);
        assert!(!capabilities.synthesis);
        assert!(capabilities.supported_voices.is_empty());
    }

    /// The chat model the endpoint config carries; no audio request may use it.
    const CHAT_MODEL: &str = "chat-model-not-for-audio";

    fn routed(base_url: &str, routes: VoiceModelRoutes) -> OpenAiVoiceProvider {
        OpenAiVoiceProvider::new(ProviderConfig::new("key", CHAT_MODEL, base_url), routes)
    }

    fn both_routes() -> VoiceModelRoutes {
        VoiceModelRoutes {
            transcription_model: Some("whisper-route".into()),
            speech_model: Some("speech-route".into()),
        }
    }

    /// Serve scripted responses and capture each complete HTTP request.
    async fn capture_requests(
        responses: Vec<(u16, &'static str)>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        capture_http_responses(responses.into_iter().map(|(status, body)| {
            format!(
                "HTTP/1.1 {status} Response\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
        }).collect()).await
    }

    async fn capture_http_responses(
        responses: Vec<String>,
    ) -> (String, tokio::task::JoinHandle<Vec<String>>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            let mut requests = Vec::new();
            for response in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut received = Vec::new();
                let mut buffer = [0u8; 4096];
                loop {
                    let read = socket.read(&mut buffer).await.unwrap();
                    assert!(
                        read > 0,
                        "request must be complete before the socket closes"
                    );
                    received.extend_from_slice(&buffer[..read]);
                    let text = String::from_utf8_lossy(&received);
                    if let Some(header_end) = text.find("\r\n\r\n") {
                        let length = text[..header_end]
                            .lines()
                            .find_map(|line| {
                                line.to_ascii_lowercase()
                                    .strip_prefix("content-length:")
                                    .map(|value| value.trim().parse::<usize>().unwrap())
                            })
                            .unwrap_or(0);
                        if received.len() >= header_end + 4 + length {
                            break;
                        }
                    }
                }
                socket.write_all(response.as_bytes()).await.unwrap();
                requests.push(String::from_utf8(received).unwrap());
            }
            requests
        });
        (base_url, handle)
    }

    #[test]
    fn rejects_an_audio_media_type_without_a_subtype() {
        assert!(matches!(
            transcription_form("listen", "audio/", b"RIFF"),
            Err(ProviderError::InvalidRequest { .. })
        ));
    }

    #[tokio::test]
    async fn transcription_requests_the_configured_transcription_model() {
        let (base_url, captured) = capture_requests(vec![(200, r#"{"text":"hello"}"#)]).await;
        let response = routed(&base_url, both_routes())
            .transcribe(TranscriptionRequest {
                audio_bytes: b"RIFF".to_vec(),
                mime_type: "audio/wav".into(),
            })
            .await
            .unwrap();
        assert_eq!(response.text, "hello");

        let request = captured.await.unwrap().pop().unwrap();
        assert!(request.starts_with("POST /audio/transcriptions "));
        assert!(
            request.contains("name=\"model\"\r\n\r\nwhisper-route\r\n"),
            "multipart model field must carry the transcription route: {request}"
        );
        assert!(!request.contains(CHAT_MODEL), "{request}");
    }

    #[tokio::test]
    async fn synthesis_requests_the_configured_speech_model() {
        let (base_url, captured) = capture_requests(vec![(200, "RIFFAUDIO")]).await;
        routed(&base_url, both_routes())
            .synthesise(SpeechRequest {
                text: "hi".into(),
                voice: None,
                format: None,
            })
            .await
            .unwrap();

        let request = captured.await.unwrap().pop().unwrap();
        assert!(request.starts_with("POST /audio/speech "));
        let body: serde_json::Value =
            serde_json::from_str(request.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body["model"], "speech-route");
        assert!(!request.contains(CHAT_MODEL), "{request}");
    }

    #[tokio::test]
    async fn an_unset_route_is_unavailable_and_names_the_setting() {
        let provider = routed(
            "http://127.0.0.1:9",
            VoiceModelRoutes {
                transcription_model: Some("whisper-route".into()),
                speech_model: None,
            },
        );
        let capabilities = provider.capabilities();
        assert!(capabilities.transcription);
        assert!(!capabilities.synthesis);
        let reason = capabilities.unavailable_reason.unwrap();
        assert!(
            reason.contains("speech_model") && reason.contains("[voice]"),
            "{reason}"
        );
        assert!(!reason.contains("transcription_model"), "{reason}");

        let error = provider
            .synthesise(SpeechRequest {
                text: "hi".into(),
                voice: None,
                format: None,
            })
            .await
            .unwrap_err();
        assert!(error.to_string().contains("speech_model"), "{error}");
    }

    #[test]
    fn openai_voice_provider_reports_speech_as_unverified_until_requested() {
        let provider = routed("https://api.openai.com/v1", both_routes());
        let capabilities = provider.capabilities();
        assert!(capabilities.transcription);
        assert!(!capabilities.synthesis);
        assert!(
            capabilities
                .unavailable_reason
                .as_deref()
                .unwrap()
                .contains("has not been checked")
        );
        assert_eq!(capabilities.default_voice.as_deref(), Some("alloy"));
        assert!(
            capabilities
                .supported_voices
                .iter()
                .any(|voice| voice == "nova")
        );
    }

    fn speech_request() -> SpeechRequest {
        SpeechRequest {
            text: "hello".into(),
            voice: None,
            format: None,
        }
    }

    #[tokio::test]
    async fn unreadable_speech_responses_fail_shared_status_and_allow_recovery() {
        for status in [200, 400, 404, 500] {
            let (url, captured) = capture_http_responses(vec![
                "HTTP/1.1 200 OK\r\ncontent-length: 5\r\nconnection: close\r\n\r\naudio".into(),
                format!("HTTP/1.1 {status} Response\r\ncontent-length: 100\r\nconnection: close\r\n\r\nshort"),
                "HTTP/1.1 200 OK\r\ncontent-length: 5\r\nconnection: close\r\n\r\naudio".into(),
            ]).await;
            let provider = routed(&url, both_routes());
            provider.synthesise(speech_request()).await.unwrap();
            let error = provider.synthesise(speech_request()).await.unwrap_err();
            assert!(
                matches!(error, ProviderError::InvalidResponse(_)),
                "HTTP {status}: {error}"
            );
            let capabilities = provider.capabilities();
            assert!(!capabilities.synthesis);
            assert!(
                capabilities
                    .unavailable_reason
                    .unwrap()
                    .contains(&error.to_string())
            );
            provider.synthesise(speech_request()).await.unwrap();
            assert!(provider.capabilities().synthesis);
            assert_eq!(provider.capabilities().unavailable_reason, None);
            assert_eq!(captured.await.unwrap().len(), 3);
        }
    }

    #[tokio::test]
    async fn unreachable_speech_route_fails_shared_status() {
        for before in [None, Some((200, "audio")), Some((401, "original failure"))] {
            let (url, stopped) = capture_requests(before.into_iter().collect()).await;
            let provider = routed(&url, both_routes());
            if let Some((status, _)) = before {
                assert_eq!(
                    provider.synthesise(speech_request()).await.is_ok(),
                    status == 200
                );
            }
            stopped.await.unwrap();
            let error = provider.synthesise(speech_request()).await.unwrap_err();
            assert!(matches!(error, ProviderError::Network { .. }));
            let capabilities = provider.capabilities();
            assert!(!capabilities.synthesis);
            assert!(
                capabilities
                    .unavailable_reason
                    .unwrap()
                    .contains(&error.to_string())
            );
        }
    }
}
