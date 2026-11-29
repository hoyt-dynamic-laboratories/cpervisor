use crate::clock::timestamp;
use crate::display::{sanitize_display, DisplayMode};
use crate::provider::EngineEvent;
use serde_json::{json, Value};
use std::fmt::Display;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::process;
use std::sync::{Arc, Mutex, MutexGuard};

pub(crate) struct LogState {
    pub(crate) writer: BufWriter<File>,
}

#[derive(Clone)]
pub(crate) struct SharedLog {
    state: Arc<Mutex<LogState>>,
}

impl SharedLog {
    pub(crate) fn new(file: File) -> Self {
        Self {
            state: Arc::new(Mutex::new(LogState {
                writer: BufWriter::new(file),
            })),
        }
    }

    pub(crate) fn lock(&self) -> MutexGuard<'_, LogState> {
        match self.state.lock() {
            Ok(guard) => guard,
            Err(_) => log_failure_exit("logging coordination mutex poisoned"),
        }
    }

    pub(crate) fn write_and_flush(&self, bytes: &[u8]) {
        let mut state = self.lock();
        checked_write(&mut state.writer, bytes);
        checked_flush(&mut state.writer);
    }
}

const RAW_MAGIC: &[u8; 8] = b"CPRVRAW1";

pub(crate) struct RawLogState {
    writer: BufWriter<File>,
}

#[derive(Clone)]
pub(crate) struct SharedRawLog {
    state: Arc<Mutex<RawLogState>>,
}

impl SharedRawLog {
    pub(crate) fn new(mut file: File, empty: bool) -> Self {
        if empty {
            if let Err(error) = file.write_all(RAW_MAGIC) {
                log_failure_exit(format!("cannot initialize raw log: {error}"));
            }
            if let Err(error) = file.flush() {
                log_failure_exit(format!("cannot initialize raw log: {error}"));
            }
        }
        Self {
            state: Arc::new(Mutex::new(RawLogState {
                writer: BufWriter::new(file),
            })),
        }
    }

    fn write_frame(&self, metadata: Value, payload: &[u8]) {
        let metadata = match serde_json::to_vec(&metadata) {
            Ok(value) => value,
            Err(error) => log_failure_exit(format!("cannot serialize raw log metadata: {error}")),
        };
        let metadata_len = match u32::try_from(metadata.len()) {
            Ok(value) => value,
            Err(_) => log_failure_exit("raw log metadata too large"),
        };
        let payload_len = match u64::try_from(payload.len()) {
            Ok(value) => value,
            Err(_) => log_failure_exit("raw log payload too large"),
        };
        let mut state = match self.state.lock() {
            Ok(guard) => guard,
            Err(_) => log_failure_exit("raw logging coordination mutex poisoned"),
        };
        checked_write(&mut state.writer, &metadata_len.to_be_bytes());
        checked_write(&mut state.writer, &metadata);
        checked_write(&mut state.writer, &payload_len.to_be_bytes());
        checked_write(&mut state.writer, payload);
        checked_flush(&mut state.writer);
    }

    pub(crate) fn capture_start(&self, request_id: &str) {
        self.write_frame(
            json!({
                "kind": "capture_start",
                "timestamp": timestamp(),
                "request_id": request_id,
            }),
            &[],
        );
    }

    pub(crate) fn capture_chunk(&self, request_id: &str, payload: &[u8]) {
        self.write_frame(
            json!({
                "kind": "body_chunk",
                "timestamp": timestamp(),
                "request_id": request_id,
                "byte_length": payload.len(),
            }),
            payload,
        );
    }

    pub(crate) fn capture_end(&self, request_id: &str, outcome: &str) {
        self.write_frame(
            json!({
                "kind": "capture_end",
                "timestamp": timestamp(),
                "request_id": request_id,
                "outcome": outcome,
            }),
            &[],
        );
    }
}

pub(crate) fn write_json_record(log: &SharedLog, prefix: &str, value: Value) {
    let record = format!("{prefix} {value}\n");
    log.write_and_flush(record.as_bytes());
}

pub(crate) fn write_engine_event(log: &SharedLog, turn_id: &str, event: &EngineEvent) {
    let value = match event {
        EngineEvent::ModelRequest { ordinal } => json!({
            "kind": "model_request",
            "timestamp": timestamp(),
            "turn_id": turn_id,
            "ordinal": ordinal,
        }),
        EngineEvent::ModelRequestOutcome {
            ordinal,
            outcome,
            code,
        } => json!({
            "kind": "model_request_outcome",
            "event": format!("request_{outcome}"),
            "timestamp": timestamp(),
            "turn_id": turn_id,
            "ordinal": ordinal,
            "outcome": outcome,
            "code": code,
        }),
        EngineEvent::ToolCall {
            ordinal,
            name,
            call_id,
            arguments,
        } => json!({
            "kind": "tool_call",
            "phase": "started",
            "timestamp": timestamp(),
            "turn_id": turn_id,
            "ordinal": ordinal,
            "name": name,
            "call_id": call_id,
            "arguments": arguments,
        }),
        EngineEvent::ToolResult {
            ordinal,
            name,
            call_id,
            is_error,
            code,
            content,
        } => json!({
            "kind": "tool_result",
            "phase": "completed",
            "timestamp": timestamp(),
            "turn_id": turn_id,
            "ordinal": ordinal,
            "name": name,
            "call_id": call_id,
            "is_error": is_error,
            "code": code,
            "content": content,
        }),
        EngineEvent::ExchangeFailure { code, message } => json!({
            "kind": "exchange_failure",
            "timestamp": timestamp(),
            "turn_id": turn_id,
            "code": code,
            "message": message,
        }),
        EngineEvent::Cancellation => json!({
            "kind": "cancellation",
            "timestamp": timestamp(),
            "turn_id": turn_id,
            "state": "cancelled",
        }),
    };
    write_json_record(log, "CORE", value);
}

pub(crate) fn write_app_start(log: &SharedLog, revision: &str) {
    log.write_and_flush(format!("\n===== cpervisor Rev.{revision} =====\n").as_bytes());
    write_json_record(
        log,
        "APP",
        json!({
            "kind": "start",
            "timestamp": timestamp(),
            "revision": revision,
        }),
    );
}

pub(crate) fn write_app_exit(log: &SharedLog, status: &str, detail: Option<&str>) {
    write_json_record(
        log,
        "APP",
        json!({
            "kind": "exit",
            "timestamp": timestamp(),
            "status": status,
            "detail": detail,
        }),
    );
}

pub(crate) fn write_app_error(log: &SharedLog, code: &str, message: &str) {
    write_json_record(
        log,
        "APP",
        json!({
            "kind": "error",
            "timestamp": timestamp(),
            "code": code,
            "message": message,
        }),
    );
}

pub(crate) fn log_failure_exit(message: impl Display) -> ! {
    let message = sanitize_display(&message.to_string(), DisplayMode::Multiline);
    eprintln!("LOG_WRITE_FAILED: {message}");
    eprintln!(
        "APP {{\"kind\":\"exit\",\"timestamp\":\"{}\",\"status\":\"failed\",\"detail\":\"LOG_WRITE_FAILED\"}}",
        timestamp()
    );
    process::exit(1);
}

pub(crate) fn checked_write(writer: &mut BufWriter<File>, bytes: &[u8]) {
    if let Err(e) = writer.write_all(bytes) {
        log_failure_exit(e);
    }
}

pub(crate) fn checked_flush(writer: &mut BufWriter<File>) {
    if let Err(e) = writer.flush() {
        log_failure_exit(e);
    }
}
