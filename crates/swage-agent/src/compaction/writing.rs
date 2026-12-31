//! All writing goes through the turn's captured step. Reduce consecutive
//! portions in order if either a transcript or the set of original summaries
//! is too long for the writer. Never replace the stored originals with these
//! intermediate results.

use super::{Agent, AgentError, ChatMessage, CompletionRequest, SuccessionCall, succession};
use swage_context::succession::SuccessionError;
use swage_context::tokeniser::{TiktokenTokeniser, Tokeniser};
use swage_protocol::client::context::SuccessionStage;

pub(super) struct Writer<'a> {
    agent: &'a Agent,
    model: Option<&'a str>,
    focus: Option<&'a str>,
    instructions: &'static str,
    codec: TiktokenTokeniser,
    calls: Vec<SuccessionCall>,
    /// The request being answered, on record even if nothing answers it.
    asking: Option<SuccessionCall>,
}

impl<'a> Writer<'a> {
    pub async fn new(
        agent: &'a Agent,
        model: Option<&'a str>,
        focus: Option<&'a str>,
    ) -> Result<Self, AgentError> {
        let instructions = match agent.compaction_summariser.as_deref() {
            Some(step) => step
                .instructions()
                .await
                .map_err(AgentError::RequiredStepFailed)?,
            None => succession::SUMMARY_INSTRUCTIONS,
        };
        Ok(Self {
            agent,
            model,
            focus,
            instructions,
            codec: TiktokenTokeniser::new(model.unwrap_or_else(|| agent.provider.model_id())),
            calls: Vec::new(),
            asking: None,
        })
    }

    pub fn take_calls(&mut self) -> Vec<SuccessionCall> {
        self.calls.extend(self.asking.take());
        std::mem::take(&mut self.calls)
    }

    pub async fn stretch(
        &mut self,
        source: &[ChatMessage],
        carried: &[ChatMessage],
    ) -> Result<String, AgentError> {
        let transcript = succession::transcript(source);
        self.write(&transcript, carried).await
    }

    pub async fn account<'s>(
        &mut self,
        summaries: impl Iterator<Item = &'s str>,
    ) -> Result<String, AgentError> {
        let summaries = summaries.collect::<Vec<_>>();
        self.write(&summaries.join("\n\n"), &[]).await
    }

    fn request(&self, body: &str, carried: &[ChatMessage]) -> CompletionRequest {
        // The existing summary instructions and envelope also serve the
        // synthesis until it has its own wording.
        let mut request = succession::summary_request_for_text(
            self.instructions,
            carried,
            body,
            self.focus,
            self.model,
        );
        let allowance = (self.agent.config.planning_window() / 12).clamp(1, 4096) as u32;
        // The turn leaves an adapter-supplied limit implicit. A summary
        // names its own allowance, so apply that limit here too.
        let limit = self.agent.config.max_tokens.or_else(|| {
            let provider = &self.agent.provider;
            provider.output_limit(self.model.unwrap_or_else(|| provider.model_id()))
        });
        request.max_tokens = Some(limit.map_or(allowance, |tokens| tokens.min(allowance)));
        request
    }

    async fn write(&mut self, text: &str, carried: &[ChatMessage]) -> Result<String, AgentError> {
        let window = self.agent.config.planning_window() as usize;
        let room = |carried: &[ChatMessage]| {
            let request = self.request("", carried);
            window.saturating_sub(
                self.codec.count_messages(&request.messages)
                    + request.max_tokens.unwrap_or_default() as usize
                    + window / 10,
            )
        };
        // Standing material is an aid to avoiding repetition. It must
        // never crowd out the transcript itself.
        let carried = if room(carried) < window / 2 {
            &[][..]
        } else {
            carried
        };
        let budget = room(carried);
        if budget < 2 || text.trim().is_empty() {
            return Err(AgentError::CompactionFailed(
                "There is no room for the summary request on this model.".into(),
            ));
        }
        let mut source = text.to_owned();
        loop {
            let mut remaining = source.as_str();
            let mut answers = Vec::new();
            while !remaining.is_empty() {
                let (part, rest) = portion(remaining, budget, &self.codec)?;
                let request = self.request(part, carried);
                // Whether the answer kept to its allowance is the model's to
                // say, and a cut one never gets this far: another count of
                // the same text can come out well above the model's own.
                let answer = self.ask(request).await?;
                if answer.trim().is_empty() {
                    return Err(AgentError::CompactionFailed(
                        "The summary was empty.".into(),
                    ));
                }
                answers.push(answer);
                remaining = rest;
            }
            let combined = answers.join("\n\n");
            if self.codec.count_text(&combined) >= self.codec.count_text(&source) {
                return Err(AgentError::CompactionFailed(
                    "The summary did not shorten the conversation.".into(),
                ));
            }
            if answers.len() == 1 {
                return Ok(combined);
            }
            source = combined;
        }
    }

    async fn ask(&mut self, request: CompletionRequest) -> Result<String, AgentError> {
        self.asking = Some(SuccessionCall {
            stage: SuccessionStage::Summary,
            model: request
                .model
                .clone()
                .unwrap_or_else(|| self.agent.provider.model_id().to_owned()),
            input_tokens: None,
            output_tokens: None,
            cost: None,
            report: None,
            failure_reason: Some("The turn ended before this was answered.".into()),
            request: Some(succession::summary_request_record(&request)),
            response: None,
            provider_stop_reason: None,
            duration_ms: None,
        });
        let text = if let Some(step) = self.agent.compaction_summariser.as_deref() {
            let answer = match step.summarise(request).await {
                Ok(answer) => answer,
                Err(error) => {
                    if let Some(call) = &mut self.asking {
                        call.failure_reason = Some(error.to_string());
                    }
                    return Err(error.into());
                }
            };
            self.asking = None;
            self.calls.extend(answer.calls);
            if let Some(reason) = step.required_step_failure() {
                return Err(AgentError::RequiredStepFailed(reason.to_owned()));
            }
            answer.summary.map_err(AgentError::CompactionFailed)?
        } else {
            let answer = succession::complete_summary(
                self.agent.provider.as_ref(),
                request,
                &mut self.calls,
            )
            .await;
            self.asking = None;
            match answer {
                Ok(text) => text,
                Err(SuccessionError::Provider(error)) if error.is_key_failure() => {
                    return Err(error.into());
                }
                Err(error) => return Err(AgentError::CompactionFailed(error.to_string())),
            }
        };
        Ok(self.agent.scan_output(text.trim()))
    }
}

/// Prefer a complete entry. A single large entry can itself span requests.
/// Bound the text tokenised at each probe, including for a large old store.
fn portion<'a>(
    text: &'a str,
    budget: usize,
    codec: &dyn Tokeniser,
) -> Result<(&'a str, &'a str), AgentError> {
    let mut end = text.floor_char_boundary(text.len().min(budget.saturating_mul(8)));
    loop {
        let tokens = codec.count_text(&text[..end]);
        if tokens <= budget {
            break;
        }
        end = text.floor_char_boundary((end * budget / tokens).min(end - 1));
    }
    if end == 0 {
        return Err(AgentError::CompactionFailed(
            "A message cannot fit in the summary request.".into(),
        ));
    }
    if end < text.len()
        && let Some(split) = text[..end].rfind("\n\n")
        && split > end / 2
    {
        end = split + 2;
    }
    Ok(text.split_at(end))
}
