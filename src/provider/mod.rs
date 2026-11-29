//! Provider-independent inference boundary. Keep provider wire formats in adapters.
pub mod llama_cpp;

use serde_json::Value;
use std::any::Any;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[derive(Clone, Debug, PartialEq)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Clone)]
pub struct ProviderState(Arc<dyn Any + Send + Sync>);

impl ProviderState {
    pub(crate) fn new<T>(value: T) -> Self
    where
        T: Any + Send + Sync,
    {
        Self(Arc::new(value))
    }

    pub(crate) fn downcast_ref<T: Any>(&self) -> Option<&T> {
        self.0.downcast_ref::<T>()
    }
}

impl fmt::Debug for ProviderState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ProviderState(<opaque>)")
    }
}

#[derive(Clone, Debug)]
pub struct AssistantMessage {
    pub content: String,
    pub tool_calls: Vec<ToolCall>,
    pub provider_state: Option<ProviderState>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ToolMessage {
    pub call_id: String,
    pub content: String,
}

#[derive(Clone, Debug)]
pub enum Message {
    System(String),
    User(String),
    Assistant(AssistantMessage),
    Tool(ToolMessage),
}

pub struct Request<'a> {
    pub messages: &'a [Message],
    pub tools: &'a [ToolDefinition],
}

#[derive(Clone, Debug)]
pub struct Completion {
    pub assistant: AssistantMessage,
}

#[derive(Debug)]
pub enum ProviderOutcome {
    Completed(Completion),
    Cancelled,
    Failed(Error),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ProviderContextInfo {
    pub trained_context: Option<u64>,
    pub effective_context: Option<u64>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GenerationTelemetry {
    pub prompt_tokens: Option<u64>,
    pub generated_tokens: Option<u64>,
    /// Generated tokens covered by `generation_ms` in the same provider snapshot.
    pub timed_generated_tokens: Option<u64>,
    pub generation_ms: Option<f64>,
    pub generation_tokens_per_second: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ProviderEvent {
    HttpRequestStarted,
    HttpResponseHeaders { status: u16 },
    PromptTiming { prompt_tokens: u64, prompt_ms: f64 },
    GenerationStarted,
}

#[derive(Debug, PartialEq)]
pub enum Event<'a> {
    Reasoning(&'a str),
    Text(&'a str),
    Telemetry(GenerationTelemetry),
}

/// Structured engine activity used directly by frontends and serialized by the
/// logging layer. Turn finalization is deliberately not an engine event; the
/// shared runner is the sole owner of final turn outcomes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EngineEvent {
    ModelRequest {
        ordinal: usize,
    },
    ModelRequestOutcome {
        ordinal: usize,
        outcome: &'static str,
        code: Option<&'static str>,
    },
    ToolCall {
        ordinal: usize,
        name: String,
        call_id: String,
        arguments: String,
    },
    ToolResult {
        ordinal: usize,
        name: String,
        call_id: String,
        is_error: bool,
        code: &'static str,
        content: String,
    },
    ExchangeFailure {
        code: &'static str,
        message: String,
    },
    Cancellation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub code: &'static str,
    pub message: String,
}

impl Error {
    pub fn new(code: &'static str, message: impl fmt::Display) -> Self {
        Self {
            code,
            message: message.to_string(),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct CancellationToken {
    cancelled: Arc<AtomicBool>,
}

impl CancellationToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// Persistence and presentation are supplied by the executable. Provider raw
/// bytes remain opaque to the core; structured engine activity stays typed.
pub trait Sink {
    fn audit(&mut self, bytes: &[u8]);
    fn raw_response_start(&mut self) {}
    fn raw_response_chunk(&mut self, _bytes: &[u8]) {}
    fn raw_response_end(&mut self, _outcome: &'static str) {}
    fn provider_event(&mut self, _event: ProviderEvent) {}
    fn observed_context_tokens(&self) -> Option<u64> {
        None
    }
    fn event(&mut self, event: Event<'_>);
    fn engine_event(&mut self, event: EngineEvent);
}

/// One synchronous provider request. Cancellation returns to the caller; the
/// provider never decides whether the host process should exit.
pub trait Provider {
    fn infer(
        &self,
        request: &Request<'_>,
        sink: &mut dyn Sink,
        cancel: &CancellationToken,
    ) -> ProviderOutcome;
}
