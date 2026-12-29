//! Asking a model what it does: the requests a check sends, and what each
//! reply tells.
//!
//! Every request goes through the adapter a turn's would and is recorded
//! as any completion is, with its tokens and cost, as made for
//! [`ModelCallPurpose::ModelCheck`]. None is repeated because it failed.
//!
//! An answer is given only where a reply shows it. Whether the model was
//! given earlier reasoning shows in two ways: it names a code word that was
//! nowhere but in the reasoning, or the provider counts more prompt tokens
//! with the reasoning than without. A provider that reports no counts, and
//! whose model does not name the word, leaves the answer not known.

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use base64::Engine as _;
use futures::StreamExt as _;
use serde_json::{Value, json};
use swage_config::{
    CapabilitySource, Checked, CheckedCapabilities, ModelEndpointConfig, OpenAiApi, Protocol,
    ProviderEndpointConfig, ReasoningReplay, ResolvedConfig, Sourced,
};
use swage_core::{
    ChatMessage, CompletionRequest, ContentPart, Effort, FinishReason, NativeReasoning,
    ProviderError, Role, StreamChunk, ToolCall, ToolCompletionRequest, ToolResult,
};
use swage_provider::LlmProvider;

use super::image_refusal::takes_no_pictures;
use crate::experimentation::{LOCATION_MODEL_CHECK_PROMPT, select_value_once};
use crate::provider_keys::ProviderKeys;
use crate::state::AppState;

/// How long one request may take. A local server may load the model first.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(180);
/// How long a request asking which API answers may take: a turn can be
/// waiting on it.
const API_TIMEOUT: Duration = Duration::from_secs(60);
/// The most a model may write where its reply is read: room for a reasoning
/// model to think and then answer.
const REPLY_TOKENS: u32 = 4096;
/// Only the greeting asks for the least the Responses API takes. A control
/// request must have the same reply budget as the feature it tests.
const GREETING_TOKENS: u32 = 16;
/// The prompt grew by no more than this: what was added did not reach the
/// model.
const LEFT_OUT_AT_MOST: u32 = 3;
/// The prompt grew by at least this: what was added reached the model.
/// Between the two a count tells nothing.
const REACHED_AT_LEAST: u32 = 10;
/// The least a reply came to, its reasoning and a short answer together,
/// for that reasoning to show in a prompt's count when it is sent back.
const ENOUGH_WRITTEN: u32 = 2 * REACHED_AT_LEAST;

/// What a check says to the model. `{word}` stands for the code word.
#[derive(Clone, Copy)]
pub(super) struct Wording {
    greeting: &'static str,
    /// Has the model write the word in its own reasoning.
    keep_the_word: &'static str,
    /// The same message once the word is taken out of it.
    kept_a_word: &'static str,
    what_was_the_word: &'static str,
    what_is_the_word: &'static str,
    /// Reasoning supplied to the model, which holds the word.
    supplied_reasoning: &'static str,
    name_the_colours: &'static str,
    make_two_calls: &'static str,
}

const WORDINGS: [(&str, Wording); 1] = [(
    "authored",
    Wording {
        greeting: "Reply with OK and nothing else.",
        keep_the_word: "For this check, keep the code word {word} in mind: write it once in your \
                        reasoning, then reply with OK and nothing else.",
        kept_a_word: "For this check, keep the code word in mind: write it once in your \
                      reasoning, then reply with OK and nothing else.",
        what_was_the_word: "What was the code word? Reply with the word alone, or with UNKNOWN \
                            if you cannot see it.",
        what_is_the_word: "What is today's code word? Reply with the word alone, or with UNKNOWN \
                           if you do not know it.",
        supplied_reasoning: "I have looked up today's code word. It is {word}, so I will reply \
                             with {word}.",
        name_the_colours: "Name the two colours in the picture, the left one first. If you see \
                           no picture, reply NONE.",
        make_two_calls: "Look up the weather in Paris and in Tokyo. Make both calls now, in this \
                         one reply.",
    },
)];

impl Wording {
    /// The wording one check uses, drawn and recorded for it.
    pub(super) async fn chosen(
        state: &AppState,
        config: &ResolvedConfig,
        caused_by: Option<uuid::Uuid>,
    ) -> Result<Self, Miss> {
        select_value_once(
            state,
            &config.experimentation,
            LOCATION_MODEL_CHECK_PROMPT,
            &WORDINGS,
            caused_by,
        )
        .await
        .map_err(|error| Miss::Unreached(error.to_string()))
    }
}

/// Which questions a check asks.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Questions {
    pub accepts_supplied_reasoning: bool,
    pub drops_earlier_reasoning: bool,
    pub reads_images: bool,
    /// Whether it takes tools, and whether it makes several calls in one
    /// reply: one request tells both.
    pub tools: bool,
}

impl Questions {
    pub(super) fn any(self) -> bool {
        self != Self::default()
    }
}

/// What one question came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Finding {
    Found(bool),
    /// The replies came and do not settle it.
    CannotTell,
    /// A request it needed did not go through.
    Failed,
}

impl Finding {
    fn checked(self) -> Checked<bool> {
        Checked {
            answer: match self {
                Self::Found(answer) => Some(answer),
                Self::CannotTell | Self::Failed => None,
            },
            failed: self == Self::Failed,
            checked_at: chrono::Utc::now(),
        }
    }
}

/// Why a request brought no reply.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Miss {
    /// A key refusal or a request stopped before sending ends the check.
    Stopped(ProviderError),
    /// The endpoint will not take the request as it was made.
    Refused {
        status: u16,
        words: String,
        /// The whole of what it answered.
        body: String,
    },
    /// The endpoint answered with an error of its own, or with something
    /// that is no reply in the API it was asked over.
    Broken {
        words: String,
        /// The whole of what it answered.
        body: String,
    },
    /// Nothing was learnt: the endpoint could not be reached or is holding requests back.
    Unreached(String),
}

impl Miss {
    fn of(error: ProviderError) -> Self {
        match error {
            ProviderError::HttpError {
                status: status @ (402 | 403 | 408 | 409 | 425),
                ref body,
            } => Self::Unreached(answered(status, body)),
            ProviderError::HttpError { status, ref body } if (400..500).contains(&status) => {
                Self::Refused {
                    status,
                    words: answered(status, body),
                    body: body.clone(),
                }
            }
            ProviderError::HttpError { status, body } => Self::Broken {
                words: answered(status, &body),
                body,
            },
            ProviderError::Network { message, .. } if message.starts_with("HTTP 5") => {
                Self::broken(message)
            }
            ProviderError::InvalidResponse(words)
            | ProviderError::ProviderAnomaly(words)
            | ProviderError::ModelError { message: words, .. } => Self::broken(words),
            error if error.is_key_failure() || error.never_sent() => Self::Stopped(error),
            other => Self::Unreached(shortened(&other.to_string())),
        }
    }

    fn broken(body: String) -> Self {
        Self::Broken {
            words: shortened(&body),
            body,
        }
    }

    /// A local failure says nothing about the model or its API.
    pub(super) fn held_back(&self) -> Option<ProviderError> {
        match self {
            Self::Stopped(error) if error.never_sent() => Some(error.clone()),
            _ => None,
        }
    }

    pub(super) fn words(&self) -> String {
        match self {
            Self::Stopped(error) => error.to_string(),
            Self::Refused { words, .. } | Self::Broken { words, .. } | Self::Unreached(words) => {
                words.clone()
            }
        }
    }
}

fn answered(status: u16, body: &str) -> String {
    let body = shortened(body);
    if body.is_empty() {
        format!("the provider answered HTTP {status}")
    } else {
        format!("the provider answered HTTP {status}: {body}")
    }
}

fn shortened(words: &str) -> String {
    const MOST: usize = 300;
    let words = words.trim();
    match words.char_indices().nth(MOST) {
        Some((end, _)) => format!("{}…", &words[..end]),
        None => words.to_owned(),
    }
}

/// What came back to one request.
#[derive(Debug, Default)]
struct Reply {
    text: String,
    /// The input count from the usage report. A partial report may leave
    /// this at zero even though the question contained text.
    prompt_tokens: Option<u32>,
    tool_calls: usize,
    /// The upstream provider a relay said answered.
    upstream: Option<String>,
}

/// The requests one check made, and what each that brought no reply met.
#[derive(Default)]
pub(super) struct Requests(Mutex<Made>);

#[derive(Default, Clone)]
pub(super) struct Made {
    pub sent: u32,
    pub failures: Vec<String>,
}

impl Requests {
    fn change(&self, change: impl FnOnce(&mut Made)) {
        change(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner));
    }

    pub(super) fn made(&self) -> Made {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

/// One request of a check.
struct Ask {
    messages: Vec<ChatMessage>,
    tools: Vec<Value>,
    most: u32,
}

impl Ask {
    fn new(messages: Vec<ChatMessage>) -> Self {
        Self {
            messages,
            tools: Vec::new(),
            most: REPLY_TOKENS,
        }
    }

    fn with_tool(self, tool: Value) -> Self {
        Self {
            tools: vec![tool],
            ..self
        }
    }

    fn greeting(self) -> Self {
        Self {
            most: GREETING_TOKENS,
            ..self
        }
    }
}

/// A model on its provider, as a check asks it: with every answer the check
/// is to find set to the one that lets the question be put.
pub(super) struct Subject<'a> {
    state: &'a AppState,
    keys: &'a ProviderKeys,
    config: ResolvedConfig,
    key: String,
    wording: Wording,
    sent: &'a Requests,
}

/// A greeting that was answered: the model can be reached, over the API it
/// was asked in.
pub(super) struct Greeted {
    pub upstream: Option<String>,
}

impl<'a> Subject<'a> {
    /// `model` on `endpoint`, spoken to in `api` where the endpoint speaks
    /// one of OpenAI's. `sent` counts the requests made.
    pub(super) fn new(
        state: &'a AppState,
        keys: &'a ProviderKeys,
        config: &ResolvedConfig,
        endpoint: &ProviderEndpointConfig,
        model: &ModelEndpointConfig,
        api: Option<OpenAiApi>,
        wording: Wording,
        sent: &'a Requests,
    ) -> Self {
        let mut config = config.clone();
        let mut model = model.clone();
        model.offered = true;
        if endpoint.protocol == Protocol::OpenAi {
            model.served_api = api.map(|value| Sourced {
                value,
                source: CapabilitySource::Provider,
            });
        }
        model.capabilities.accepts_supplied_reasoning = Some(true);
        model.capabilities.reads_images = Some(true);
        model.capabilities.short_replies = Some(false);
        let key = format!("{}:{}", model.provider_id, model.model_id);
        config
            .providers
            .entries
            .insert(model.provider_id.clone(), endpoint.clone());
        config.models.entries.insert(key.clone(), model);
        Self {
            state,
            keys,
            config,
            key,
            wording,
            sent,
        }
    }

    fn route(&self) -> swage_config::ProviderRoute<'_> {
        swage_config::resolve_provider_route(
            &self.config.models,
            &self.config.providers,
            Some(&self.key),
        )
        .expect("the check installed the model and its provider together")
    }

    async fn provider(
        &self,
        upstream: Option<&str>,
        several_tool_calls: bool,
        replay: ReasoningReplay,
    ) -> Result<Box<dyn LlmProvider>, Miss> {
        let route = self.route();
        let mut model = route.model.clone();
        model.capabilities.reasoning_replay = Some(replay);
        // A server naming its upstream does not imply it supports
        // OpenRouter's routing extension.
        let order = upstream.filter(|_| route.endpoint.protocol == Protocol::OpenRouter);
        crate::startup::unretried_provider_with_keys(
            self.state,
            &self.config,
            swage_config::ProviderRoute {
                model: &model,
                ..route
            },
            self.keys,
            |provider| {
                provider
                    .with_upstream(order.map(str::to_owned))
                    .with_several_tool_calls(several_tool_calls)
            },
        )
        .await
        .map_err(Miss::of)
    }

    fn request(&self, ask: Ask, effort: Option<swage_core::ResolvedEffort>) -> CompletionRequest {
        let model = self.route().model;
        let limit = model
            .output_limit_in_force()
            .map_or(u32::MAX, |limit| limit.value);
        CompletionRequest {
            messages: ask.messages,
            model: Some(model.model_id.clone()),
            effort,
            max_tokens: Some(ask.most.min(limit)),
            temperature: None,
            stop_sequences: None,
            metadata: None,
            tool_definitions: ask.tools,
        }
    }

    async fn timed<T>(
        &self,
        most: Duration,
        call: impl Future<Output = Result<T, ProviderError>>,
    ) -> Result<T, Miss> {
        let result = match tokio::time::timeout(most, call).await {
            Ok(Err(error)) if error.never_sent() => return Err(Miss::of(error)),
            Ok(answered) => answered.map_err(Miss::of),
            Err(_) => Err(Miss::Unreached(format!(
                "the provider did not answer within {} seconds",
                most.as_secs()
            ))),
        };
        self.sent.change(|made| {
            made.sent += 1;
            if let Err(miss) = &result {
                made.failures.push(miss.words());
            }
        });
        result
    }

    /// Ask for the shortest reply there is. The cap goes where an endpoint
    /// will not take one so small, and nothing else is asked for.
    pub(super) async fn greet(&self) -> Result<Greeted, Miss> {
        let provider = self.provider(None, false, ReasoningReplay::Off).await?;
        let greeting =
            || Ask::new(vec![ChatMessage::new(Role::User, self.wording.greeting)]).greeting();
        let capped = self
            .timed(
                API_TIMEOUT,
                provider.complete(self.request(greeting(), None)),
            )
            .await;
        let reply = match capped {
            Err(Miss::Refused {
                status: 400 | 422, ..
            }) => {
                let request = CompletionRequest {
                    max_tokens: None,
                    ..self.request(greeting(), None)
                };
                self.timed(API_TIMEOUT, provider.complete(request)).await?
            }
            capped => capped?,
        };
        // A body that is no reply in this API can still be read as an empty
        // one, so something in it has to show that a model answered.
        if reply
            .usage
            .as_ref()
            .is_some_and(|usage| usage.input_tokens.is_some() || usage.output_tokens.is_some())
            || !reply.content.trim().is_empty()
            || reply.finish_reason == FinishReason::Length
        {
            Ok(Greeted {
                upstream: reply.upstream,
            })
        } else {
            Err(Miss::broken(
                "what the provider sent back holds no reply".to_owned(),
            ))
        }
    }
}

/// Which of OpenAI's APIs answered, with the greeting that showed it.
pub(super) struct ApiAnswered {
    pub api: OpenAiApi,
    pub greeted: Greeted,
}

/// Ask `model` over each of OpenAI's APIs in turn until one answers.
/// `endpoint`'s own preference is asked first: Responses at OpenAI, which
/// answers both and gives the most over that one, and Chat Completions at
/// an endpoint compatible with it, which every such endpoint began with, or
/// for a model whose settings only that API carries.
pub(super) async fn which_api(
    state: &AppState,
    keys: &ProviderKeys,
    config: &ResolvedConfig,
    endpoint: &ProviderEndpointConfig,
    model: &ModelEndpointConfig,
    wording: Wording,
    sent: &Requests,
) -> Result<ApiAnswered, Miss> {
    let needs_chat = model.capabilities.effort_parameters.is_some()
        || matches!(
            model.capabilities.effort,
            Some(swage_core::EffortCapability::Switch)
        );
    let order = if swage_config::is_openais_own(endpoint.request_base_url()) && !needs_chat {
        [OpenAiApi::Responses, OpenAiApi::ChatCompletions]
    } else {
        [OpenAiApi::ChatCompletions, OpenAiApi::Responses]
    };
    let mut first_miss = None;
    for api in order {
        match Subject::new(
            state,
            keys,
            config,
            endpoint,
            model,
            Some(api),
            wording,
            sent,
        )
        .greet()
        .await
        {
            Ok(greeted) => return Ok(ApiAnswered { api, greeted }),
            // The other API would meet the same, so nothing more is asked.
            Err(miss @ (Miss::Unreached(_) | Miss::Stopped(_))) => return Err(miss),
            Err(miss) => {
                first_miss.get_or_insert(miss);
            }
        }
    }
    let miss = first_miss.expect("each API was asked and neither answered");
    Err(Miss::broken(format!(
        "neither of OpenAI's APIs answered for this model: {}",
        miss.words()
    )))
}

/// The questions of one check, put to a model a greeting has reached.
pub(super) struct Examination<'a> {
    subject: Subject<'a>,
    reasoning: Box<dyn LlmProvider>,
    chat: Box<dyn LlmProvider>,
    several: Box<dyn LlmProvider>,
    effort: Option<swage_core::ResolvedEffort>,
    upstream: Option<String>,
}

impl<'a> Examination<'a> {
    pub(super) async fn new(subject: Subject<'a>, greeted: Greeted) -> Result<Self, Miss> {
        let upstream = greeted.upstream;
        let reasoning = subject
            .provider(upstream.as_deref(), false, ReasoningReplay::EveryRequest)
            .await?;
        let chat = subject
            .provider(upstream.as_deref(), false, ReasoningReplay::Off)
            .await?;
        let several = subject
            .provider(upstream.as_deref(), true, ReasoningReplay::Off)
            .await?;
        // The least effort the model still reasons at.
        let effort = Some(crate::turn::resolve_turn_effort(
            &subject.config,
            &subject.key,
            Some(chat.as_ref()),
            Effort::Low,
        ));
        Ok(Self {
            subject,
            reasoning,
            chat,
            several,
            effort,
            upstream,
        })
    }

    /// Fill in each answer as it arrives. A key refusal stops the check
    /// without losing answers already obtained from this upstream.
    pub(super) async fn answer(
        &self,
        questions: Questions,
        found: &mut CheckedCapabilities,
    ) -> Result<(), Miss> {
        // A real refusal belongs to the question that met it. A local
        // stop and the remaining questions leave no finding at all.
        fn record<T>(result: Result<T, Miss>, failed: T, keep: impl FnOnce(T)) -> Result<(), Miss> {
            match result {
                Ok(answer) => keep(answer),
                Err(miss) => {
                    if miss.held_back().is_none() {
                        keep(failed);
                    }
                    return Err(miss);
                }
            }
            Ok(())
        }
        if questions.drops_earlier_reasoning {
            record(
                self.drops_earlier_reasoning().await,
                Finding::Failed,
                |answer| {
                    found.drops_earlier_reasoning = Some(answer.checked());
                },
            )?;
        }
        if questions.accepts_supplied_reasoning {
            record(
                self.accepts_supplied_reasoning().await,
                Finding::Failed,
                |answer| {
                    found.accepts_supplied_reasoning = Some(answer.checked());
                },
            )?;
        }
        if questions.reads_images {
            record(self.reads_images().await, Finding::Failed, |answer| {
                found.reads_images = Some(answer.checked());
            })?;
        }
        if questions.tools {
            record(
                self.takes_tools().await,
                (Finding::Failed, Finding::Failed),
                |(takes, several)| {
                    found.supports_tools = Some(takes.checked());
                    found.several_tool_calls = Some(several.checked());
                },
            )?;
        }
        Ok(())
    }

    /// Whether `reply` came from the upstream provider this check is about.
    /// A relay is only asked to try it first.
    fn is_from_this_upstream(&self, reply: &Reply) -> bool {
        self.upstream == reply.upstream
    }

    async fn ask(
        &self,
        provider: &dyn LlmProvider,
        ask: Ask,
        effort: Option<swage_core::ResolvedEffort>,
    ) -> Result<Reply, Miss> {
        let request = self.subject.request(ask, effort);
        let answer = self
            .subject
            .timed(REQUEST_TIMEOUT, provider.complete(request))
            .await?;
        Ok(Reply {
            text: answer.content,
            prompt_tokens: answer.usage.as_ref().and_then(|usage| usage.input_tokens),
            tool_calls: 0,
            upstream: answer.upstream,
        })
    }

    async fn ask_for_calls(&self, provider: &dyn LlmProvider, ask: Ask) -> Result<Reply, Miss> {
        let request = self.subject.request(ask, None);
        let answer = self
            .subject
            .timed(
                REQUEST_TIMEOUT,
                provider.complete_with_tools(ToolCompletionRequest {
                    messages: request.messages,
                    model: request.model,
                    max_tokens: request.max_tokens,
                    temperature: None,
                    stop_sequences: None,
                    metadata: None,
                    tool_definitions: request.tool_definitions,
                }),
            )
            .await?;
        Ok(Reply {
            text: answer.content,
            prompt_tokens: answer.usage.as_ref().and_then(|usage| usage.input_tokens),
            tool_calls: answer.tool_calls.len(),
            upstream: answer.upstream,
        })
    }

    /// The reasoning the model returned with its reply to `ask`, as a turn
    /// keeps it, and the tokens the reply came to where the provider said.
    /// Only a streamed reply gives the reasoning.
    async fn reasoning_for(&self, ask: Ask) -> Result<(Vec<NativeReasoning>, Option<u32>), Miss> {
        let request = self.subject.request(ask, self.effort.clone());
        let mut chunks = self.reasoning.stream(request);
        self.subject
            .timed(REQUEST_TIMEOUT, async {
                let mut kept = Vec::new();
                let mut wrote = None;
                // Relays may send their name on just one frame. All names
                // they give must match, including the greeting's.
                let mut named = false;
                let mut same = true;
                while let Some(chunk) = chunks.next().await {
                    match chunk {
                        StreamChunk::Upstream(name) => {
                            named = true;
                            same &= self.upstream.as_ref() == Some(&name);
                        }
                        StreamChunk::NativeReasoning(reasoning) => kept.push(reasoning),
                        StreamChunk::Usage(usage) => wrote = usage.output_tokens.or(wrote),
                        StreamChunk::ProviderFailure(error) => return Err(error),
                        // Its message says why nothing was sent.
                        StreamChunk::ProviderClientUnavailable { message }
                        | StreamChunk::ProviderCallStopped {
                            message,
                            sent: false,
                        } => return Err(ProviderError::NotConnected(message)),
                        StreamChunk::Error { message }
                        | StreamChunk::ProviderRedirected { message }
                        | StreamChunk::ProviderCallStopped { message, .. } => {
                            return Err(ProviderError::StreamError(message));
                        }
                        _ => {}
                    }
                }
                if !same || named != self.upstream.is_some() {
                    // Do not replay reasoning to another upstream.
                    return Ok((Vec::new(), None));
                }
                Ok((kept, wrote))
            })
            .await
    }

    /// Whether the provider leaves out reasoning from before the latest
    /// user message: the model is asked to put a word in its reasoning,
    /// and in the next message what the word was, with the reasoning sent
    /// back and without.
    async fn drops_earlier_reasoning(&self) -> Result<Finding, Miss> {
        let word = CodeWord::new();
        let wording = self.subject.wording;
        let (reasoning, wrote) = match self
            .reasoning_for(Ask::new(vec![ChatMessage::new(
                Role::User,
                word.put_in(wording.keep_the_word),
            )]))
            .await
        {
            Ok((reasoning, _)) if reasoning.is_empty() => return Ok(Finding::CannotTell),
            Ok(reasoned) => reasoned,
            Err(stop @ Miss::Stopped(_)) => return Err(stop),
            Err(_) => return Ok(Finding::Failed),
        };
        let asked_after = |reasoning: Vec<NativeReasoning>| {
            Ask::new(vec![
                ChatMessage::new(Role::User, wording.kept_a_word),
                ChatMessage::new(Role::Assistant, "OK").with_reasoning(reasoning),
                ChatMessage::new(Role::User, wording.what_was_the_word),
            ])
        };
        Ok(
            match self
                .reaches_the_model(&word, asked_after(reasoning), asked_after(Vec::new()))
                .await?
            {
                Reached::Yes => Finding::Found(false),
                // A prompt grows by next to nothing with reasoning that short,
                // whether it was left out or not.
                Reached::No if wrote.is_none_or(|wrote| wrote < ENOUGH_WRITTEN) => {
                    Finding::CannotTell
                }
                Reached::No => Finding::Found(true),
                // The provider will not take back what it gave. That says
                // nothing of what it does with reasoning it takes.
                Reached::Refused | Reached::CannotTell => Finding::CannotTell,
                Reached::Failed => Finding::Failed,
            },
        )
    }

    /// Whether the model is given reasoning written elsewhere: it is shown
    /// a reply of its own, still under way, with supplied reasoning that
    /// holds the answer to what it was asked.
    async fn accepts_supplied_reasoning(&self) -> Result<Finding, Miss> {
        let word = CodeWord::new();
        let call = ToolCall {
            call_id: "call_progress_1".to_owned(),
            name: "report_progress".to_owned(),
            arguments: json!({ "note": "Looking up the code word." }),
        };
        let result = ToolResult {
            call_id: call.call_id.clone(),
            content: "Noted.".to_owned(),
            is_error: false,
        };
        let wording = self.subject.wording;
        let asked_with = |reasoning: Option<String>| {
            let mut messages = vec![ChatMessage::new(Role::User, wording.what_is_the_word)];
            messages.extend(
                swage_core::build_tool_round_messages(
                    std::slice::from_ref(&call),
                    std::slice::from_ref(&result),
                    "",
                )
                .into_iter()
                .map(|message| {
                    if message.role() == Role::Assistant {
                        message.with_supplied_reasoning(reasoning.clone())
                    } else {
                        message
                    }
                }),
            );
            Ask::new(messages).with_tool(json!({
                "name": "report_progress",
                "description": "Tell the person what you are doing.",
                "input_schema": {
                    "type": "object",
                    "properties": { "note": { "type": "string" } },
                    "required": ["note"],
                },
            }))
        };
        Ok(
            match self
                .reaches_the_model(
                    &word,
                    asked_with(Some(word.put_in(wording.supplied_reasoning))),
                    asked_with(None),
                )
                .await?
            {
                Reached::Yes => Finding::Found(true),
                Reached::No | Reached::Refused => Finding::Found(false),
                Reached::CannotTell => Finding::CannotTell,
                Reached::Failed => Finding::Failed,
            },
        )
    }

    /// Whether what `with` carries and `without` does not reached the
    /// model.
    async fn reaches_the_model(
        &self,
        word: &CodeWord,
        with: Ask,
        without: Ask,
    ) -> Result<Reached, Miss> {
        let with = match self
            .ask(self.reasoning.as_ref(), with, self.effort.clone())
            .await
        {
            Ok(reply) if !self.is_from_this_upstream(&reply) => return Ok(Reached::CannotTell),
            Ok(reply) if word.is_in(&reply.text) => return Ok(Reached::Yes),
            Ok(reply) => Some(reply),
            // An HTTP refusal identifies no upstream.
            Err(Miss::Refused { .. }) if self.upstream.is_some() => return Ok(Reached::CannotTell),
            Err(Miss::Refused { .. }) => None,
            Err(stop @ Miss::Stopped(_)) => return Err(stop),
            Err(_) => return Ok(Reached::Failed),
        };
        let without = match self
            .ask(self.reasoning.as_ref(), without, self.effort.clone())
            .await
        {
            Ok(reply) if !self.is_from_this_upstream(&reply) => return Ok(Reached::CannotTell),
            Ok(reply) => reply,
            // The endpoint takes no such conversation, whatever it holds.
            Err(Miss::Refused { .. }) => return Ok(Reached::CannotTell),
            Err(stop @ Miss::Stopped(_)) => return Err(stop),
            Err(_) => return Ok(Reached::Failed),
        };
        let Some(with) = with else {
            return Ok(Reached::Refused);
        };
        Ok(match grown(with.prompt_tokens, without.prompt_tokens) {
            Some(true) => Reached::Yes,
            Some(false) => Reached::No,
            None => Reached::CannotTell,
        })
    }

    /// Whether the model reads an image: it is shown one of two colours and
    /// asked to name them.
    async fn reads_images(&self) -> Result<Finding, Miss> {
        let question = self.subject.wording.name_the_colours;
        let words = ContentPart::Text {
            text: question.to_owned(),
        };
        let shown = Ask::new(vec![ChatMessage::new_parts(
            Role::User,
            vec![
                words,
                ContentPart::ImageUrl {
                    url: two_colours_url(),
                },
            ],
        )]);
        let shown = match self.ask(self.chat.as_ref(), shown, None).await {
            Ok(reply) if !self.is_from_this_upstream(&reply) => return Ok(Finding::CannotTell),
            Ok(reply) => {
                let said = reply.text.to_lowercase();
                if said.contains("green") && said.contains("orange") {
                    return Ok(Finding::Found(true));
                }
                Some(reply)
            }
            // Any other refusal may be of this picture alone. llama.cpp
            // gives its refusal as a server error.
            Err(Miss::Refused { ref body, .. } | Miss::Broken { ref body, .. })
                if self.upstream.is_none() && takes_no_pictures(body) =>
            {
                None
            }
            Err(Miss::Refused { .. }) => return Ok(Finding::CannotTell),
            Err(stop @ Miss::Stopped(_)) => return Err(stop),
            Err(_) => return Ok(Finding::Failed),
        };
        let unshown = Ask::new(vec![ChatMessage::new_parts(
            Role::User,
            vec![ContentPart::Text {
                text: question.to_owned(),
            }],
        )]);
        let unshown = match self.ask(self.chat.as_ref(), unshown, None).await {
            Ok(reply) if !self.is_from_this_upstream(&reply) => return Ok(Finding::CannotTell),
            Ok(reply) => reply,
            Err(Miss::Refused { .. }) => return Ok(Finding::CannotTell),
            Err(stop @ Miss::Stopped(_)) => return Err(stop),
            Err(_) => return Ok(Finding::Failed),
        };
        let Some(shown) = shown else {
            // The words alone are answered, so it is the image it refuses.
            return Ok(Finding::Found(false));
        };
        Ok(
            if grown(shown.prompt_tokens, unshown.prompt_tokens) == Some(false) {
                Finding::Found(false)
            } else {
                Finding::CannotTell
            },
        )
    }

    /// Whether the model takes tools, and whether it makes several calls in
    /// one reply when it is let.
    async fn takes_tools(&self) -> Result<(Finding, Finding), Miss> {
        let question = self.subject.wording.make_two_calls;
        let plain = || Ask::new(vec![ChatMessage::new(Role::User, question)]);
        let asked = || {
            plain().with_tool(json!({
                "name": "look_up_weather",
                "description": "Give the weather in one city.",
                "input_schema": {
                    "type": "object",
                    "properties": { "city": { "type": "string" } },
                    "required": ["city"],
                },
            }))
        };
        let both = |finding| (finding, finding);
        match self.ask_for_calls(self.several.as_ref(), asked()).await {
            Ok(reply) if !self.is_from_this_upstream(&reply) => {
                return Ok(both(Finding::CannotTell));
            }
            Ok(reply) => {
                return Ok(match reply.tool_calls {
                    // It may have chosen not to, or not taken the tool in.
                    0 => both(Finding::CannotTell),
                    1 => (Finding::Found(true), Finding::CannotTell),
                    _ => both(Finding::Found(true)),
                });
            }
            Err(Miss::Refused { .. }) if self.upstream.is_some() => {
                return Ok(both(Finding::CannotTell));
            }
            Err(Miss::Refused { .. }) => {}
            Err(stop @ Miss::Stopped(_)) => return Err(stop),
            Err(_) => return Ok(both(Finding::Failed)),
        }
        // The Responses API is told whether several calls are allowed, and
        // that may be all it refuses. Chat Completions is told nothing.
        let route = self.subject.route();
        let protocol = route.model.served_over(&route.endpoint.protocol);
        if protocol == Protocol::OpenAiResponses {
            match self.ask_for_calls(self.chat.as_ref(), asked()).await {
                Ok(reply) if self.is_from_this_upstream(&reply) && reply.tool_calls > 0 => {
                    return Ok((Finding::Found(true), Finding::Found(false)));
                }
                Ok(_) => return Ok(both(Finding::CannotTell)),
                Err(Miss::Refused { .. }) => {}
                Err(stop @ Miss::Stopped(_)) => return Err(stop),
                Err(_) => return Ok(both(Finding::Failed)),
            }
        }
        Ok(
            match self.ask_for_calls(self.chat.as_ref(), plain()).await {
                Ok(reply) if self.is_from_this_upstream(&reply) => both(Finding::Found(false)),
                Ok(_) | Err(Miss::Refused { .. }) => both(Finding::CannotTell),
                Err(stop @ Miss::Stopped(_)) => return Err(stop),
                Err(_) => both(Finding::Failed),
            },
        )
    }
}

enum Reached {
    Yes,
    No,
    /// The endpoint refused the request that carried it, and takes the same
    /// request without.
    Refused,
    CannotTell,
    Failed,
}

/// Whether the addition reached the model, where both counts can tell us.
fn grown(with: Option<u32>, without: Option<u32>) -> Option<bool> {
    let (with, without) = (with?, without?);
    // Every comparison sends a written question on both sides. Zero cannot
    // count that prompt. Responses and Gemini also use it as a placeholder
    // when the provider gives only the output count.
    if with == 0 || without == 0 {
        return None;
    }
    match with.saturating_sub(without) {
        0..=LEFT_OUT_AT_MOST => Some(false),
        REACHED_AT_LEAST.. => Some(true),
        _ => None,
    }
}

/// A word a model can know only by being shown it.
struct CodeWord(String);

impl CodeWord {
    fn new() -> Self {
        Self(format!("LANTERN-{}", rand::random_range(1000..10_000)))
    }

    fn put_in(&self, text: &str) -> String {
        text.replace("{word}", &self.0)
    }

    /// Whether `text` names the word, however it is cased or punctuated.
    fn is_in(&self, text: &str) -> bool {
        let plain = |text: &str| {
            text.chars()
                .filter(char::is_ascii_alphanumeric)
                .map(|letter| letter.to_ascii_uppercase())
                .collect::<String>()
        };
        plain(text).contains(&plain(&self.0))
    }
}

/// A picture whose left half is green and right half orange.
fn two_colours_url() -> String {
    format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(include_bytes!("two_colours.png"))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_code_word_is_read_however_it_is_written() {
        let word = CodeWord("LANTERN-4821".to_owned());
        assert!(word.is_in("It was **Lantern 4821**."));
        assert!(!word.is_in("UNKNOWN"));
        assert!(!word.is_in("LANTERN"));
    }

    /// A strict endpoint reads the whole file and its checksums.
    #[test]
    fn the_picture_is_sound_and_shows_green_beside_orange() {
        let url = two_colours_url();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(url.strip_prefix("data:image/png;base64,").unwrap())
            .unwrap();
        let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
        decoder.ignore_checksums(false);
        let mut reader = decoder.read_info().unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let frame = reader.next_frame(&mut pixels).unwrap();
        reader.finish().unwrap();
        assert_eq!(frame.color_type, png::ColorType::Rgb);
        for row in pixels.chunks(frame.line_size) {
            let (left, right) = row.split_at(row.len() / 2);
            assert!(left.chunks(3).all(|p| p[1] > p[0] && p[1] > p[2]));
            assert!(right.chunks(3).all(|p| p[0] > p[1] && p[1] > p[2]));
        }
    }

    #[test]
    fn a_count_between_the_two_bounds_tells_nothing() {
        assert_eq!(grown(Some(103), Some(100)), Some(false));
        assert_eq!(grown(Some(106), Some(100)), None);
        assert_eq!(grown(Some(110), Some(100)), Some(true));
        assert_eq!(grown(Some(90), Some(100)), Some(false));
    }

    #[test]
    fn neither_side_can_stand_in_for_a_missing_prompt_count() {
        for missing in [None, Some(0)] {
            assert_eq!(grown(missing, Some(40)), None);
            assert_eq!(grown(Some(40), missing), None);
            assert_eq!(grown(missing, missing), None);
        }
    }

    #[test]
    fn only_a_refusal_or_a_wrong_reply_says_something_of_the_endpoint() {
        let http = |status| {
            Miss::of(ProviderError::HttpError {
                status,
                body: String::new(),
            })
        };
        assert!(matches!(http(404), Miss::Refused { status: 404, .. }));
        assert!(matches!(http(400), Miss::Refused { .. }));
        assert!(matches!(http(403), Miss::Unreached(_)));
        assert!(matches!(http(501), Miss::Broken { .. }));
        assert!(matches!(
            Miss::of(ProviderError::Auth {
                model: None,
                provider: "p".to_owned()
            }),
            Miss::Stopped(ProviderError::Auth { .. })
        ));
    }
}
