use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::contracts::{text_enum, MOCK_MARKER_HEADER};
use crate::error::ProfilerError;
use crate::http::{take_line, Head};
use crate::json::Json;

const PROFILE_SCHEMA_VERSION: u64 = 1;
const INTERMITTENT_PERIOD: u64 = 4;
const REMEMBERED_PROMPTS: usize = 256;
const MAXIMUM_REQUEST_BYTES: usize = 64 * 1024 * 1024;
const WAKE_TIMEOUT: Duration = Duration::from_millis(250);

text_enum!(Scenario {
    Normal => "mock/normal",
    InlineReasoning => "mock/inline-reasoning",
    ImplicitReasoning => "mock/implicit-reasoning",
    MissingTelemetry => "mock/missing-telemetry",
    MalformedResponse => "mock/malformed-response",
    InterruptedStream => "mock/interrupted-stream",
    StalledResponse => "mock/stalled-response",
    HttpError => "mock/http-error",
    ErrorObject => "mock/error-object",
    Intermittent => "mock/intermittent",
});

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MockProfile {
    pub prefill_us_per_token: u64,
    pub decode_us_per_token: u64,
    pub reasoning_tokens: u64,
    pub visible_tokens: u64,
    pub stall_ms: u64,
    pub required_bearer: Option<String>,
}

impl MockProfile {
    pub fn load(path: &Path) -> Result<Self, ProfilerError> {
        let text = fs::read_to_string(path).map_err(|source| ProfilerError::Io {
            context: format!("reading {}", path.display()),
            source,
        })?;
        MockProfile::from_json(&Json::parse(&text)?)
    }

    pub fn from_json(document: &Json) -> Result<Self, ProfilerError> {
        let field = |name: &str| {
            document.get(name).and_then(Json::as_u64).ok_or_else(|| {
                ProfilerError::Configuration(format!(
                    "mock profile field {name} must be a non-negative integer"
                ))
            })
        };
        if field("schema_version")? != PROFILE_SCHEMA_VERSION {
            return Err(ProfilerError::Configuration(
                "unsupported mock profile schema version".to_string(),
            ));
        }
        Ok(MockProfile {
            prefill_us_per_token: field("prefill_us_per_token")?,
            decode_us_per_token: field("decode_us_per_token")?,
            reasoning_tokens: field("reasoning_tokens")?,
            visible_tokens: field("visible_tokens")?,
            stall_ms: field("stall_ms")?,
            required_bearer: document
                .get("required_bearer")
                .and_then(Json::as_str)
                .map(|token| token.to_string()),
        })
    }
}

pub struct MockServer {
    address: SocketAddr,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl MockServer {
    pub fn start(bind: &str, profile: MockProfile) -> Result<Self, ProfilerError> {
        let bound = TcpListener::bind(bind).and_then(|listener| {
            let address = listener.local_addr()?;
            Ok((listener, address))
        });
        let (listener, address) = bound.map_err(|source| ProfilerError::Io {
            context: format!("binding mock server to {bind}"),
            source,
        })?;
        let stop = Arc::new(AtomicBool::new(false));
        let stop_requested = Arc::clone(&stop);
        let state = Arc::new(ServerState {
            profile,
            served: AtomicU64::new(0),
            prompts: Mutex::new(Vec::new()),
        });
        let worker = thread::spawn(move || serve(&listener, &state, &stop_requested));
        Ok(MockServer {
            address,
            stop,
            worker: Some(worker),
        })
    }

    pub fn base_url(&self) -> String {
        format!("http://{}/v1", self.address)
    }

    pub fn wait(&mut self) {
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = TcpStream::connect_timeout(&self.address, WAKE_TIMEOUT);
        self.wait();
    }
}

struct ServerState {
    profile: MockProfile,
    served: AtomicU64,
    prompts: Mutex<Vec<Vec<String>>>,
}

struct InboundRequest {
    method: String,
    path: String,
    head: Head,
    body: String,
}

struct Completion {
    reasoning: Vec<String>,
    visible: Vec<String>,
    finish_reason: &'static str,
    prompt_tokens: u64,
    cached_tokens: u64,
}

impl Completion {
    fn completion_tokens(&self) -> u64 {
        (self.reasoning.len() + self.visible.len()) as u64
    }

    fn telemetry(&self, profile: &MockProfile) -> Vec<(&'static str, Json)> {
        let evaluated = self.prompt_tokens - self.cached_tokens;
        let generated = self.completion_tokens();
        let usage = Json::object(vec![
            ("prompt_tokens", self.prompt_tokens.into()),
            ("completion_tokens", generated.into()),
            ("total_tokens", (self.prompt_tokens + generated).into()),
            (
                "prompt_tokens_details",
                Json::object(vec![("cached_tokens", self.cached_tokens.into())]),
            ),
            (
                "completion_tokens_details",
                Json::object(vec![("reasoning_tokens", self.reasoning.len().into())]),
            ),
        ]);
        let timings = Json::object(vec![
            ("cache_n", self.cached_tokens.into()),
            ("prompt_n", evaluated.into()),
            (
                "prompt_ms",
                phase_ms(evaluated, profile.prefill_us_per_token).into(),
            ),
            (
                "prompt_per_second",
                tokens_per_second(profile.prefill_us_per_token).into(),
            ),
            ("predicted_n", generated.into()),
            (
                "predicted_ms",
                phase_ms(generated, profile.decode_us_per_token).into(),
            ),
            (
                "predicted_per_second",
                tokens_per_second(profile.decode_us_per_token).into(),
            ),
        ]);
        vec![("usage", usage), ("timings", timings)]
    }
}

fn serve(listener: &TcpListener, state: &Arc<ServerState>, stop_requested: &AtomicBool) {
    for connection in listener.incoming() {
        if stop_requested.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut stream) = connection else {
            continue;
        };
        let state = Arc::clone(state);
        thread::spawn(move || {
            let _ = handle_connection(&mut stream, &state);
        });
    }
}

fn handle_connection(stream: &mut TcpStream, state: &ServerState) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let Some(request) = read_request(stream)? else {
        return Ok(());
    };
    match (request.method.as_str(), request.path.as_str()) {
        ("GET", "/health") => {
            write_document(stream, 200, &Json::object(vec![("status", "ok".into())]))
        }
        ("GET", "/v1/models") => {
            let models: Vec<Json> = Scenario::ALL
                .iter()
                .map(|scenario| Json::object(vec![("id", scenario.as_str().into())]))
                .collect();
            write_document(stream, 200, &Json::object(vec![("data", models.into())]))
        }
        ("POST", "/v1/chat/completions") => complete(stream, state, &request),
        _ => write_error(stream, 404, "unknown route"),
    }
}

fn complete(
    stream: &mut TcpStream,
    state: &ServerState,
    request: &InboundRequest,
) -> io::Result<()> {
    if let Some(token) = &state.profile.required_bearer {
        let expected = format!("Bearer {token}");
        if request.head.header("authorization") != Some(expected.as_str()) {
            return write_error(stream, 401, "missing or invalid credentials");
        }
    }
    let Ok(payload) = Json::parse(&request.body) else {
        return write_error(stream, 400, "request body is not valid JSON");
    };
    let requested = payload.get("model").and_then(Json::as_str);
    let Some(scenario) = requested.and_then(Scenario::parse) else {
        return write_error(stream, 404, "model not found");
    };
    let served = state.served.fetch_add(1, Ordering::Relaxed);
    let intermittent_fault = scenario == Scenario::Intermittent
        && served % INTERMITTENT_PERIOD == INTERMITTENT_PERIOD - 1;
    if scenario == Scenario::HttpError || intermittent_fault {
        return write_error(stream, 503, "simulated overload");
    }
    let streaming = payload.get("stream").and_then(Json::as_bool) == Some(true);
    let completion = plan_completion(state, &payload);
    let evaluated = completion.prompt_tokens - completion.cached_tokens;
    pause(evaluated * state.profile.prefill_us_per_token);
    if streaming {
        stream_completion(stream, state, scenario, &completion)
    } else {
        write_completion(stream, state, scenario, &completion)
    }
}

fn plan_completion(state: &ServerState, payload: &Json) -> Completion {
    let prompt: Vec<String> = payload
        .get("messages")
        .and_then(Json::as_array)
        .unwrap_or(&[])
        .iter()
        .filter_map(|message| message.get("content").and_then(Json::as_str))
        .flat_map(|content| content.split_whitespace())
        .map(|word| word.to_string())
        .collect();
    let prompt_tokens = prompt.len() as u64;
    let cached_tokens = remember_prompt(state, prompt).min(prompt_tokens.saturating_sub(1));
    let budget = payload
        .get("max_tokens")
        .and_then(Json::as_u64)
        .unwrap_or(u64::MAX);
    let profile = &state.profile;
    let reasoning_count = profile.reasoning_tokens.min(budget);
    let visible_count = profile.visible_tokens.min(budget - reasoning_count);
    let natural_length = profile.reasoning_tokens + profile.visible_tokens;
    Completion {
        reasoning: numbered_tokens("thought", reasoning_count),
        visible: numbered_tokens("word", visible_count),
        finish_reason: if natural_length <= budget {
            "stop"
        } else {
            "length"
        },
        prompt_tokens,
        cached_tokens,
    }
}

fn remember_prompt(state: &ServerState, prompt: Vec<String>) -> u64 {
    let mut prompts = state.prompts.lock().unwrap_or_else(PoisonError::into_inner);
    let longest = prompts
        .iter()
        .map(|earlier| {
            earlier
                .iter()
                .zip(prompt.iter())
                .take_while(|(left, right)| left == right)
                .count()
        })
        .max()
        .unwrap_or(0);
    if prompts.len() == REMEMBERED_PROMPTS {
        prompts.remove(0);
    }
    prompts.push(prompt);
    longest as u64
}

fn stream_completion(
    stream: &mut TcpStream,
    state: &ServerState,
    scenario: Scenario,
    completion: &Completion,
) -> io::Result<()> {
    stream.write_all(
        format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
             Transfer-Encoding: chunked\r\nConnection: close\r\n{MOCK_MARKER_HEADER}: 1\r\n\r\n"
        )
        .as_bytes(),
    )?;
    write_event(stream, &delta_event("role", "assistant", None))?;
    let deltas = message_deltas(scenario, completion);
    let halfway = deltas.len() / 2;
    for (index, (field, text)) in deltas.iter().enumerate() {
        match scenario {
            Scenario::StalledResponse if index == 1 => {
                return hold_connection(stream, state.profile.stall_ms);
            }
            Scenario::InterruptedStream if index == halfway => return Ok(()),
            Scenario::MalformedResponse if index == halfway => {
                return write_event(stream, "{\"choices\":[{\"delta\":");
            }
            Scenario::ErrorObject if index == halfway => {
                return write_event(stream, &error_document("simulated fault").to_string());
            }
            _ => {}
        }
        pause(state.profile.decode_us_per_token);
        write_event(stream, &delta_event(field, text, None))?;
    }
    let finish = delta_event("content", "", Some(completion.finish_reason));
    write_event(stream, &finish)?;
    if scenario != Scenario::MissingTelemetry {
        let mut members = vec![("choices", Json::Array(Vec::new()))];
        members.extend(completion.telemetry(&state.profile));
        write_event(stream, &Json::object(members).to_string())?;
    }
    write_event(stream, "[DONE]")?;
    stream.write_all(b"0\r\n\r\n")
}

fn write_completion(
    stream: &mut TcpStream,
    state: &ServerState,
    scenario: Scenario,
    completion: &Completion,
) -> io::Result<()> {
    if scenario == Scenario::StalledResponse {
        return hold_connection(stream, state.profile.stall_ms);
    }
    if scenario == Scenario::ErrorObject {
        return write_document(stream, 200, &error_document("simulated fault"));
    }
    pause(completion.completion_tokens() * state.profile.decode_us_per_token);
    let mut content = String::new();
    let mut reasoning = String::new();
    for (field, text) in message_deltas(scenario, completion) {
        if field == "content" {
            content.push_str(&text);
        } else {
            reasoning.push_str(&text);
        }
    }
    let message = Json::object(vec![
        ("role", "assistant".into()),
        ("content", content.into()),
        ("reasoning_content", reasoning.into()),
    ]);
    let choice = Json::object(vec![
        ("index", 0u32.into()),
        ("message", message),
        ("finish_reason", completion.finish_reason.into()),
    ]);
    let mut members = vec![("choices", Json::Array(vec![choice]))];
    if scenario != Scenario::MissingTelemetry {
        members.extend(completion.telemetry(&state.profile));
    }
    let document = Json::object(members).to_string();
    match scenario {
        Scenario::MalformedResponse => {
            write_body(stream, 200, &document[..document.len() / 2], None)
        }
        Scenario::InterruptedStream => write_body(
            stream,
            200,
            &document[..document.len() / 2],
            Some(document.len()),
        ),
        _ => write_body(stream, 200, &document, None),
    }
}

fn message_deltas(scenario: Scenario, completion: &Completion) -> Vec<(&'static str, String)> {
    let mut deltas = Vec::new();
    match scenario {
        Scenario::InlineReasoning | Scenario::ImplicitReasoning => {
            let opening = if scenario == Scenario::InlineReasoning {
                "<think>"
            } else {
                ""
            };
            let inline = format!(
                "{opening}{}</think>\n\n{}",
                completion.reasoning.concat(),
                completion.visible.concat()
            );
            let symbols: Vec<char> = inline.chars().collect();
            let tokens = (completion.completion_tokens() as usize).max(1);
            let width = (symbols.len() / tokens).max(1);
            for piece in symbols.chunks(width) {
                deltas.push(("content", piece.iter().collect::<String>()));
            }
        }
        _ => {
            for token in &completion.reasoning {
                deltas.push(("reasoning_content", token.clone()));
            }
            for token in &completion.visible {
                deltas.push(("content", token.clone()));
            }
        }
    }
    deltas
}

fn delta_event(field: &str, text: &str, finish_reason: Option<&str>) -> String {
    let choice = Json::object(vec![
        ("index", 0u32.into()),
        ("delta", Json::object(vec![(field, text.into())])),
        ("finish_reason", finish_reason.into()),
    ]);
    Json::object(vec![
        ("object", "chat.completion.chunk".into()),
        ("choices", Json::Array(vec![choice])),
    ])
    .to_string()
}

fn write_event(stream: &mut TcpStream, data: &str) -> io::Result<()> {
    let event = format!("data: {data}\n\n");
    let (first, second) = event.split_at(event.len() / 2);
    for part in [first, second] {
        stream.write_all(format!("{:x}\r\n{part}\r\n", part.len()).as_bytes())?;
    }
    Ok(())
}

fn write_error(stream: &mut TcpStream, status: u16, message: &str) -> io::Result<()> {
    write_document(stream, status, &error_document(message))
}

fn write_document(stream: &mut TcpStream, status: u16, document: &Json) -> io::Result<()> {
    write_body(stream, status, &document.to_string(), None)
}

fn write_body(
    stream: &mut TcpStream,
    status: u16,
    body: &str,
    declared_length: Option<usize>,
) -> io::Result<()> {
    let length = declared_length.unwrap_or(body.len());
    let response = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\n\
         Content-Length: {length}\r\nConnection: close\r\n{MOCK_MARKER_HEADER}: 1\r\n\r\n{body}",
        if status == 200 { "OK" } else { "Error" }
    );
    stream.write_all(response.as_bytes())
}

fn read_request(stream: &mut TcpStream) -> io::Result<Option<InboundRequest>> {
    let mut pending = Vec::new();
    let mut lines = Vec::new();
    loop {
        match take_line(&mut pending).map_err(invalid_request)? {
            Some(line) if line.is_empty() => break,
            Some(line) => lines.push(line),
            None => {
                if receive(stream, &mut pending)? == 0 {
                    return Ok(None);
                }
            }
        }
    }
    let head = Head::parse(&lines).map_err(invalid_request)?;
    let length = head.content_length().unwrap_or(0);
    if length > MAXIMUM_REQUEST_BYTES {
        return Err(invalid_request("request body is too large"));
    }
    while pending.len() < length {
        if receive(stream, &mut pending)? == 0 {
            return Ok(None);
        }
    }
    let mut parts = head.start_line.split(' ');
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let Ok(body) = String::from_utf8(pending) else {
        return Err(invalid_request("request body is not UTF-8"));
    };
    Ok(Some(InboundRequest {
        method,
        path,
        head,
        body,
    }))
}

fn receive(stream: &mut TcpStream, pending: &mut Vec<u8>) -> io::Result<usize> {
    let mut buffer = [0u8; 8192];
    let count = stream.read(&mut buffer)?;
    pending.extend_from_slice(&buffer[..count]);
    Ok(count)
}

fn hold_connection(stream: &mut TcpStream, duration_ms: u64) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_millis(duration_ms.max(1))))?;
    let mut buffer = [0u8; 1];
    stream.read(&mut buffer).map(|_| ())
}

fn numbered_tokens(prefix: &str, count: u64) -> Vec<String> {
    (0..count)
        .map(|index| format!("{prefix}{index} "))
        .collect()
}

fn phase_ms(tokens: u64, us_per_token: u64) -> f64 {
    (tokens * us_per_token) as f64 / 1000.0
}

fn tokens_per_second(us_per_token: u64) -> Option<f64> {
    (us_per_token > 0).then(|| 1_000_000.0 / us_per_token as f64)
}

fn pause(microseconds: u64) {
    if microseconds > 0 {
        thread::sleep(Duration::from_micros(microseconds));
    }
}

fn error_document(message: &str) -> Json {
    Json::object(vec![(
        "error",
        Json::object(vec![
            ("message", message.into()),
            ("type", "simulated_error".into()),
        ]),
    )])
}

fn invalid_request(detail: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, detail.to_string())
}
