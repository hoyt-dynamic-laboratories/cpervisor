//! Shared turn lifecycle owner for TUI and headless execution.
use crate::clock::timestamp;
use crate::config::ResolvedProfile;
use crate::ehrso::Hrs;
use crate::engine::{run_exchange, ExchangeOutcome};
use crate::logging::{write_engine_event, write_json_record, SharedLog, SharedRawLog};
use crate::provider::llama_cpp::LlamaCpp;
use crate::provider::{
    CancellationToken, EngineEvent, Error, Event, GenerationTelemetry, Provider,
    ProviderContextInfo, ProviderEvent, Sink,
};
use crate::tools::ToolRuntime;
use serde_json::json;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

static TURN_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone)]
pub(crate) struct RunnerConfig {
    pub(crate) profile: ResolvedProfile,
    pub(crate) context_info: ProviderContextInfo,
    pub(crate) tool_runtime: Arc<ToolRuntime>,
    pub(crate) instructions: Arc<str>,
    pub(crate) hrs: Hrs,
}

impl RunnerConfig {
    fn provider(&self) -> LlamaCpp {
        LlamaCpp {
            endpoint: self.profile.endpoint.clone(),
            model: self.profile.model.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ContextUsage {
    pub(crate) effective_context: Option<u64>,
    pub(crate) used: Option<u64>,
    pub(crate) remaining: Option<u64>,
    pub(crate) used_percent: Option<u64>,
    pub(crate) remaining_percent: Option<u64>,
}

fn context_usage(effective_context: Option<u64>, used_tokens: Option<u64>) -> ContextUsage {
    let Some(capacity) = effective_context else {
        return ContextUsage::default();
    };
    if capacity == 0 {
        return ContextUsage {
            effective_context: Some(0),
            ..ContextUsage::default()
        };
    }
    let Some(used) = used_tokens else {
        return ContextUsage {
            effective_context: Some(capacity),
            ..ContextUsage::default()
        };
    };
    let remaining = capacity.saturating_sub(used);
    let used_percent = ((u128::from(used) * 100) / u128::from(capacity)) as u64;
    let remaining_percent = ((u128::from(remaining) * 100) / u128::from(capacity)) as u64;
    ContextUsage {
        effective_context: Some(capacity),
        used: Some(used),
        remaining: Some(remaining),
        used_percent: Some(used_percent),
        remaining_percent: Some(remaining_percent),
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct TelemetryDisplay {
    pub(crate) tokens_read: u64,
    pub(crate) tokens_generated: u64,
    pub(crate) generation_tokens_per_second: Option<f64>,
    pub(crate) session_average_tokens_per_second: Option<f64>,
    pub(crate) context: ContextUsage,
}

#[derive(Debug)]
pub(crate) enum RunnerEvent {
    Reasoning(String),
    Text(String),
    Telemetry(TelemetryDisplay),
    Engine(EngineEvent),
    Finished { outcome: ExchangeOutcome },
}

enum WorkerMessage {
    Event(RunnerEvent),
    Outcome(ExchangeOutcome),
}

#[derive(Default)]
struct SessionTelemetryState {
    finalized_timed_generated_tokens: u64,
    finalized_generation_ms: f64,
}

#[derive(Default)]
struct RequestTelemetryState {
    ordinal: usize,
    prompt_tokens: Option<u64>,
    generated_tokens: Option<u64>,
    paired_generation: Option<(u64, f64)>,
    live_rate: Option<f64>,
    finalized: bool,
    raw_started: bool,
    raw_ended: bool,
}

#[derive(Default)]
struct CancellationState {
    requested_at: Option<Instant>,
    source: Option<&'static str>,
    observed: bool,
}

#[derive(Clone)]
pub(crate) struct CancellationRequester {
    token: CancellationToken,
    state: Arc<Mutex<CancellationState>>,
    log: SharedLog,
    turn_id: String,
}

impl CancellationRequester {
    pub(crate) fn request(&self, source: &'static str) {
        let mut should_log = false;
        {
            let mut state = match self.state.lock() {
                Ok(state) => state,
                Err(_) => crate::logging::log_failure_exit("cancellation state mutex poisoned"),
            };
            if state.requested_at.is_none() {
                state.requested_at = Some(Instant::now());
                state.source = Some(source);
                should_log = true;
            }
        }
        self.token.cancel();
        if should_log {
            write_json_record(
                &self.log,
                "CANCEL",
                json!({
                    "kind": "request",
                    "timestamp": timestamp(),
                    "turn_id": self.turn_id,
                    "source": source,
                }),
            );
        }
    }
}

struct ExecutionSink {
    log: SharedLog,
    raw_log: Option<SharedRawLog>,
    turn_id: String,
    tx: Sender<WorkerMessage>,
    reasoning_seen: bool,
    content_started: bool,
    log_text_open: bool,
    current_request: Option<RequestTelemetryState>,
    context_info: ProviderContextInfo,
    latest_context_tokens: Option<u64>,
    turn_prompt_tokens_finalized: u64,
    turn_generated_tokens_finalized: u64,
    session_telemetry: Arc<Mutex<SessionTelemetryState>>,
    cancel_state: Arc<Mutex<CancellationState>>,
}

impl ExecutionSink {
    fn finish_log(&mut self) {
        self.ensure_operational_boundary();
    }

    fn ensure_operational_boundary(&mut self) {
        if self.log_text_open {
            self.log.write_and_flush(b"\n");
            self.log_text_open = false;
        }
    }

    fn send(&self, event: RunnerEvent) {
        let _ = self.tx.send(WorkerMessage::Event(event));
    }

    fn request_id(&self) -> Option<String> {
        self.current_request
            .as_ref()
            .map(|request| format!("{}/r{}", self.turn_id, request.ordinal))
    }

    fn start_request(&mut self, ordinal: usize) {
        self.ensure_operational_boundary();
        self.reasoning_seen = false;
        self.content_started = false;
        if self
            .current_request
            .as_ref()
            .is_some_and(|request| !request.finalized)
        {
            write_json_record(
                &self.log,
                "TELEMETRY",
                json!({
                    "kind": "request_state_error",
                    "timestamp": timestamp(),
                    "turn_id": self.turn_id,
                    "detail": "new request began before prior request telemetry was finalized",
                }),
            );
        }
        // A new provider request invalidates the prior request's occupancy snapshot.
        // Do not present stale context usage while waiting for fresh provider telemetry.
        self.latest_context_tokens = None;
        self.current_request = Some(RequestTelemetryState {
            ordinal,
            ..RequestTelemetryState::default()
        });
        if let Some(raw_log) = &self.raw_log {
            raw_log.capture_start(&format!("{}/r{}", self.turn_id, ordinal));
            if let Some(request) = self.current_request.as_mut() {
                request.raw_started = true;
            }
        }
        write_json_record(
            &self.log,
            "REQUEST",
            json!({
                "kind": "started",
                "timestamp": timestamp(),
                "turn_id": self.turn_id,
                "request_id": format!("{}/r{}", self.turn_id, ordinal),
                "ordinal": ordinal,
            }),
        );
        self.send(RunnerEvent::Telemetry(self.telemetry_display()));
    }

    fn update_telemetry(&mut self, telemetry: GenerationTelemetry) {
        let Some(request) = self.current_request.as_mut() else {
            write_json_record(
                &self.log,
                "TELEMETRY",
                json!({
                    "kind": "orphan_snapshot",
                    "timestamp": timestamp(),
                    "turn_id": self.turn_id,
                }),
            );
            return;
        };
        if request.finalized {
            write_json_record(
                &self.log,
                "TELEMETRY",
                json!({
                    "kind": "late_snapshot_rejected",
                    "timestamp": timestamp(),
                    "turn_id": self.turn_id,
                    "ordinal": request.ordinal,
                }),
            );
            return;
        }
        if let Some(value) = telemetry.prompt_tokens {
            request.prompt_tokens = Some(value);
        }
        if let Some(value) = telemetry.generated_tokens {
            request.generated_tokens = Some(value);
        }
        if let (Some(tokens), Some(ms)) =
            (telemetry.timed_generated_tokens, telemetry.generation_ms)
        {
            if ms.is_finite() && ms > 0.0 {
                request.paired_generation = Some((tokens, ms));
            }
        }
        if let Some(rate) = telemetry.generation_tokens_per_second {
            if rate.is_finite() && rate > 0.0 {
                request.live_rate = Some(rate);
            }
        }
        // CTX is exact-only: prompt occupancy plus provider-reported generated tokens.
        // If either side is unavailable, report usage unknown rather than a lower-bound estimate.
        self.latest_context_tokens = match (request.prompt_tokens, request.generated_tokens) {
            (Some(prompt), Some(generated)) => Some(prompt.saturating_add(generated)),
            _ => None,
        };
        self.send(RunnerEvent::Telemetry(self.telemetry_display()));
    }

    fn finalize_request(&mut self, ordinal: usize, outcome: &'static str) {
        let Some(request) = self.current_request.as_mut() else {
            write_json_record(
                &self.log,
                "TELEMETRY",
                json!({
                    "kind": "finalization_rejected",
                    "timestamp": timestamp(),
                    "turn_id": self.turn_id,
                    "ordinal": ordinal,
                    "reason": "no active request",
                }),
            );
            return;
        };
        if request.ordinal != ordinal {
            write_json_record(
                &self.log,
                "TELEMETRY",
                json!({
                    "kind": "finalization_rejected",
                    "timestamp": timestamp(),
                    "turn_id": self.turn_id,
                    "ordinal": ordinal,
                    "active_ordinal": request.ordinal,
                    "reason": "request ordinal mismatch",
                }),
            );
            return;
        }
        if request.finalized {
            write_json_record(
                &self.log,
                "TELEMETRY",
                json!({
                    "kind": "finalization_rejected",
                    "timestamp": timestamp(),
                    "turn_id": self.turn_id,
                    "ordinal": ordinal,
                    "reason": "duplicate finalization",
                }),
            );
            return;
        }

        self.turn_prompt_tokens_finalized = self
            .turn_prompt_tokens_finalized
            .saturating_add(request.prompt_tokens.unwrap_or(0));
        self.turn_generated_tokens_finalized = self
            .turn_generated_tokens_finalized
            .saturating_add(request.generated_tokens.unwrap_or(0));

        let pair = request.paired_generation;
        if let Some((tokens, ms)) = pair {
            let mut session = match self.session_telemetry.lock() {
                Ok(session) => session,
                Err(_) => crate::logging::log_failure_exit("telemetry state mutex poisoned"),
            };
            session.finalized_timed_generated_tokens = session
                .finalized_timed_generated_tokens
                .saturating_add(tokens);
            session.finalized_generation_ms += ms;
        }
        request.finalized = true;
        if !request.raw_ended {
            if let Some(raw_log) = &self.raw_log {
                raw_log.capture_end(&format!("{}/r{}", self.turn_id, ordinal), outcome);
            }
            request.raw_ended = true;
        }

        write_json_record(
            &self.log,
            "TELEMETRY",
            json!({
                "kind": "request_final",
                "timestamp": timestamp(),
                "turn_id": self.turn_id,
                "request_id": format!("{}/r{}", self.turn_id, ordinal),
                "ordinal": ordinal,
                "outcome": outcome,
                "prompt_tokens": request.prompt_tokens,
                "generated_tokens": request.generated_tokens,
                "generation_ms": pair.map(|(_, ms)| ms),
                "timed_generated_tokens": pair.map(|(tokens, _)| tokens),
                "live_tokens_per_second": request.live_rate,
                "paired_accounting_valid": pair.is_some(),
            }),
        );
        if pair.is_none() {
            write_json_record(
                &self.log,
                "TELEMETRY",
                json!({
                    "kind": "unavailable_or_incomplete",
                    "timestamp": timestamp(),
                    "turn_id": self.turn_id,
                    "request_id": format!("{}/r{}", self.turn_id, ordinal),
                    "ordinal": ordinal,
                    "outcome": outcome,
                }),
            );
        }
        self.send(RunnerEvent::Telemetry(self.telemetry_display()));
    }

    fn telemetry_display(&self) -> TelemetryDisplay {
        let mut tokens_read = self.turn_prompt_tokens_finalized;
        let mut tokens_generated = self.turn_generated_tokens_finalized;
        let mut active_pair = None;
        let mut live_rate = None;
        if let Some(request) = &self.current_request {
            live_rate = request.live_rate;
            if !request.finalized {
                tokens_read = tokens_read.saturating_add(request.prompt_tokens.unwrap_or(0));
                tokens_generated =
                    tokens_generated.saturating_add(request.generated_tokens.unwrap_or(0));
                active_pair = request.paired_generation;
            }
        }
        let session = match self.session_telemetry.lock() {
            Ok(session) => session,
            Err(_) => crate::logging::log_failure_exit("telemetry state mutex poisoned"),
        };
        let active_tokens = active_pair.map(|(tokens, _)| tokens).unwrap_or(0);
        let active_ms = active_pair.map(|(_, ms)| ms).unwrap_or(0.0);
        let total_tokens = session
            .finalized_timed_generated_tokens
            .saturating_add(active_tokens);
        let total_ms = session.finalized_generation_ms + active_ms;
        let average = if total_tokens > 0 && total_ms.is_finite() && total_ms > 0.0 {
            Some(total_tokens as f64 * 1000.0 / total_ms)
        } else {
            None
        };
        TelemetryDisplay {
            tokens_read,
            tokens_generated,
            generation_tokens_per_second: live_rate,
            session_average_tokens_per_second: average,
            context: context_usage(
                self.context_info.effective_context,
                self.latest_context_tokens,
            ),
        }
    }

    fn provider_lifecycle(&mut self, event: ProviderEvent) {
        self.ensure_operational_boundary();
        let request_id = self.request_id();
        match event {
            ProviderEvent::HttpRequestStarted => write_json_record(
                &self.log,
                "REQUEST",
                json!({
                    "kind": "http_request_started",
                    "timestamp": timestamp(),
                    "turn_id": self.turn_id,
                    "request_id": request_id,
                }),
            ),
            ProviderEvent::HttpResponseHeaders { status } => write_json_record(
                &self.log,
                "REQUEST",
                json!({
                    "kind": "http_response_headers",
                    "timestamp": timestamp(),
                    "turn_id": self.turn_id,
                    "request_id": request_id,
                    "http_status": status,
                }),
            ),
            ProviderEvent::PromptTiming {
                prompt_tokens,
                prompt_ms,
            } => write_json_record(
                &self.log,
                "TELEMETRY",
                json!({
                    "kind": "provider_prompt_timing",
                    "timestamp": timestamp(),
                    "turn_id": self.turn_id,
                    "request_id": request_id,
                    "prompt_tokens": prompt_tokens,
                    "prompt_ms": prompt_ms,
                }),
            ),
            ProviderEvent::GenerationStarted => write_json_record(
                &self.log,
                "REQUEST",
                json!({
                    "kind": "generation_start",
                    "timestamp": timestamp(),
                    "turn_id": self.turn_id,
                    "request_id": request_id,
                }),
            ),
        }
    }

    fn observe_cancellation(&self) {
        let now = Instant::now();
        let (source, latency_ms, should_log) = {
            let mut state = match self.cancel_state.lock() {
                Ok(state) => state,
                Err(_) => crate::logging::log_failure_exit("cancellation state mutex poisoned"),
            };
            if state.observed {
                (state.source, None, false)
            } else {
                state.observed = true;
                let latency = state
                    .requested_at
                    .map(|requested| now.saturating_duration_since(requested).as_millis());
                (state.source, latency, true)
            }
        };
        if should_log {
            write_json_record(
                &self.log,
                "CANCEL",
                json!({
                    "kind": "observed",
                    "timestamp": timestamp(),
                    "turn_id": self.turn_id,
                    "source": source,
                    "cancel_latency_ms": latency_ms,
                    "latency_semantics": "local cpervisor request-to-worker observation",
                }),
            );
        }
    }
}

impl Sink for ExecutionSink {
    fn audit(&mut self, bytes: &[u8]) {
        self.log.write_and_flush(bytes);
    }

    fn raw_response_start(&mut self) {
        let Some(request_id) = self.request_id() else {
            return;
        };
        if let Some(request) = self.current_request.as_mut() {
            if request.raw_started {
                return;
            }
            request.raw_started = true;
        }
        if let Some(raw_log) = &self.raw_log {
            raw_log.capture_start(&request_id);
        }
    }

    fn raw_response_chunk(&mut self, bytes: &[u8]) {
        let Some(request_id) = self.request_id() else {
            return;
        };
        if let Some(raw_log) = &self.raw_log {
            raw_log.capture_chunk(&request_id, bytes);
        }
    }

    fn raw_response_end(&mut self, outcome: &'static str) {
        let Some(request_id) = self.request_id() else {
            return;
        };
        if let Some(request) = self.current_request.as_mut() {
            if request.raw_ended {
                return;
            }
            request.raw_ended = true;
        }
        if let Some(raw_log) = &self.raw_log {
            raw_log.capture_end(&request_id, outcome);
        }
    }

    fn provider_event(&mut self, event: ProviderEvent) {
        self.provider_lifecycle(event);
    }

    fn observed_context_tokens(&self) -> Option<u64> {
        self.latest_context_tokens
    }

    fn event(&mut self, event: Event<'_>) {
        match event {
            Event::Reasoning(text) => {
                self.log.write_and_flush(text.as_bytes());
                self.log_text_open = true;
                self.reasoning_seen = true;
                self.send(RunnerEvent::Reasoning(text.to_string()));
            }
            Event::Text(text) => {
                if !self.content_started && self.reasoning_seen {
                    self.log.write_and_flush(b"\n\n");
                }
                self.log.write_and_flush(text.as_bytes());
                self.log_text_open = true;
                self.content_started = true;
                self.send(RunnerEvent::Text(text.to_string()));
            }
            Event::Telemetry(telemetry) => self.update_telemetry(telemetry),
        }
    }

    fn engine_event(&mut self, event: EngineEvent) {
        if !matches!(&event, EngineEvent::ModelRequest { .. }) {
            self.ensure_operational_boundary();
        }
        match &event {
            EngineEvent::ModelRequest { ordinal, .. } => self.start_request(*ordinal),
            EngineEvent::ModelRequestOutcome {
                ordinal, outcome, ..
            } => self.finalize_request(*ordinal, outcome),
            EngineEvent::ToolResult { .. } => {
                // A tool result becomes a new message in the next provider prompt, but its
                // token cost is unknown until the provider tokenizes that next request.
                self.latest_context_tokens = None;
                self.send(RunnerEvent::Telemetry(self.telemetry_display()));
            }
            EngineEvent::Cancellation => self.observe_cancellation(),
            _ => {}
        }
        write_engine_event(&self.log, &self.turn_id, &event);
        self.send(RunnerEvent::Engine(event));
    }
}

struct ActiveTurn {
    id: String,
    cancel: CancellationToken,
    cancel_state: Arc<Mutex<CancellationState>>,
    started: Instant,
    rx: Receiver<WorkerMessage>,
    handle: Option<JoinHandle<()>>,
    reported_outcome: Option<ExchangeOutcome>,
    duplicate_outcome: bool,
}

pub(crate) struct Runner {
    config: RunnerConfig,
    log: SharedLog,
    raw_log: Option<SharedRawLog>,
    session_telemetry: Arc<Mutex<SessionTelemetryState>>,
    active: Option<ActiveTurn>,
}

impl Runner {
    pub(crate) fn new(config: RunnerConfig, log: SharedLog, raw_log: Option<SharedRawLog>) -> Self {
        Self {
            config,
            log,
            raw_log,
            session_telemetry: Arc::new(Mutex::new(SessionTelemetryState::default())),
            active: None,
        }
    }

    pub(crate) fn is_busy(&self) -> bool {
        self.active.is_some()
    }

    pub(crate) fn cancel_active(&mut self, source: &'static str) -> bool {
        let Some(requester) = self.cancellation_requester() else {
            return false;
        };
        requester.request(source);
        true
    }

    pub(crate) fn cancellation_requester(&self) -> Option<CancellationRequester> {
        self.active.as_ref().map(|active| CancellationRequester {
            token: active.cancel.clone(),
            state: Arc::clone(&active.cancel_state),
            log: self.log.clone(),
            turn_id: active.id.clone(),
        })
    }

    pub(crate) fn start(&mut self, prompt: String) -> Result<String, Error> {
        let provider = Box::new(self.config.provider());
        self.start_with_provider(prompt, provider)
    }

    fn start_with_provider(
        &mut self,
        prompt: String,
        provider: Box<dyn Provider + Send>,
    ) -> Result<String, Error> {
        if self.active.is_some() {
            return Err(Error::new("RUNNER_BUSY", "a turn is already active"));
        }
        let prior_hrs = self.config.hrs.read_current();
        self.config.hrs.append("operator", &prompt);

        let turn_id = next_turn_id();
        let started = Instant::now();
        write_json_record(
            &self.log,
            "TURN",
            json!({
                "kind": "submitted",
                "timestamp": timestamp(),
                "turn_id": &turn_id,
            }),
        );
        self.log
            .write_and_flush(format!("USER turn_id={}\n{}\n", turn_id, prompt).as_bytes());

        let (tx, rx) = mpsc::channel();
        let cancel = CancellationToken::new();
        let cancel_state = Arc::new(Mutex::new(CancellationState::default()));
        let worker_cancel = cancel.clone();
        let tool_runtime = Arc::clone(&self.config.tool_runtime);
        let instructions = Arc::clone(&self.config.instructions);
        let log = self.log.clone();
        let raw_log = self.raw_log.clone();
        let session_telemetry = Arc::clone(&self.session_telemetry);
        let hrs = self.config.hrs.clone();
        let self_context_info = self.config.context_info;
        let worker_cancel_state = Arc::clone(&cancel_state);
        let worker_turn_id = turn_id.clone();
        let handle = match thread::Builder::new()
            .name("cpervisor-turn".to_string())
            .spawn(move || {
                write_json_record(
                    &log,
                    "TURN",
                    json!({
                        "kind": "started",
                        "timestamp": timestamp(),
                        "turn_id": &worker_turn_id,
                    }),
                );
                let mut sink = ExecutionSink {
                    log,
                    raw_log,
                    turn_id: worker_turn_id,
                    tx: tx.clone(),
                    reasoning_seen: false,
                    content_started: false,
                    log_text_open: false,
                    current_request: None,
                    context_info: self_context_info,
                    latest_context_tokens: None,
                    turn_prompt_tokens_finalized: 0,
                    turn_generated_tokens_finalized: 0,
                    session_telemetry,
                    cancel_state: worker_cancel_state,
                };
                let outcome = run_exchange(
                    provider.as_ref(),
                    &prompt,
                    &instructions,
                    &tool_runtime,
                    &mut sink,
                    &worker_cancel,
                    &hrs,
                    &prior_hrs,
                );
                sink.finish_log();
                let _ = tx.send(WorkerMessage::Outcome(outcome));
            }) {
            Ok(handle) => handle,
            Err(spawn_error) => {
                let error = Error::new("WORKER_SPAWN_FAILED", spawn_error);
                write_turn_outcome(
                    &self.log,
                    &turn_id,
                    started,
                    &ExchangeOutcome::Failed(error.clone()),
                );
                return Err(error);
            }
        };

        self.active = Some(ActiveTurn {
            id: turn_id.clone(),
            cancel,
            cancel_state,
            started,
            rx,
            handle: Some(handle),
            reported_outcome: None,
            duplicate_outcome: false,
        });
        Ok(turn_id)
    }

    pub(crate) fn poll(&mut self) -> Vec<RunnerEvent> {
        self.poll_after_initial_drain(|| {})
    }

    fn poll_after_initial_drain<F>(&mut self, after_initial_drain: F) -> Vec<RunnerEvent>
    where
        F: FnOnce(),
    {
        let mut events = Vec::new();
        let Some(active) = self.active.as_mut() else {
            return events;
        };

        drain_worker_messages(active, &mut events);
        after_initial_drain();

        if !active
            .handle
            .as_ref()
            .expect("active turn missing worker handle")
            .is_finished()
        {
            return events;
        }

        let mut active = self.active.take().expect("active turn disappeared");
        let join_result = active
            .handle
            .take()
            .expect("active turn missing worker handle")
            .join();
        drain_worker_messages(&mut active, &mut events);

        let outcome = if join_result.is_err() {
            ExchangeOutcome::Failed(Error::new(
                "WORKER_PANIC",
                "worker thread panicked before orderly completion",
            ))
        } else if active.duplicate_outcome {
            ExchangeOutcome::Failed(Error::new(
                "WORKER_DUPLICATE_OUTCOME",
                "worker reported more than one completion outcome",
            ))
        } else if let Some(outcome) = active.reported_outcome.take() {
            outcome
        } else {
            ExchangeOutcome::Failed(Error::new(
                "WORKER_OUTCOME_MISSING",
                "worker terminated without reporting a completion outcome",
            ))
        };

        write_turn_outcome(&self.log, &active.id, active.started, &outcome);
        events.push(RunnerEvent::Finished { outcome });
        events
    }
}

fn drain_worker_messages(active: &mut ActiveTurn, events: &mut Vec<RunnerEvent>) {
    loop {
        match active.rx.try_recv() {
            Ok(WorkerMessage::Event(event)) => events.push(event),
            Ok(WorkerMessage::Outcome(outcome)) => {
                if active.reported_outcome.is_some() {
                    active.duplicate_outcome = true;
                } else {
                    active.reported_outcome = Some(outcome);
                }
            }
            Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => break,
        }
    }
}

fn write_turn_outcome(log: &SharedLog, turn_id: &str, started: Instant, outcome: &ExchangeOutcome) {
    let elapsed_ms = started.elapsed().as_millis();
    let (status, code, message) = match outcome {
        ExchangeOutcome::Completed => ("completed", None, None),
        ExchangeOutcome::Cancelled => ("cancelled", None, None),
        ExchangeOutcome::Failed(error) => {
            ("failed", Some(error.code), Some(error.message.as_str()))
        }
    };
    write_json_record(
        log,
        "TURN",
        json!({
            "kind": "outcome",
            "event": format!("turn_{status}"),
            "timestamp": timestamp(),
            "turn_id": turn_id,
            "outcome": status,
            "code": code,
            "message": message,
            "elapsed_ms": elapsed_ms,
        }),
    );
}

fn next_turn_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let counter = TURN_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("t-{nanos}-{}-{counter}", std::process::id())
}
