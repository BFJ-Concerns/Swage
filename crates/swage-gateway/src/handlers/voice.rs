//! Voice (`/api/voice`): what the runtime supports, transcribing audio and
//! synthesising speech.

use axum::extract::State;

use crate::{
    error::{ApiError, Json},
    state::AppState,
    voice::{
        SynthesiseSpeechRequest, SynthesiseSpeechResponse, TranscribeAudioRequest,
        TranscribeAudioResponse, VoiceCapabilitiesResponse,
    },
};

/// `GET /api/voice/capabilities` — inspect voice support for the current runtime.
pub async fn voice_capabilities(State(state): State<AppState>) -> Json<VoiceCapabilitiesResponse> {
    Json(crate::voice::voice_capabilities(&state).await)
}

/// `POST /api/voice/transcriptions` — turn uploaded audio bytes into text.
pub async fn transcribe_audio(
    State(state): State<AppState>,
    Json(request): Json<TranscribeAudioRequest>,
) -> Result<Json<TranscribeAudioResponse>, ApiError> {
    Ok(Json(crate::voice::transcribe_audio(&state, request).await?))
}

/// `POST /api/voice/speech` — synthesise speech audio from assistant text.
pub async fn synthesise_speech(
    State(state): State<AppState>,
    Json(request): Json<SynthesiseSpeechRequest>,
) -> Result<Json<SynthesiseSpeechResponse>, ApiError> {
    Ok(Json(
        crate::voice::synthesise_speech(&state, request).await?,
    ))
}
