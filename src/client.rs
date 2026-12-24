use std::env;
use std::time::Instant;

use crate::config::{ExperimentConfig, RetentionConfig, TargetConfig};
use crate::contracts::{
    milliseconds, EngineTimings, FailureKind, RequestFailure, RequestObservation, RetainedText,
    TokenUsage, MOCK_MARKER_HEADER, PROFILER_VERSION,
};
use crate::error::ProfilerError;
use crate::http::{Endpoint, Exchange, Timeouts};
use crate::json::Json;
use crate::reasoning::{ReasoningSeparator, ReasoningTags, SeparatedText};
use crate::sse::SseDecoder;

const STREAM_TERMINATOR: &str = "[DONE]";

#[derive(Debug)]
pub struct InferenceClient {
    endpoint: Endpoint,
    target: TargetConfig,
    reasoning: ReasoningTags,
    timeouts: Timeouts,
    retention: RetentionConfig,
    credential: Credential,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RequestShape {
    pub completion_budget: u32,
    pub streaming: bool,
}

impl InferenceClient {
    pub fn new(config: &ExperimentConfig) -> Result<Self, ProfilerError> {
        let endpoint =
            Endpoint::parse(&config.target.base_url).map_err(ProfilerError::Configuration)?;
        Ok(InferenceClient {
            endpoint,
            target: config.target.clone(),
            reasoning: config.reasoning.clone(),
            timeouts: config.timeouts.clone(),
            retention: config.retention.clone(),
            credential: Credential::load(config.target.api_key_env.as_deref())?,
        })
    }

    pub fn execute(&self, prompt: &str, shape: RequestShape) -> RequestObservation {
        let message = self.request_message(prompt, shape);
        let mut recorder = Recorder::new(self.reasoning.clone(), self.retention.clone());
        let outcome = self.exchange(&message, shape.streaming, &mut recorder);
        recorder.conclude(outcome, prompt)
    }

    fn request_message(&self, prompt: &str, shape: RequestShape) -> String {
        let mut body = self.target.extra_body.clone();
        let message = Json::object(vec![("role", "user".into()), ("content", prompt.into())]);
        body.insert("model".to_string(), self.target.model.as_str().into());
        body.insert("messages".to_string(), Json::Array(vec![message]));
        body.insert("stream".to_string(), shape.streaming.into());
        body.insert(
            self.target.completion_limit_field.clone(),
            shape.completion_budget.into(),
        );
        if shape.streaming {
            let options = Json::object(vec![("include_usage", true.into())]);
            body.insert("stream_options".to_string(), options);
        }
        let document = Json::Object(body).to_string();
        let accept = if shape.streaming {
            "text/event-stream"
        } else {
            "application/json"
        };
        let headers = [
            format!("POST {}/chat/completions HTTP/1.1", self.endpoint.path),
            format!("Host: {}", self.endpoint.authority),
            format!("User-Agent: inference-profiler/{PROFILER_VERSION}"),
            format!("Accept: {accept}"),
            "Content-Type: application/json".to_string(),
            format!("Content-Length: {}", document.len()),
            "Connection: close".to_string(),
        ];
        format!(
            "{}\r\n{}\r\n{document}",
            headers.join("\r\n"),
            self.credential.header_line()
        )
    }

    fn exchange(
        &self,
        message: &str,
        streaming: bool,
        recorder: &mut Recorder,
    ) -> Result<(), RequestFailure> {
        let mut exchange = Exchange::connect(&self.endpoint, &self.timeouts, recorder.started)?;
        recorder.observation.connect_ms = Some(recorder.elapsed_ms());
        exchange.send(message)?;
        let head = exchange.read_head()?;
        let Some(status) = head.status() else {
            return Err(RequestFailure::new(
                FailureKind::Protocol,
                "invalid status line",
            ));
        };
        recorder.observation.http_status = Some(status);
        recorder.observation.simulated_endpoint = head.header(MOCK_MARKER_HEADER).is_some();
        if status != 200 {
            return Err(RequestFailure::new(
                FailureKind::HttpStatus,
                &format!("status {status}"),
            ));
        }
        if streaming {
            let event_stream = head
                .header("content-type")
                .is_some_and(|kind| kind.starts_with("text/event-stream"));
            if !event_stream {
                return Err(malformed("streaming response is not an event stream"));
            }
            consume_stream(&mut exchange, recorder)
        } else {
            consume_document(&mut exchange, recorder)
        }
    }
}

fn consume_stream(exchange: &mut Exchange, recorder: &mut Recorder) -> Result<(), RequestFailure> {
    let mut decoder = SseDecoder::default();
    while let Some(fragment) = exchange.next_fragment()? {
        let arrival_ms = recorder.elapsed_ms();
        for event in decoder.push(&fragment).map_err(malformed)? {
            if event == STREAM_TERMINATOR {
                recorder.flush(arrival_ms);
                return Ok(());
            }
            let Ok(payload) = Json::parse(&event) else {
                return Err(malformed("stream event is not valid JSON"));
            };
            recorder.absorb(&payload, "delta", arrival_ms)?;
        }
    }
    recorder.flush(recorder.elapsed_ms());
    if recorder.observation.finish_reason.is_some() && !decoder.has_partial_event() {
        Ok(())
    } else {
        Err(RequestFailure::new(
            FailureKind::InterruptedStream,
            "stream ended before completion",
        ))
    }
}

fn consume_document(
    exchange: &mut Exchange,
    recorder: &mut Recorder,
) -> Result<(), RequestFailure> {
    let document = exchange.read_document()?;
    let arrival_ms = recorder.elapsed_ms();
    let Ok(text) = String::from_utf8(document) else {
        return Err(malformed("response body is not UTF-8"));
    };
    let Ok(payload) = Json::parse(&text) else {
        return Err(malformed("response body is not valid JSON"));
    };
    recorder.absorb(&payload, "message", arrival_ms)?;
    recorder.flush(arrival_ms);
    recorder.discard_token_arrivals();
    if recorder.saw_choice {
        Ok(())
    } else {
        Err(malformed("response contains no choices"))
    }
}

struct Credential {
    secret: Option<String>,
}

impl Credential {
    fn load(variable: Option<&str>) -> Result<Self, ProfilerError> {
        let Some(name) = variable else {
            return Ok(Credential { secret: None });
        };
        let Ok(secret) = env::var(name) else {
            return Err(ProfilerError::Configuration(format!(
                "environment variable {name} is not set to valid text"
            )));
        };
        if secret.is_empty() || !secret.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err(ProfilerError::Configuration(format!(
                "environment variable {name} is not a valid bearer token"
            )));
        }
        Ok(Credential {
            secret: Some(secret),
        })
    }

    fn header_line(&self) -> String {
        match &self.secret {
            Some(secret) => format!("Authorization: Bearer {secret}\r\n"),
            None => String::new(),
        }
    }
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(if self.secret.is_some() {
            "Credential(redacted)"
        } else {
            "Credential(absent)"
        })
    }
}

struct Recorder {
    started: Instant,
    separator: ReasoningSeparator,
    retention: RetentionConfig,
    observation: RequestObservation,
    visible_text: String,
    reasoning_text: String,
    first_token_ms: Option<f64>,
    last_token_ms: Option<f64>,
    saw_choice: bool,
}

impl Recorder {
    fn new(tags: ReasoningTags, retention: RetentionConfig) -> Self {
        Recorder {
            started: Instant::now(),
            separator: ReasoningSeparator::new(tags),
            retention,
            observation: RequestObservation::default(),
            visible_text: String::new(),
            reasoning_text: String::new(),
            first_token_ms: None,
            last_token_ms: None,
            saw_choice: false,
        }
    }

    fn elapsed_ms(&self) -> f64 {
        milliseconds(self.started.elapsed())
    }

    fn absorb(
        &mut self,
        payload: &Json,
        member: &str,
        arrival_ms: f64,
    ) -> Result<(), RequestFailure> {
        if payload.as_object().is_none() {
            return Err(malformed("payload is not an object"));
        }
        if payload
            .get("error")
            .is_some_and(|error| *error != Json::Null)
        {
            return Err(RequestFailure::new(
                FailureKind::ApiError,
                "server reported an error object",
            ));
        }
        let choice = payload
            .get("choices")
            .and_then(Json::as_array)
            .and_then(|choices| choices.first());
        if let Some(choice) = choice {
            self.saw_choice = true;
            if let Some(message) = choice.get(member) {
                self.absorb_message(message, arrival_ms);
            }
            if let Some(reason) = choice.get("finish_reason").and_then(Json::as_str) {
                self.observation.finish_reason = Some(known_finish_reason(reason).to_string());
            }
        }
        absorb_usage(payload, &mut self.observation.usage);
        absorb_timings(payload, &mut self.observation.timings);
        Ok(())
    }

    fn absorb_message(&mut self, message: &Json, arrival_ms: f64) {
        let content = nonempty_text(message, "content");
        let reasoning = nonempty_text(message, "reasoning_content")
            .or_else(|| nonempty_text(message, "reasoning"));
        if content.is_none() && reasoning.is_none() {
            return;
        }
        if self.first_token_ms.is_none() {
            self.first_token_ms = Some(arrival_ms);
        }
        self.last_token_ms = Some(arrival_ms);
        self.record_reasoning(reasoning.unwrap_or(""));
        let separated = self.separator.push(content.unwrap_or(""));
        self.record_separated(&separated, arrival_ms);
    }

    fn flush(&mut self, arrival_ms: f64) {
        let separated = self.separator.finish();
        self.record_separated(&separated, arrival_ms);
    }

    fn record_separated(&mut self, separated: &SeparatedText, arrival_ms: f64) {
        if separated.reclassify_visible {
            self.observation.reasoning_characters += self.observation.visible_characters;
            self.observation.visible_characters = 0;
            self.observation.ttft_visible_ms = None;
            let misplaced = std::mem::take(&mut self.visible_text);
            self.reasoning_text.push_str(&misplaced);
        }
        self.record_reasoning(&separated.reasoning);
        self.observation.visible_characters += character_count(&separated.visible);
        if self.retention.visible_text || self.retention.reasoning_text {
            self.visible_text.push_str(&separated.visible);
        }
        let renders = separated
            .visible
            .chars()
            .any(|symbol| !symbol.is_whitespace());
        if renders && self.observation.ttft_visible_ms.is_none() {
            self.observation.ttft_visible_ms = Some(arrival_ms);
        }
    }

    fn record_reasoning(&mut self, text: &str) {
        self.observation.reasoning_characters += character_count(text);
        if self.retention.reasoning_text {
            self.reasoning_text.push_str(text);
        }
    }

    fn discard_token_arrivals(&mut self) {
        self.first_token_ms = None;
        self.last_token_ms = None;
        self.observation.ttft_visible_ms = None;
    }

    fn conclude(mut self, outcome: Result<(), RequestFailure>, prompt: &str) -> RequestObservation {
        self.observation.end_to_end_ms = self.elapsed_ms();
        self.observation.failure = outcome.err();
        self.observation.ttft_any_ms = self.first_token_ms;
        self.observation.observed_decode_tokens_per_second = observed_decode_rate(
            self.observation.usage.completion_tokens,
            self.first_token_ms,
            self.last_token_ms,
        );
        self.observation.retained = RetainedText {
            prompt: self.retention.prompt_text.then(|| prompt.to_string()),
            visible: self.retention.visible_text.then_some(self.visible_text),
            reasoning: self.retention.reasoning_text.then_some(self.reasoning_text),
        };
        self.observation
    }
}

fn observed_decode_rate(
    completion_tokens: Option<u64>,
    first_token_ms: Option<f64>,
    last_token_ms: Option<f64>,
) -> Option<f64> {
    let intervals = completion_tokens?.checked_sub(1)?;
    let elapsed_ms = last_token_ms? - first_token_ms?;
    (intervals > 0 && elapsed_ms > 0.0).then(|| intervals as f64 * 1000.0 / elapsed_ms)
}

fn absorb_usage(payload: &Json, usage: &mut TokenUsage) {
    let cached = unsigned_at(
        payload,
        &["usage", "prompt_tokens_details", "cached_tokens"],
    )
    .or_else(|| unsigned_at(payload, &["timings", "cache_n"]));
    let reasoning = unsigned_at(
        payload,
        &["usage", "completion_tokens_details", "reasoning_tokens"],
    );
    usage.prompt_tokens = unsigned_at(payload, &["usage", "prompt_tokens"]).or(usage.prompt_tokens);
    usage.completion_tokens =
        unsigned_at(payload, &["usage", "completion_tokens"]).or(usage.completion_tokens);
    usage.reasoning_tokens = reasoning.or(usage.reasoning_tokens);
    usage.cached_prompt_tokens = cached.or(usage.cached_prompt_tokens);
}

fn absorb_timings(payload: &Json, timings: &mut EngineTimings) {
    let reported = |name: &str| {
        payload
            .at(&["timings", name])
            .and_then(Json::as_f64)
            .filter(|value| value.is_finite() && *value >= 0.0)
    };
    timings.prefill_ms = reported("prompt_ms").or(timings.prefill_ms);
    timings.prefill_tokens_per_second =
        reported("prompt_per_second").or(timings.prefill_tokens_per_second);
    timings.decode_ms = reported("predicted_ms").or(timings.decode_ms);
    timings.decode_tokens_per_second =
        reported("predicted_per_second").or(timings.decode_tokens_per_second);
}

fn unsigned_at(payload: &Json, path: &[&str]) -> Option<u64> {
    payload.at(path).and_then(Json::as_u64)
}

fn nonempty_text<'a>(message: &'a Json, member: &str) -> Option<&'a str> {
    message
        .get(member)
        .and_then(Json::as_str)
        .filter(|text| !text.is_empty())
}

fn character_count(text: &str) -> u64 {
    text.chars().count() as u64
}

fn known_finish_reason(reason: &str) -> &'static str {
    match reason {
        "stop" => "stop",
        "length" => "length",
        "tool_calls" => "tool_calls",
        "function_call" => "function_call",
        "content_filter" => "content_filter",
        _ => "other",
    }
}

fn malformed(detail: &str) -> RequestFailure {
    RequestFailure::new(FailureKind::MalformedResponse, detail)
}
