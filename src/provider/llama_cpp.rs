//! llama.cpp wire protocol only. No process exit, terminal UI, or tool execution.
use super::{
    AssistantMessage, CancellationToken, Completion, Error, Event, GenerationTelemetry, Message,
    Provider, ProviderContextInfo, ProviderEvent, ProviderOutcome, ProviderState, Request, Sink,
    ToolCall, ToolDefinition,
};
use crate::clock::timestamp;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::fmt::Debug;
use std::io::{self, Read};
use std::str;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use ureq::unversioned::resolver::DefaultResolver;
use ureq::unversioned::transport::time::Duration as TransportDuration;
use ureq::unversioned::transport::{
    Buffers, ConnectionDetails, Connector, NextTimeout, TcpConnector, Transport,
};

const CANCEL_IO_POLL: Duration = Duration::from_millis(100);
const REJECTED_BODY_LIMIT: usize = 64 * 1024;
const REJECTED_BODY_TIMEOUT: Duration = Duration::from_secs(2);
const METADATA_TIMEOUT: Duration = Duration::from_secs(2);

pub struct LlamaCpp {
    pub endpoint: String,
    pub model: String,
}

impl LlamaCpp {
    pub fn context_info(&self) -> ProviderContextInfo {
        let root = match llama_server_root(&self.endpoint) {
            Ok(root) => root,
            Err(_) => return ProviderContextInfo::default(),
        };
        let agent = metadata_agent();
        let models = fetch_metadata_json(&agent, &format!("{root}/v1/models"), None).ok();
        let props = fetch_metadata_json(&agent, &format!("{root}/props"), Some(&self.model)).ok();
        context_info_from_metadata(models.as_ref(), props.as_ref(), &self.model)
    }
}

fn llama_server_root(endpoint: &str) -> Result<String, Error> {
    let uri: ureq::http::Uri = endpoint.parse().map_err(|error| {
        Error::new(
            "CONTEXT_METADATA_FAILED",
            format!("invalid llama endpoint: {error}"),
        )
    })?;
    let scheme = uri.scheme_str().ok_or_else(|| {
        Error::new(
            "CONTEXT_METADATA_FAILED",
            "llama endpoint is missing scheme",
        )
    })?;
    let authority = uri.authority().ok_or_else(|| {
        Error::new(
            "CONTEXT_METADATA_FAILED",
            "llama endpoint is missing authority",
        )
    })?;
    Ok(format!("{scheme}://{authority}"))
}

fn metadata_agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(false)
        .timeout_global(Some(METADATA_TIMEOUT))
        .build();
    ureq::Agent::new_with_config(config)
}

fn fetch_metadata_json(
    agent: &ureq::Agent,
    url: &str,
    model: Option<&str>,
) -> Result<Value, Error> {
    let mut request = agent
        .get(url)
        .header("Accept", "application/json")
        .header("Connection", "close");
    if let Some(model) = model {
        request = request.query("model", model);
    }
    let mut response = request
        .call()
        .map_err(|error| Error::new("CONTEXT_METADATA_FAILED", error))?;
    if !response.status().is_success() {
        return Err(Error::new(
            "CONTEXT_METADATA_FAILED",
            format!("metadata HTTP status {}", response.status()),
        ));
    }
    let body = response
        .body_mut()
        .read_to_string()
        .map_err(|error| Error::new("CONTEXT_METADATA_FAILED", error))?;
    parse_metadata_json(&body)
}

fn parse_metadata_json(body: &str) -> Result<Value, Error> {
    serde_json::from_str(body).map_err(|error| {
        Error::new(
            "CONTEXT_METADATA_FAILED",
            format!("invalid metadata JSON: {error}"),
        )
    })
}

fn selected_model_info<'a>(metadata: &'a Value, model: &str) -> Option<&'a Value> {
    let data = metadata.get("data")?.as_array()?;
    data.iter()
        .find(|entry| {
            entry.get("id").and_then(Value::as_str) == Some(model)
                || entry
                    .get("aliases")
                    .and_then(Value::as_array)
                    .is_some_and(|aliases| {
                        aliases.iter().any(|alias| alias.as_str() == Some(model))
                    })
        })
        .or_else(|| (data.len() == 1).then(|| &data[0]))
}

fn positive_u64(value: Option<&Value>) -> Option<u64> {
    value.and_then(Value::as_u64).filter(|value| *value > 0)
}

fn trained_context(metadata: &Value, model: &str) -> Option<u64> {
    positive_u64(selected_model_info(metadata, model)?.pointer("/meta/n_ctx_train"))
}

fn effective_context(metadata: &Value) -> Option<u64> {
    positive_u64(metadata.pointer("/default_generation_settings/n_ctx"))
}

fn context_info_from_metadata(
    models: Option<&Value>,
    props: Option<&Value>,
    model: &str,
) -> ProviderContextInfo {
    ProviderContextInfo {
        trained_context: models.and_then(|metadata| trained_context(metadata, model)),
        effective_context: props.and_then(effective_context),
    }
}

#[derive(Clone, Debug)]
struct TransportControl {
    cancel: CancellationToken,
    diagnostic_deadline: Arc<Mutex<Option<Instant>>>,
}

impl TransportControl {
    fn new(cancel: CancellationToken) -> Self {
        Self {
            cancel,
            diagnostic_deadline: Arc::new(Mutex::new(None)),
        }
    }

    fn diagnostic_deadline_expired(&self) -> bool {
        match self.diagnostic_deadline.lock() {
            Ok(deadline) => deadline.is_some_and(|deadline| Instant::now() >= deadline),
            Err(_) => true,
        }
    }

    fn set_diagnostic_deadline(&self, deadline: Option<Instant>) {
        if let Ok(mut state) = self.diagnostic_deadline.lock() {
            *state = deadline;
        }
    }

    fn interruption_error(&self) -> ureq::Error {
        let kind = if self.cancel.is_cancelled() {
            io::ErrorKind::Interrupted
        } else {
            io::ErrorKind::TimedOut
        };
        ureq::Error::Io(io::Error::new(kind, "request transport interrupted"))
    }
}

#[derive(Debug)]
struct CancelConnector {
    control: TransportControl,
}

impl<In: Transport> Connector<In> for CancelConnector {
    type Out = CancelTransport<In>;

    fn connect(
        &self,
        _: &ConnectionDetails<'_>,
        chained: Option<In>,
    ) -> Result<Option<Self::Out>, ureq::Error> {
        Ok(chained.map(|inner| CancelTransport {
            inner,
            control: self.control.clone(),
        }))
    }
}

#[derive(Debug)]
struct CancelTransport<In: Transport> {
    inner: In,
    control: TransportControl,
}

impl<In: Transport> Transport for CancelTransport<In> {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.inner.buffers()
    }

    fn transmit_output(&mut self, amount: usize, timeout: NextTimeout) -> Result<(), ureq::Error> {
        if self.control.cancel.is_cancelled() {
            return Err(self.control.interruption_error());
        }
        self.inner.transmit_output(amount, timeout)
    }

    fn await_input(&mut self, timeout: NextTimeout) -> Result<bool, ureq::Error> {
        loop {
            if self.control.cancel.is_cancelled() || self.control.diagnostic_deadline_expired() {
                return Err(self.control.interruption_error());
            }

            // ureq 3.4 has total phase timeouts, not a restartable per-read
            // timeout. Slice only the underlying blocking read and swallow the
            // synthetic timeout unless cancellation/diagnostic deadline fired.
            // This keeps successful CPU inference duration unbounded.
            let poll_timeout = NextTimeout {
                after: TransportDuration::from(CANCEL_IO_POLL),
                reason: timeout.reason,
            };

            match self.inner.await_input(poll_timeout) {
                Ok(progress) => return Ok(progress),
                Err(ureq::Error::Timeout(_)) => {
                    if self.control.cancel.is_cancelled()
                        || self.control.diagnostic_deadline_expired()
                    {
                        return Err(self.control.interruption_error());
                    }
                }
                Err(error) => return Err(error),
            }
        }
    }

    fn is_open(&mut self) -> bool {
        self.inner.is_open()
    }

    fn is_tls(&self) -> bool {
        self.inner.is_tls()
    }
}

#[derive(Debug)]
struct LlamaAssistantState {
    reasoning_content: String,
}

#[derive(Default)]
struct ToolCallBuilder {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Default)]
struct StreamState {
    content: String,
    reasoning: String,
    tool_calls: BTreeMap<usize, ToolCallBuilder>,
    generation_started: bool,
    prompt_timing_emitted: bool,
}

fn mark_generation_started(state: &mut StreamState, sink: &mut dyn Sink) {
    if !state.generation_started {
        state.generation_started = true;
        sink.provider_event(ProviderEvent::GenerationStarted);
    }
}

impl StreamState {
    fn completion(self) -> Completion {
        let tool_calls = self
            .tool_calls
            .into_values()
            .map(|builder| ToolCall {
                id: builder.id,
                name: builder.name,
                arguments: builder.arguments,
            })
            .collect();
        let provider_state = if self.reasoning.is_empty() {
            None
        } else {
            Some(ProviderState::new(LlamaAssistantState {
                reasoning_content: self.reasoning,
            }))
        };
        Completion {
            assistant: AssistantMessage {
                content: self.content,
                tool_calls,
                provider_state,
            },
        }
    }
}

fn classify_request_error(error: &ureq::Error) -> &'static str {
    match error {
        ureq::Error::HostNotFound | ureq::Error::ConnectionFailed => "CONNECT_FAILED",
        ureq::Error::Io(error)
            if matches!(
                error.kind(),
                io::ErrorKind::ConnectionRefused
                    | io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::NotConnected
                    | io::ErrorKind::AddrNotAvailable
                    | io::ErrorKind::BrokenPipe
            ) =>
        {
            "CONNECT_FAILED"
        }
        _ => "REQUEST_FAILED",
    }
}

fn append_stable_fragment(target: &mut String, fragment: &str) {
    if fragment.is_empty() || target == fragment || target.ends_with(fragment) {
        return;
    }
    if fragment.starts_with(target.as_str()) {
        target.clear();
        target.push_str(fragment);
    } else {
        target.push_str(fragment);
    }
}

fn append_tool_call_fragments(
    delta: &Map<String, Value>,
    state: &mut StreamState,
) -> Result<(), Error> {
    let Some(tool_calls) = delta.get("tool_calls") else {
        return Ok(());
    };
    let calls = tool_calls
        .as_array()
        .ok_or_else(|| Error::new("PROTOCOL_FAILED", "delta.tool_calls is not an array"))?;

    for item in calls {
        let object = item.as_object().ok_or_else(|| {
            Error::new("PROTOCOL_FAILED", "delta.tool_calls item is not an object")
        })?;
        let index = object
            .get("index")
            .and_then(Value::as_u64)
            .ok_or_else(|| Error::new("PROTOCOL_FAILED", "tool call fragment is missing index"))?;
        let index = usize::try_from(index)
            .map_err(|_| Error::new("PROTOCOL_FAILED", "tool call index is too large"))?;
        let builder = state.tool_calls.entry(index).or_default();

        if let Some(id) = object.get("id") {
            let id = id.as_str().ok_or_else(|| {
                Error::new("PROTOCOL_FAILED", "tool call id fragment is not a string")
            })?;
            append_stable_fragment(&mut builder.id, id);
        }

        if let Some(function) = object.get("function") {
            let function = function.as_object().ok_or_else(|| {
                Error::new(
                    "PROTOCOL_FAILED",
                    "tool call function fragment is not an object",
                )
            })?;
            if let Some(name) = function.get("name") {
                let name = name.as_str().ok_or_else(|| {
                    Error::new("PROTOCOL_FAILED", "tool call name fragment is not a string")
                })?;
                append_stable_fragment(&mut builder.name, name);
            }
            if let Some(arguments) = function.get("arguments") {
                let arguments = arguments.as_str().ok_or_else(|| {
                    Error::new(
                        "PROTOCOL_FAILED",
                        "tool call arguments fragment is not a string",
                    )
                })?;
                builder.arguments.push_str(arguments);
            }
        }
    }

    Ok(())
}

enum EventResult {
    Continue,
    Done,
}

fn handle_sse_event(
    data: &str,
    state: &mut StreamState,
    sink: &mut dyn Sink,
) -> Result<EventResult, Error> {
    if data == "[DONE]" {
        return Ok(EventResult::Done);
    }

    let chunk: Value = serde_json::from_str(data)
        .map_err(|error| Error::new("PROTOCOL_FAILED", format!("invalid SSE JSON: {error}")))?;

    if let Some(error) = chunk.get("error") {
        if !error.is_null() {
            return Err(Error::new(
                "REQUEST_FAILED",
                format!("llama error: {error}"),
            ));
        }
    }

    let standard_usage = chunk.get("usage").and_then(Value::as_object);
    let timings = chunk.get("timings").and_then(Value::as_object);

    let standard_prompt_tokens = standard_usage
        .and_then(|usage| usage.get("prompt_tokens"))
        .and_then(Value::as_u64);
    let standard_generated_tokens = standard_usage
        .and_then(|usage| usage.get("completion_tokens"))
        .and_then(Value::as_u64);

    let timing_prompt_tokens = timings
        .and_then(|value| value.get("prompt_n"))
        .and_then(Value::as_u64);
    let timing_generated_tokens = timings
        .and_then(|value| value.get("predicted_n"))
        .and_then(Value::as_u64);
    let timing_generation_ms = timings
        .and_then(|value| value.get("predicted_ms"))
        .and_then(Value::as_f64)
        .filter(|value| value.is_finite() && *value > 0.0);
    let reported_rate = timings
        .and_then(|value| value.get("predicted_per_second"))
        .and_then(Value::as_f64)
        .filter(|rate| rate.is_finite() && *rate > 0.0);

    if let Some(timings) = timings {
        if !state.prompt_timing_emitted {
            let prompt_ms = timings
                .get("prompt_ms")
                .and_then(Value::as_f64)
                .filter(|value| value.is_finite() && *value >= 0.0);
            if let (Some(prompt_tokens), Some(prompt_ms)) = (timing_prompt_tokens, prompt_ms) {
                state.prompt_timing_emitted = true;
                sink.provider_event(ProviderEvent::PromptTiming {
                    prompt_tokens,
                    prompt_ms,
                });
            }
        }
    }

    // llama.cpp's supplied stream demonstrates that predicted_ms/predicted_per_second
    // cover predicted_n - 1 timed output tokens: e.g. predicted_n=3 and
    // predicted_ms=922.696 yields 2 / 0.922696 = 2.16756 tok/s. Keep the
    // full predicted_n for display, but pair predicted_ms only with that matching
    // timed-token count for session accounting.
    let timed_generated_tokens = match (timing_generated_tokens, timing_generation_ms) {
        (Some(tokens), Some(_)) => tokens.checked_sub(1).filter(|tokens| *tokens > 0),
        _ => None,
    };
    let paired_generation_ms = match (timed_generated_tokens, timing_generation_ms) {
        (Some(_), Some(ms)) => Some(ms),
        _ => None,
    };
    let telemetry = GenerationTelemetry {
        prompt_tokens: standard_prompt_tokens.or(timing_prompt_tokens),
        generated_tokens: timing_generated_tokens.or(standard_generated_tokens),
        timed_generated_tokens,
        generation_ms: paired_generation_ms,
        generation_tokens_per_second: reported_rate,
    };

    if telemetry.prompt_tokens.is_some()
        || telemetry.generated_tokens.is_some()
        || telemetry.timed_generated_tokens.is_some()
        || telemetry.generation_ms.is_some()
        || telemetry.generation_tokens_per_second.is_some()
    {
        if timing_generated_tokens.is_some_and(|tokens| tokens > 0) {
            mark_generation_started(state, sink);
        }
        sink.event(Event::Telemetry(telemetry));
    }

    let Some(delta) = chunk.pointer("/choices/0/delta").and_then(Value::as_object) else {
        return Ok(EventResult::Continue);
    };

    if let Some(reasoning) = delta.get("reasoning_content").and_then(Value::as_str) {
        if !reasoning.is_empty() {
            mark_generation_started(state, sink);
            state.reasoning.push_str(reasoning);
            sink.event(Event::Reasoning(reasoning));
        }
    }

    if let Some(content) = delta.get("content").and_then(Value::as_str) {
        if !content.is_empty() {
            mark_generation_started(state, sink);
            state.content.push_str(content);
            sink.event(Event::Text(content));
        }
    }

    let had_tool_output = delta
        .get("tool_calls")
        .and_then(Value::as_array)
        .is_some_and(|calls| !calls.is_empty());
    if had_tool_output {
        mark_generation_started(state, sink);
    }
    append_tool_call_fragments(delta, state)?;
    Ok(EventResult::Continue)
}

fn handle_sse_line(
    line_bytes: &[u8],
    event_data: &mut String,
    state: &mut StreamState,
    sink: &mut dyn Sink,
) -> Result<EventResult, Error> {
    let line_bytes = line_bytes.strip_suffix(b"\r").unwrap_or(line_bytes);
    let raw = str::from_utf8(line_bytes)
        .map_err(|error| Error::new("PROTOCOL_FAILED", format!("invalid SSE UTF-8: {error}")))?;

    if raw.is_empty() {
        if event_data.is_empty() {
            return Ok(EventResult::Continue);
        }
        let result = handle_sse_event(event_data, state, sink);
        event_data.clear();
        return result;
    }

    if raw.starts_with(':') {
        return Ok(EventResult::Continue);
    }

    if let Some(data) = raw.strip_prefix("data:") {
        let data = data.strip_prefix(' ').unwrap_or(data);
        if !event_data.is_empty() {
            event_data.push('\n');
        }
        event_data.push_str(data);
    }

    Ok(EventResult::Continue)
}

fn parse_available_lines(
    line_buffer: &mut Vec<u8>,
    event_data: &mut String,
    state: &mut StreamState,
    sink: &mut dyn Sink,
) -> Result<bool, Error> {
    let mut consumed = 0;

    while let Some(relative_newline) = line_buffer[consumed..]
        .iter()
        .position(|byte| *byte == b'\n')
    {
        let newline = consumed + relative_newline;
        let line = line_buffer[consumed..newline].to_vec();
        consumed = newline + 1;
        if matches!(
            handle_sse_line(&line, event_data, state, sink)?,
            EventResult::Done
        ) {
            line_buffer.drain(..consumed);
            return Ok(true);
        }
    }

    if consumed != 0 {
        line_buffer.drain(..consumed);
    }
    Ok(false)
}

fn encode_tool_definition(tool: &ToolDefinition) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": tool.name,
            "description": tool.description,
            "parameters": tool.parameters,
        }
    })
}

pub(crate) fn encode_tool_definitions(tools: &[ToolDefinition]) -> Vec<Value> {
    tools.iter().map(encode_tool_definition).collect()
}

fn encode_message(message: &Message) -> Result<Value, Error> {
    match message {
        Message::System(content) => Ok(json!({"role": "system", "content": content})),
        Message::User(content) => Ok(json!({"role": "user", "content": content})),
        Message::Tool(message) => Ok(json!({
            "role": "tool",
            "tool_call_id": message.call_id,
            "content": message.content,
        })),
        Message::Assistant(message) => {
            let mut encoded = Map::new();
            encoded.insert("role".to_string(), Value::String("assistant".to_string()));
            encoded.insert(
                "content".to_string(),
                if message.content.is_empty() {
                    Value::Null
                } else {
                    Value::String(message.content.clone())
                },
            );

            if let Some(provider_state) = &message.provider_state {
                let llama_state = provider_state
                    .downcast_ref::<LlamaAssistantState>()
                    .ok_or_else(|| {
                        Error::new(
                            "PROTOCOL_FAILED",
                            "assistant continuation state belongs to another provider",
                        )
                    })?;
                encoded.insert(
                    "reasoning_content".to_string(),
                    Value::String(llama_state.reasoning_content.clone()),
                );
            }

            if !message.tool_calls.is_empty() {
                encoded.insert(
                    "tool_calls".to_string(),
                    Value::Array(
                        message
                            .tool_calls
                            .iter()
                            .map(|call| {
                                json!({
                                    "id": call.id,
                                    "type": "function",
                                    "function": {
                                        "name": call.name,
                                        "arguments": call.arguments,
                                    }
                                })
                            })
                            .collect(),
                    ),
                );
            }
            Ok(Value::Object(encoded))
        }
    }
}

fn encode_request(request: &Request<'_>, provider: &LlamaCpp) -> Result<String, Error> {
    let messages = request
        .messages
        .iter()
        .map(encode_message)
        .collect::<Result<Vec<_>, _>>()?;
    let tools = encode_tool_definitions(request.tools);

    let mut body = Map::new();
    body.insert("messages".to_string(), Value::Array(messages));
    body.insert("tools".to_string(), Value::Array(tools));
    body.insert("stream".to_string(), Value::Bool(true));
    body.insert("stream_options".to_string(), json!({"include_usage": true}));
    body.insert("timings_per_token".to_string(), Value::Bool(true));
    body.insert("model".to_string(), Value::String(provider.model.clone()));

    serde_json::to_string(&Value::Object(body)).map_err(|error| Error::new("REQUEST_FAILED", error))
}

fn redacted_header(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "authorization" | "proxy-authorization" | "cookie" | "set-cookie"
    )
}

fn log_response_head(response: &ureq::http::Response<ureq::Body>, sink: &mut dyn Sink) {
    sink.provider_event(ProviderEvent::HttpResponseHeaders {
        status: response.status().as_u16(),
    });
    let mut record = format!(
        "\nHTTP_RESPONSE_HEADERS {}\nHTTP {}\n",
        timestamp(),
        response.status()
    );
    for (name, value) in response.headers() {
        let rendered = if redacted_header(name.as_str()) {
            "<redacted>".to_string()
        } else {
            value
                .to_str()
                .map(str::to_string)
                .unwrap_or_else(|_| "<non-utf8>".to_string())
        };
        record.push_str(name.as_str());
        record.push_str(": ");
        record.push_str(&rendered);
        record.push('\n');
    }
    record.push('\n');
    sink.audit(record.as_bytes());
}

struct RejectedBodyCapture {
    cancelled: bool,
    body: Vec<u8>,
    truncated: bool,
    timed_out: bool,
    read_error: Option<String>,
}

fn capture_rejected_body(
    response: &mut ureq::http::Response<ureq::Body>,
    control: &TransportControl,
    sink: &mut dyn Sink,
) -> RejectedBodyCapture {
    let http_status = response.status().as_u16();
    control.set_diagnostic_deadline(Some(Instant::now() + REJECTED_BODY_TIMEOUT));
    let mut reader = response.body_mut().as_reader();
    let mut captured = Vec::new();
    let mut buffer = [0_u8; 8192];
    let mut truncated = false;
    let mut timed_out = false;
    let mut read_error = None;

    loop {
        match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => {
                sink.raw_response_chunk(&buffer[..count]);
                let room = REJECTED_BODY_LIMIT.saturating_sub(captured.len());
                if count > room {
                    captured.extend_from_slice(&buffer[..room]);
                    truncated = true;
                    break;
                }
                captured.extend_from_slice(&buffer[..count]);
                if captured.len() == REJECTED_BODY_LIMIT {
                    let mut probe = [0_u8; 1];
                    match reader.read(&mut probe) {
                        Ok(0) => break,
                        Ok(count) => {
                            sink.raw_response_chunk(&probe[..count]);
                            truncated = true;
                            break;
                        }
                        Err(error) if control.cancel.is_cancelled() => {
                            read_error = Some(error.to_string());
                            break;
                        }
                        Err(error)
                            if control.diagnostic_deadline_expired()
                                || error.kind() == io::ErrorKind::TimedOut =>
                        {
                            timed_out = true;
                            break;
                        }
                        Err(error) => {
                            read_error = Some(error.to_string());
                            break;
                        }
                    }
                }
            }
            Err(error) if control.cancel.is_cancelled() => {
                read_error = Some(error.to_string());
                break;
            }
            Err(error)
                if control.diagnostic_deadline_expired()
                    || error.kind() == io::ErrorKind::TimedOut =>
            {
                timed_out = true;
                break;
            }
            Err(error) => {
                read_error = Some(error.to_string());
                break;
            }
        }
    }
    drop(reader);
    control.set_diagnostic_deadline(None);

    let cancelled = control.cancel.is_cancelled();
    let body_text = String::from_utf8_lossy(&captured).into_owned();
    let diagnostic = json!({
        "kind": "rejected_body_diagnostic",
        "http_status": http_status,
        "captured_bytes": captured.len(),
        "body": body_text,
        "truncated": truncated,
        "timed_out": timed_out,
        "read_error": read_error.as_deref(),
    });
    let mut record = serde_json::to_vec(&diagnostic).unwrap_or_else(|_| {
        b"{\"kind\":\"rejected_body_diagnostic\",\"serialization_error\":true}".to_vec()
    });
    record.push(b'\n');
    sink.audit(&record);

    RejectedBodyCapture {
        cancelled,
        body: captured,
        truncated,
        timed_out,
        read_error,
    }
}

fn rejected_failure(
    response: &mut ureq::http::Response<ureq::Body>,
    control: &TransportControl,
    sink: &mut dyn Sink,
    code: &'static str,
    message: String,
) -> ProviderOutcome {
    sink.raw_response_start();
    let capture = capture_rejected_body(response, control, sink);
    if capture.cancelled {
        sink.raw_response_end("cancelled");
        return ProviderOutcome::Cancelled;
    }
    sink.raw_response_end("failed");

    let body_text = String::from_utf8_lossy(&capture.body);
    let mut excerpt_iter = body_text.chars();
    let excerpt: String = excerpt_iter.by_ref().take(1024).collect();
    let excerpt_shortened = excerpt_iter.next().is_some();
    let quoted_excerpt = serde_json::to_string(&excerpt).unwrap_or_else(|_| "\"<unavailable>\"".to_string());

    let mut diagnostic = format!("{message}; body: {quoted_excerpt}");
    if excerpt_shortened || capture.truncated {
        diagnostic.push_str(" [truncated]");
    }
    if capture.timed_out {
        diagnostic.push_str("; body diagnostic timed out");
    }
    if let Some(read_error) = capture.read_error {
        diagnostic.push_str("; body diagnostic read failed: ");
        diagnostic.push_str(&read_error);
    }

    ProviderOutcome::Failed(Error::new(code, diagnostic))
}

impl Provider for LlamaCpp {
    fn infer(
        &self,
        request: &Request<'_>,
        sink: &mut dyn Sink,
        cancel: &CancellationToken,
    ) -> ProviderOutcome {
        if cancel.is_cancelled() {
            return ProviderOutcome::Cancelled;
        }

        let request_json = match encode_request(request, self) {
            Ok(request) => request,
            Err(error) => return ProviderOutcome::Failed(error),
        };
        sink.audit(
            format!(
                "\nREQUEST {}\nPOST {}\nAccept: text/event-stream\nContent-Type: application/json\nConnection: close\n\n{}\n",
                timestamp(), self.endpoint, request_json
            )
            .as_bytes(),
        );

        let control = TransportControl::new(cancel.clone());
        let config = ureq::Agent::config_builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .build();
        let connector = ().chain(TcpConnector::default()).chain(CancelConnector {
            control: control.clone(),
        });
        let agent = ureq::Agent::with_parts(config, connector, DefaultResolver::default());

        sink.provider_event(ProviderEvent::HttpRequestStarted);
        let mut response = match agent
            .post(&self.endpoint)
            .header("Accept", "text/event-stream")
            .header("Content-Type", "application/json")
            .header("Connection", "close")
            .send(request_json.as_str())
        {
            Ok(response) => response,
            Err(_) if cancel.is_cancelled() => return ProviderOutcome::Cancelled,
            Err(error) => {
                return ProviderOutcome::Failed(Error::new(classify_request_error(&error), error));
            }
        };

        log_response_head(&response, sink);

        if !response.status().is_success() {
            let status = response.status();
            return rejected_failure(
                &mut response,
                &control,
                sink,
                "REQUEST_FAILED",
                format!("HTTP status {status}"),
            );
        }

        let content_type = response
            .headers()
            .get("Content-Type")
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_string();
        if !content_type.starts_with("text/event-stream") {
            return rejected_failure(
                &mut response,
                &control,
                sink,
                "PROTOCOL_FAILED",
                format!("expected text/event-stream, got {content_type:?}"),
            );
        }

        sink.raw_response_start();
        let body = response.body_mut();
        let mut reader = body.as_reader();
        let mut buffer = [0_u8; 8192];
        let mut lines = Vec::new();
        let mut event = String::new();
        let mut state = StreamState::default();
        let mut done = false;

        loop {
            let count = match reader.read(&mut buffer) {
                Ok(count) => count,
                Err(_) if cancel.is_cancelled() => {
                    sink.raw_response_end("cancelled");
                    return ProviderOutcome::Cancelled;
                }
                Err(error) => {
                    sink.raw_response_end("failed");
                    return ProviderOutcome::Failed(Error::new(
                        "STREAM_FAILED",
                        format!("response read failed: {error}"),
                    ));
                }
            };
            if count == 0 {
                break;
            }

            sink.raw_response_chunk(&buffer[..count]);
            lines.extend_from_slice(&buffer[..count]);
            match parse_available_lines(&mut lines, &mut event, &mut state, sink) {
                Ok(true) => {
                    done = true;
                    break;
                }
                Ok(false) => {}
                Err(error) => {
                    sink.raw_response_end("failed");
                    return ProviderOutcome::Failed(error);
                }
            }
        }

        if !done && !lines.is_empty() {
            match handle_sse_line(&lines, &mut event, &mut state, sink) {
                Ok(EventResult::Done) => done = true,
                Ok(EventResult::Continue) => {}
                Err(error) => {
                    sink.raw_response_end("failed");
                    return ProviderOutcome::Failed(error);
                }
            }
        }
        if !event.is_empty() {
            sink.raw_response_end("failed");
            return ProviderOutcome::Failed(Error::new(
                "STREAM_FAILED",
                "EOF before SSE event completed",
            ));
        }
        if !done {
            sink.raw_response_end("failed");
            return ProviderOutcome::Failed(Error::new("STREAM_FAILED", "EOF before data: [DONE]"));
        }
        if cancel.is_cancelled() {
            sink.raw_response_end("cancelled");
            return ProviderOutcome::Cancelled;
        }

        sink.raw_response_end("completed");
        ProviderOutcome::Completed(state.completion())
    }
}
