//! Core conversation orchestration for repeated tool execution.
use crate::ehrso::Hrs;
use crate::logging::log_failure_exit;
use crate::provider::{
    AssistantMessage, CancellationToken, EngineEvent, Error, Message, Provider, ProviderOutcome,
    Request, Sink, ToolCall, ToolMessage,
};
use crate::tools;
use std::collections::HashSet;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExchangeOutcome {
    Completed,
    Cancelled,
    Failed(Error),
}

fn fail(
    sink: &mut dyn Sink,
    code: &'static str,
    message: impl std::fmt::Display,
) -> ExchangeOutcome {
    let error = Error::new(code, message);
    sink.engine_event(EngineEvent::ExchangeFailure {
        code: error.code,
        message: error.message.clone(),
    });
    ExchangeOutcome::Failed(error)
}

fn cancelled(sink: &mut dyn Sink) -> ExchangeOutcome {
    sink.engine_event(EngineEvent::Cancellation);
    ExchangeOutcome::Cancelled
}

fn provider_request(
    provider: &dyn Provider,
    ordinal: usize,
    messages: &[Message],
    tools: &[crate::provider::ToolDefinition],
    sink: &mut dyn Sink,
    cancel: &CancellationToken,
) -> Result<AssistantMessage, ExchangeOutcome> {
    if cancel.is_cancelled() {
        let outcome = cancelled(sink);
        sink.engine_event(EngineEvent::ModelRequestOutcome {
            ordinal,
            outcome: "cancelled",
            code: None,
        });
        return Err(outcome);
    }

    match provider.infer(&Request { messages, tools }, sink, cancel) {
        ProviderOutcome::Completed(completion) => {
            sink.engine_event(EngineEvent::ModelRequestOutcome {
                ordinal,
                outcome: "completed",
                code: None,
            });
            if cancel.is_cancelled() {
                Err(cancelled(sink))
            } else {
                Ok(completion.assistant)
            }
        }
        ProviderOutcome::Cancelled => {
            let outcome = cancelled(sink);
            sink.engine_event(EngineEvent::ModelRequestOutcome {
                ordinal,
                outcome: "cancelled",
                code: None,
            });
            Err(outcome)
        }
        ProviderOutcome::Failed(error) => {
            sink.engine_event(EngineEvent::ModelRequestOutcome {
                ordinal,
                outcome: "failed",
                code: Some(error.code),
            });
            Err(fail(sink, error.code, error.message))
        }
    }
}

fn validate_call_batch(calls: &[ToolCall]) -> Result<(), Error> {
    let mut ids = HashSet::with_capacity(calls.len());
    for call in calls {
        if call.id.trim().is_empty() {
            return Err(Error::new(
                "PROTOCOL_FAILED",
                "tool call is missing a usable call ID",
            ));
        }
        if call.name.trim().is_empty() {
            return Err(Error::new(
                "PROTOCOL_FAILED",
                format!("tool call {} is missing a function name", call.id),
            ));
        }
        if !ids.insert(call.id.as_str()) {
            return Err(Error::new(
                "PROTOCOL_FAILED",
                format!("duplicate tool call ID in one response: {}", call.id),
            ));
        }
    }
    Ok(())
}

pub fn run_exchange(
    provider: &dyn Provider,
    prompt: &str,
    instructions: &str,
    tool_runtime: &tools::ToolRuntime,
    sink: &mut dyn Sink,
    cancel: &CancellationToken,
    hrs: &Hrs,
    prior_hrs: &str,
) -> ExchangeOutcome {
    let tool_definitions = tools::definitions();
    let mut messages = vec![
        Message::System(instructions.to_string()),
        Message::User(prior_hrs.to_string()),
        Message::User(prompt.to_string()),
    ];
    let mut tool_calls_used = 0usize;
    let mut model_requests_used = 0usize;

    loop {
        if cancel.is_cancelled() {
            return cancelled(sink);
        }

        model_requests_used += 1;
        sink.engine_event(EngineEvent::ModelRequest {
            ordinal: model_requests_used,
        });
        let assistant = match provider_request(
            provider,
            model_requests_used,
            &messages,
            &tool_definitions,
            sink,
            cancel,
        ) {
            Ok(message) => message,
            Err(outcome) => return outcome,
        };

        hrs.append("llama", &assistant.content);

        if assistant.tool_calls.is_empty() {
            messages.push(Message::Assistant(assistant));
            return ExchangeOutcome::Completed;
        }

        if let Err(error) = validate_call_batch(&assistant.tool_calls) {
            return fail(sink, error.code, error.message);
        }

        let calls = assistant.tool_calls.clone();
        messages.push(Message::Assistant(assistant));

        for call in calls {
            if cancel.is_cancelled() {
                return cancelled(sink);
            }

            tool_calls_used += 1;
            sink.engine_event(EngineEvent::ToolCall {
                ordinal: tool_calls_used,
                name: call.name.clone(),
                call_id: call.id.clone(),
                arguments: call.arguments.clone(),
            });

            let call_text = serde_json::to_string(&serde_json::json!({
                "name": &call.name,
                "arguments": &call.arguments,
            }))
            .unwrap_or_else(|error| {
                log_failure_exit(format!("cannot serialize HRS tool call: {error}"))
            });
            hrs.append("tool_call", &call_text);

            let execution = tools::dispatch(tool_runtime, &call, cancel);
            hrs.append("tool_result", &execution.content);
            sink.engine_event(EngineEvent::ToolResult {
                ordinal: tool_calls_used,
                name: call.name.clone(),
                call_id: call.id.clone(),
                is_error: execution.is_error,
                code: execution.code,
                content: execution.content.clone(),
            });
            messages.push(Message::Tool(ToolMessage {
                call_id: call.id,
                content: execution.content,
            }));

            if cancel.is_cancelled() {
                return cancelled(sink);
            }
        }
    }
}
