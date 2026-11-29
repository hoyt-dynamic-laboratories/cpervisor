//! Thin model-facing adapters over installed native utilities and managed web retrieval.
use crate::logging::SharedLog;
use crate::process_runner::{run_process, ProcessOutput, ProcessSpec, StdoutSpec};
use crate::provider::{CancellationToken, ToolCall, ToolDefinition};
use crate::web::{self, Backend, WebRuntime};
use libc;
use serde_json::{json, Map, Value};
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::tool_definitions::{
    canonical_definitions, CURL_NAME, FETCH_URL_NAME, GREP_MAX_OUTPUT_BYTES, GREP_NAME,
    LIST_DIR_MAX_ENTRIES, LIST_DIR_MAX_OUTPUT_BYTES, LIST_DIR_NAME, LOCAL_TOOL_TIMEOUT_SECONDS,
    READ_FILE_MAX_BYTES, READ_FILE_NAME, SHELL_DEFAULT_TIMEOUT_SECONDS, SHELL_MAX_STDERR_BYTES,
    SHELL_MAX_STDOUT_BYTES, SHELL_MAX_TIMEOUT_SECONDS, SHELL_NAME, WEB_SEARCH_NAME, WGET_NAME,
    WRITE_FILE_MAX_BYTES, WRITE_FILE_NAME,
};

const TOOL_ARGUMENT_MAX_BYTES: usize = 2 * 1024 * 1024;
const LOCAL_STDERR_MAX_BYTES: usize = 64 * 1024;
const LIST_CAPTURE_MAX_BYTES: usize = 2 * 1024 * 1024;
const TEMP_ATTEMPTS: usize = 100;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone)]
pub(crate) struct ToolRuntime {
    cwd: PathBuf,
    web: Arc<WebRuntime>,
    search_providers: Vec<String>,
}

impl ToolRuntime {
    pub(crate) fn new(
        cwd: PathBuf,
        web_enabled: bool,
        search_providers: Vec<String>,
        log: SharedLog,
    ) -> Arc<Self> {
        Arc::new(Self {
            web: WebRuntime::new(web_enabled, cwd.clone(), log),
            search_providers,
            cwd,
        })
    }

}

#[derive(Debug, Clone)]
pub(crate) struct ToolExecution {
    pub content: String,
    pub is_error: bool,
    pub code: &'static str,
}

impl ToolExecution {
    fn success(value: Value) -> Self {
        Self {
            content: value.to_string(),
            is_error: false,
            code: "OK",
        }
    }

    fn error(code: &'static str, message: impl std::fmt::Display) -> Self {
        let message = message.to_string();
        Self {
            content: json!({
                "ok": false,
                "error": {"code": code, "message": message}
            })
            .to_string(),
            is_error: true,
            code,
        }
    }

    fn error_value(code: &'static str, value: Value) -> Self {
        Self {
            content: value.to_string(),
            is_error: true,
            code,
        }
    }

    fn from_web(value: web::WebExecution) -> Self {
        Self {
            content: value.content,
            is_error: value.is_error,
            code: value.code,
        }
    }
}

pub fn definitions() -> Vec<ToolDefinition> {
    canonical_definitions()
        .into_iter()
        .map(|definition| ToolDefinition {
            name: definition.name.to_string(),
            description: definition.description,
            parameters: definition.parameters,
        })
        .collect()
}

pub(crate) fn dispatch(
    runtime: &ToolRuntime,
    call: &ToolCall,
    cancel: &CancellationToken,
) -> ToolExecution {
    if call.arguments.len() > TOOL_ARGUMENT_MAX_BYTES {
        return ToolExecution::error(
            "INVALID_ARGUMENTS",
            format!(
                "tool arguments are {} bytes; limit is {} bytes",
                call.arguments.len(),
                TOOL_ARGUMENT_MAX_BYTES
            ),
        );
    }

    match call.name.as_str() {
        READ_FILE_NAME => read_file(runtime, &call.arguments, cancel),
        LIST_DIR_NAME => list_dir(runtime, &call.arguments, cancel),
        GREP_NAME => grep(runtime, &call.arguments, cancel),
        WRITE_FILE_NAME => write_file(runtime, &call.arguments, cancel),
        // `patch` intentionally has no normal dispatch arm while mothballed.
        SHELL_NAME => shell(runtime, &call.arguments, cancel),
        CURL_NAME => web_url_tool(
            runtime,
            CURL_NAME,
            &call.arguments,
            Some(Backend::Curl),
            cancel,
        ),
        WGET_NAME => web_url_tool(
            runtime,
            WGET_NAME,
            &call.arguments,
            Some(Backend::Wget),
            cancel,
        ),
        FETCH_URL_NAME => web_url_tool(runtime, FETCH_URL_NAME, &call.arguments, None, cancel),
        WEB_SEARCH_NAME => search_tool(runtime, &call.arguments, cancel),
        _ => ToolExecution::error(
            "UNSUPPORTED_TOOL",
            format!("unsupported tool: {}", call.name),
        ),
    }
}

fn parse_object(arguments: &str) -> Result<Map<String, Value>, ToolExecution> {
    let value: Value = serde_json::from_str(arguments).map_err(|error| {
        ToolExecution::error(
            "INVALID_ARGUMENTS",
            format!("arguments are not valid JSON: {error}"),
        )
    })?;
    value
        .as_object()
        .cloned()
        .ok_or_else(|| ToolExecution::error("INVALID_ARGUMENTS", "arguments must be a JSON object"))
}

fn require_keys(
    object: &Map<String, Value>,
    required: &[&str],
    optional: &[&str],
) -> Result<(), ToolExecution> {
    for key in required {
        if !object.contains_key(*key) {
            return Err(ToolExecution::error(
                "INVALID_ARGUMENTS",
                format!("missing required field: {key}"),
            ));
        }
    }
    let allowed: BTreeSet<&str> = required.iter().chain(optional.iter()).copied().collect();
    if let Some(key) = object.keys().find(|key| !allowed.contains(key.as_str())) {
        return Err(ToolExecution::error(
            "INVALID_ARGUMENTS",
            format!("unknown field: {key}"),
        ));
    }
    Ok(())
}

fn string_field<'a>(
    object: &'a Map<String, Value>,
    name: &str,
    nonempty: bool,
) -> Result<&'a str, ToolExecution> {
    match object.get(name).and_then(Value::as_str) {
        Some(value) if !nonempty || !value.is_empty() => Ok(value),
        _ if nonempty => Err(ToolExecution::error(
            "INVALID_ARGUMENTS",
            format!("{name} must be a non-empty string"),
        )),
        _ => Err(ToolExecution::error(
            "INVALID_ARGUMENTS",
            format!("{name} must be a string"),
        )),
    }
}

fn resolve_path(cwd: &Path, raw: &str) -> PathBuf {
    let path = Path::new(raw);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        cwd.join(path)
    }
}

fn reject_symlink_or_special(path: &Path, expected: &str) -> Result<fs::Metadata, ToolExecution> {
    let metadata = fs::symlink_metadata(path).map_err(|error| {
        ToolExecution::error(
            "FILE_UNREADABLE",
            format!("cannot inspect {}: {error}", path.display()),
        )
    })?;
    let file_type = metadata.file_type();
    if file_type.is_symlink() {
        return Err(ToolExecution::error(
            "UNSUPPORTED_SYMLINK",
            format!("{} is a symlink", path.display()),
        ));
    }
    let valid = match expected {
        "file" => file_type.is_file(),
        "dir" => file_type.is_dir(),
        _ => false,
    };
    if !valid {
        return Err(ToolExecution::error(
            "UNSUPPORTED_FILE_TYPE",
            format!("{} is not a regular {expected}", path.display()),
        ));
    }
    Ok(metadata)
}

fn executable_available(name: &str) -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|dir| {
        fs::metadata(dir.join(name))
            .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
    })
}

fn select_grep_backend_with<F>(exists: F) -> Option<&'static str>
where
    F: Fn(&str) -> bool,
{
    if exists("rg") {
        Some("rg")
    } else if exists("grep") {
        Some("grep")
    } else {
        None
    }
}

fn require_executable(name: &str) -> Result<(), ToolExecution> {
    if executable_available(name) {
        Ok(())
    } else {
        Err(ToolExecution::error(
            "DEPENDENCY_MISSING",
            format!("required executable is missing: {name}"),
        ))
    }
}

fn stderr_text(output: &ProcessOutput) -> String {
    String::from_utf8_lossy(&output.stderr.bytes)
        .trim()
        .to_string()
}

fn utility_incompatible(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("unknown option")
        || lower.contains("unrecognized option")
        || lower.contains("illegal option")
        || lower.contains("invalid option")
        || lower.contains("unknown predicate")
}

fn bounded_text(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_string()
}

fn process_error_code(output: &ProcessOutput) -> Option<&'static str> {
    if output.cancelled {
        Some("CANCELLED")
    } else if output.timed_out {
        Some("TOOL_TIMEOUT")
    } else if !output.process_group_cleaned {
        Some("PROCESS_CLEANUP_FAILED")
    } else if output.stderr.read_error.is_some()
        || output
            .stdout
            .as_ref()
            .is_some_and(|capture| capture.read_error.is_some())
    {
        Some("TOOL_CAPTURE_FAILED")
    } else if output.stdin_error.is_some() {
        Some("TOOL_STDIN_FAILED")
    } else if output.exit_code != Some(0) {
        Some("TOOL_EXECUTION_FAILED")
    } else {
        None
    }
}

fn spawn_error(executable: &str, error: crate::process_runner::ProcessSpawnError) -> ToolExecution {
    if error.error.kind() == io::ErrorKind::NotFound {
        ToolExecution::error(
            "DEPENDENCY_MISSING",
            format!("required executable is missing: {executable}"),
        )
    } else {
        ToolExecution::error(
            "TOOL_SPAWN_FAILED",
            format!("cannot start {executable}: {}", error.error),
        )
    }
}

fn read_file(runtime: &ToolRuntime, arguments: &str, cancel: &CancellationToken) -> ToolExecution {
    let object = match parse_object(arguments) {
        Ok(value) => value,
        Err(error) => return error,
    };
    if let Err(error) = require_keys(&object, &["path"], &[]) {
        return error;
    }
    let raw_path = match string_field(&object, "path", true) {
        Ok(value) => value,
        Err(error) => return error,
    };
    if let Err(error) = require_executable("cat") {
        return error;
    }
    let path = resolve_path(&runtime.cwd, raw_path);
    let metadata = match reject_symlink_or_special(&path, "file") {
        Ok(value) => value,
        Err(error) => return error,
    };
    if metadata.len() > READ_FILE_MAX_BYTES {
        return ToolExecution::error(
            "FILE_TOO_LARGE",
            format!(
                "{} is {} bytes; limit is {} bytes",
                path.display(),
                metadata.len(),
                READ_FILE_MAX_BYTES
            ),
        );
    }
    let output = match run_process(
        ProcessSpec {
            executable: "cat".into(),
            args: vec!["--".into(), path.as_os_str().to_owned()],
            cwd: runtime.cwd.clone(),
            stdin_bytes: None,
            stdout: StdoutSpec::Capture {
                limit: READ_FILE_MAX_BYTES as usize,
                terminate_on_limit: true,
            },
            stderr_limit: LOCAL_STDERR_MAX_BYTES,
            timeout: Duration::from_secs(LOCAL_TOOL_TIMEOUT_SECONDS),
        },
        cancel,
    ) {
        Ok(value) => value,
        Err(error) => return spawn_error("cat", error),
    };
    if output.stdout_limit_exceeded {
        return ToolExecution::error(
            "FILE_TOO_LARGE",
            format!(
                "{} exceeded the size limit while cat was reading it",
                path.display()
            ),
        );
    }
    if let Some(code) = process_error_code(&output) {
        let stderr = stderr_text(&output);
        if utility_incompatible(&stderr) {
            return ToolExecution::error(
                "DEPENDENCY_INCOMPATIBLE",
                format!("installed cat is incompatible with the required invocation: {stderr}"),
            );
        }
        return ToolExecution::error(code, format!("cat failed for {}: {stderr}", path.display()));
    }
    let bytes = output
        .stdout
        .as_ref()
        .map(|capture| capture.bytes.as_slice())
        .unwrap_or_default();
    let content = match std::str::from_utf8(bytes) {
        Ok(value) => value,
        Err(error) => {
            return ToolExecution::error(
                "INVALID_UTF8",
                format!("{} is not valid UTF-8: {error}", path.display()),
            )
        }
    };
    ToolExecution::success(json!({
        "ok": true,
        "backend": "cat",
        "path": raw_path,
        "content": content,
    }))
}

fn list_dir(runtime: &ToolRuntime, arguments: &str, cancel: &CancellationToken) -> ToolExecution {
    let object = match parse_object(arguments) {
        Ok(value) => value,
        Err(error) => return error,
    };
    if let Err(error) = require_keys(&object, &["path"], &[]) {
        return error;
    }
    let raw_path = match string_field(&object, "path", true) {
        Ok(value) => value,
        Err(error) => return error,
    };
    if let Err(error) = require_executable("find") {
        return error;
    }
    let path = resolve_path(&runtime.cwd, raw_path);
    if let Err(error) = reject_symlink_or_special(&path, "dir") {
        return error;
    }
    let output = match run_process(
        ProcessSpec {
            executable: "find".into(),
            args: vec![
                path.as_os_str().to_owned(),
                "-mindepth".into(),
                "1".into(),
                "-maxdepth".into(),
                "1".into(),
                "-printf".into(),
                "%f\\0%y\\0".into(),
            ],
            cwd: runtime.cwd.clone(),
            stdin_bytes: None,
            stdout: StdoutSpec::Capture {
                limit: LIST_CAPTURE_MAX_BYTES,
                terminate_on_limit: true,
            },
            stderr_limit: LOCAL_STDERR_MAX_BYTES,
            timeout: Duration::from_secs(LOCAL_TOOL_TIMEOUT_SECONDS),
        },
        cancel,
    ) {
        Ok(value) => value,
        Err(error) => return spawn_error("find", error),
    };
    if output.cancelled {
        return ToolExecution::error("CANCELLED", "list_dir cancelled");
    }
    if output.timed_out {
        return ToolExecution::error("TOOL_TIMEOUT", "find timed out while listing directory");
    }
    let bytes = output
        .stdout
        .as_ref()
        .map(|capture| capture.bytes.as_slice())
        .unwrap_or_default();
    let mut fields = bytes.split(|byte| *byte == 0);
    let mut entries = Vec::new();
    loop {
        let Some(name) = fields.next() else { break };
        let Some(kind) = fields.next() else { break };
        if name.is_empty() && kind.is_empty() {
            continue;
        }
        let name = String::from_utf8_lossy(name).into_owned();
        let kind = match kind.first().copied() {
            Some(b'f') => "file",
            Some(b'd') => "dir",
            Some(b'l') => "symlink",
            _ => "special",
        };
        entries.push((name, kind));
    }
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    let parsed_total = entries.len();
    let mut incomplete = output.stdout_limit_exceeded || parsed_total > LIST_DIR_MAX_ENTRIES;
    let mut emitted = Vec::new();
    for (name, kind) in entries.into_iter().take(LIST_DIR_MAX_ENTRIES) {
        let candidate = json!({"name": name, "type": kind});
        emitted.push(candidate);
        let probe = json!({"entries": &emitted}).to_string();
        if probe.len() + 1024 > LIST_DIR_MAX_OUTPUT_BYTES {
            emitted.pop();
            incomplete = true;
            break;
        }
    }
    if !output.process_group_cleaned
        || output.stderr.read_error.is_some()
        || output
            .stdout
            .as_ref()
            .is_some_and(|capture| capture.read_error.is_some())
    {
        return ToolExecution::error_value(
            "DIR_UNREADABLE",
            json!({
                "ok": false,
                "error": {"code": "DIR_UNREADABLE", "message": "find output capture or process-group cleanup failed"},
                "backend": "find",
                "path": raw_path,
                "entries": emitted,
                "incomplete": true,
            }),
        );
    }
    if output.exit_code != Some(0) && !output.stdout_limit_exceeded {
        let stderr = stderr_text(&output);
        if utility_incompatible(&stderr) {
            return ToolExecution::error(
                "DEPENDENCY_INCOMPATIBLE",
                format!("installed find is incompatible with the required invocation: {stderr}"),
            );
        }
        return ToolExecution::error_value(
            "DIR_UNREADABLE",
            json!({
                "ok": false,
                "error": {"code": "DIR_UNREADABLE", "message": bounded_text(&stderr, 4096)},
                "backend": "find",
                "path": raw_path,
                "entries": emitted,
                "incomplete": true,
            }),
        );
    }
    ToolExecution::success(json!({
        "ok": true,
        "backend": "find",
        "path": raw_path,
        "entries": emitted,
        "entries_observed": parsed_total,
        "incomplete": incomplete,
        "limits": {"entries": LIST_DIR_MAX_ENTRIES, "returned_bytes": LIST_DIR_MAX_OUTPUT_BYTES},
    }))
}

fn grep(runtime: &ToolRuntime, arguments: &str, cancel: &CancellationToken) -> ToolExecution {
    let object = match parse_object(arguments) {
        Ok(value) => value,
        Err(error) => return error,
    };
    if let Err(error) = require_keys(&object, &["path", "pattern"], &[]) {
        return error;
    }
    let raw_path = match string_field(&object, "path", true) {
        Ok(value) => value,
        Err(error) => return error,
    };
    let pattern = match string_field(&object, "pattern", false) {
        Ok(value) => value,
        Err(error) => return error,
    };
    if pattern.is_empty() {
        return ToolExecution::error("INVALID_ARGUMENTS", "pattern must be non-empty");
    }
    let path = resolve_path(&runtime.cwd, raw_path);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(value) => value,
        Err(error) => {
            return ToolExecution::error(
                "FILE_UNREADABLE",
                format!("cannot inspect {}: {error}", path.display()),
            )
        }
    };
    if metadata.file_type().is_symlink() || !(metadata.is_file() || metadata.is_dir()) {
        return ToolExecution::error(
            "UNSUPPORTED_FILE_TYPE",
            format!(
                "{} must be a regular file or directory and not a symlink",
                path.display()
            ),
        );
    }
    let backend = match select_grep_backend_with(executable_available) {
        Some(value) => value,
        None => {
            return ToolExecution::error("DEPENDENCY_MISSING", "grep requires installed rg or grep")
        }
    };
    let args: Vec<OsString> = if backend == "rg" {
        vec![
            "--json".into(),
            "--fixed-strings".into(),
            "--line-number".into(),
            "--with-filename".into(),
            "--hidden".into(),
            "--no-ignore".into(),
            "--no-follow".into(),
            "--".into(),
            pattern.into(),
            path.as_os_str().to_owned(),
        ]
    } else {
        vec![
            "-r".into(),
            "-F".into(),
            "-n".into(),
            "-H".into(),
            "-Z".into(),
            "-I".into(),
            "--".into(),
            pattern.into(),
            path.as_os_str().to_owned(),
        ]
    };
    let output = match run_process(
        ProcessSpec {
            executable: backend.into(),
            args,
            cwd: runtime.cwd.clone(),
            stdin_bytes: None,
            stdout: StdoutSpec::Capture {
                limit: GREP_MAX_OUTPUT_BYTES,
                terminate_on_limit: true,
            },
            stderr_limit: LOCAL_STDERR_MAX_BYTES,
            timeout: Duration::from_secs(LOCAL_TOOL_TIMEOUT_SECONDS),
        },
        cancel,
    ) {
        Ok(value) => value,
        Err(error) => return spawn_error(backend, error),
    };
    if output.cancelled {
        return ToolExecution::error("CANCELLED", "grep cancelled");
    }
    let bytes = output
        .stdout
        .as_ref()
        .map(|capture| capture.bytes.as_slice())
        .unwrap_or_default();
    let matches = if backend == "rg" {
        parse_rg_matches(bytes)
    } else {
        parse_gnu_grep_matches(bytes)
    };
    if output.timed_out {
        return partial_grep_error(
            "GREP_TIMEOUT",
            backend,
            raw_path,
            &output,
            matches,
            "search timed out",
        );
    }
    if output.stdout_limit_exceeded {
        return partial_grep_error(
            "GREP_OUTPUT_LIMIT",
            backend,
            raw_path,
            &output,
            matches,
            "search output limit reached",
        );
    }
    if !output.process_group_cleaned
        || output.stderr.read_error.is_some()
        || output
            .stdout
            .as_ref()
            .is_some_and(|capture| capture.read_error.is_some())
    {
        return partial_grep_error(
            "GREP_FAILED",
            backend,
            raw_path,
            &output,
            matches,
            "search output capture or process-group cleanup failed",
        );
    }
    let exit = output.exit_code;
    if exit == Some(1) && matches.is_empty() {
        return ToolExecution::success(json!({
            "ok": true,
            "backend": backend,
            "path": raw_path,
            "matches": [],
            "match_count": 0,
            "no_matches": true,
            "incomplete": false,
        }));
    }
    if exit != Some(0) {
        let stderr = stderr_text(&output);
        if utility_incompatible(&stderr) {
            return ToolExecution::error(
                "DEPENDENCY_INCOMPATIBLE",
                format!(
                    "installed {backend} is incompatible with the required grep contract: {stderr}"
                ),
            );
        }
        return partial_grep_error(
            "GREP_FAILED",
            backend,
            raw_path,
            &output,
            matches,
            &format!("search failed: {stderr}"),
        );
    }
    bounded_grep_success(backend, raw_path, matches)
}

fn parse_rg_matches(bytes: &[u8]) -> Vec<Value> {
    let mut matches = Vec::new();
    for line in bytes.split(|byte| *byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) != Some("match") {
            continue;
        }
        let data = &value["data"];
        let path = data["path"]["text"].as_str().unwrap_or("<non-utf8-path>");
        let line_number = data["line_number"].as_u64().unwrap_or(0);
        let text = data["lines"]["text"]
            .as_str()
            .unwrap_or("")
            .trim_end_matches(&['\r', '\n'][..]);
        matches.push(json!({"path": path, "line": line_number, "text": text}));
    }
    matches
}

fn parse_gnu_grep_matches(bytes: &[u8]) -> Vec<Value> {
    let mut matches = Vec::new();
    let mut cursor = 0usize;
    while cursor < bytes.len() {
        let Some(nul_rel) = bytes[cursor..].iter().position(|byte| *byte == 0) else {
            break;
        };
        let nul = cursor + nul_rel;
        let path = String::from_utf8_lossy(&bytes[cursor..nul]).into_owned();
        cursor = nul + 1;
        let Some(newline_rel) = bytes[cursor..].iter().position(|byte| *byte == b'\n') else {
            break;
        };
        let newline = cursor + newline_rel;
        let record = &bytes[cursor..newline];
        cursor = newline + 1;
        let Some(colon) = record.iter().position(|byte| *byte == b':') else {
            continue;
        };
        let line_number = String::from_utf8_lossy(&record[..colon])
            .parse::<u64>()
            .unwrap_or(0);
        let text = String::from_utf8_lossy(&record[colon + 1..]).into_owned();
        matches.push(json!({"path": path, "line": line_number, "text": text}));
    }
    matches
}

fn bounded_grep_success(backend: &str, path: &str, matches: Vec<Value>) -> ToolExecution {
    let observed = matches.len();
    let mut returned = matches;
    loop {
        let value = json!({
            "ok": returned.len() == observed,
            "backend": backend,
            "path": path,
            "match_count": observed,
            "matches_returned": returned.len(),
            "matches": &returned,
            "no_matches": false,
            "incomplete": returned.len() != observed,
            "incomplete_cause": if returned.len() == observed { Value::Null } else { Value::String("returned output limit".to_string()) },
        });
        if value.to_string().len() <= GREP_MAX_OUTPUT_BYTES || returned.is_empty() {
            return if returned.len() == observed {
                ToolExecution::success(value)
            } else {
                ToolExecution::error_value("GREP_OUTPUT_LIMIT", value)
            };
        }
        returned.pop();
    }
}

fn partial_grep_error(
    code: &'static str,
    backend: &str,
    path: &str,
    output: &ProcessOutput,
    matches: Vec<Value>,
    message: &str,
) -> ToolExecution {
    let observed = matches.len();
    let mut returned = matches;
    let stderr = bounded_text(&stderr_text(output), 4096);
    loop {
        let value = json!({
            "ok": false,
            "error": {"code": code, "message": bounded_text(message, 4096)},
            "backend": backend,
            "path": path,
            "match_count_observed": observed,
            "matches_returned": returned.len(),
            "matches": &returned,
            "incomplete": true,
            "stderr": stderr.as_str(),
        });
        if value.to_string().len() <= GREP_MAX_OUTPUT_BYTES || returned.is_empty() {
            return ToolExecution::error_value(code, value);
        }
        returned.pop();
    }
}

fn destination_parent(path: &Path) -> Result<&Path, ToolExecution> {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| {
            ToolExecution::error(
                "INVALID_ARGUMENTS",
                format!("{} has no usable parent directory", path.display()),
            )
        })
}

fn create_temp_file(parent: &Path) -> Result<(PathBuf, File), ToolExecution> {
    for _ in 0..TEMP_ATTEMPTS {
        let serial = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(".cpervisor.tmp.{}.{}", std::process::id(), serial));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&path)
        {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(ToolExecution::error(
                    "WRITE_FAILED",
                    format!(
                        "cannot create staging file in {}: {error}",
                        parent.display()
                    ),
                ))
            }
        }
    }
    Err(ToolExecution::error(
        "WRITE_FAILED",
        format!(
            "cannot allocate a unique staging file in {}",
            parent.display()
        ),
    ))
}

fn existing_regular_permissions(path: &Path) -> Result<Option<fs::Permissions>, ToolExecution> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() {
                return Err(ToolExecution::error(
                    "UNSUPPORTED_SYMLINK",
                    format!("{} is a symlink", path.display()),
                ));
            }
            if !metadata.file_type().is_file() {
                return Err(ToolExecution::error(
                    "UNSUPPORTED_FILE_TYPE",
                    format!("{} is not a regular file", path.display()),
                ));
            }
            Ok(Some(metadata.permissions()))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(ToolExecution::error(
            "FILE_UNREADABLE",
            format!("cannot inspect {}: {error}", path.display()),
        )),
    }
}

fn sync_staged(path: &Path) -> Result<(), ToolExecution> {
    let file = OpenOptions::new().write(true).open(path).map_err(|error| {
        ToolExecution::error(
            "WRITE_FAILED",
            format!("cannot reopen staging file {}: {error}", path.display()),
        )
    })?;
    file.sync_all().map_err(|error| {
        ToolExecution::error(
            "WRITE_FAILED",
            format!("cannot sync staging file {}: {error}", path.display()),
        )
    })
}

fn commit_new_without_replace(temp: &Path, destination: &Path) -> Result<(), ToolExecution> {
    match fs::hard_link(temp, destination) {
        Ok(()) => {
            fs::remove_file(temp).map_err(|error| {
                ToolExecution::error(
                    "WRITE_FAILED",
                    format!(
                        "created {} but cannot remove staging file {}: {error}",
                        destination.display(),
                        temp.display()
                    ),
                )
            })?;
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let _ = fs::remove_file(temp);
            Err(ToolExecution::error(
                "FILE_EXISTS",
                format!(
                    "{} already exists; overwrite is false",
                    destination.display()
                ),
            ))
        }
        Err(error) => {
            let _ = fs::remove_file(temp);
            Err(ToolExecution::error(
                "WRITE_FAILED",
                format!(
                    "cannot atomically create {}: {error}",
                    destination.display()
                ),
            ))
        }
    }
}

fn commit_replace(temp: &Path, destination: &Path) -> Result<(), ToolExecution> {
    fs::rename(temp, destination).map_err(|error| {
        let _ = fs::remove_file(temp);
        ToolExecution::error(
            "WRITE_FAILED",
            format!(
                "cannot atomically replace {}: {error}",
                destination.display()
            ),
        )
    })
}

fn write_file(runtime: &ToolRuntime, arguments: &str, cancel: &CancellationToken) -> ToolExecution {
    let object = match parse_object(arguments) {
        Ok(value) => value,
        Err(error) => return error,
    };
    if let Err(error) = require_keys(&object, &["path", "content"], &["overwrite"]) {
        return error;
    }
    let raw_path = match string_field(&object, "path", true) {
        Ok(value) => value,
        Err(error) => return error,
    };
    let content = match string_field(&object, "content", false) {
        Ok(value) => value,
        Err(error) => return error,
    };
    let overwrite = match object.get("overwrite") {
        None => false,
        Some(Value::Bool(value)) => *value,
        Some(_) => return ToolExecution::error("INVALID_ARGUMENTS", "overwrite must be boolean"),
    };
    if content.len() > WRITE_FILE_MAX_BYTES {
        return ToolExecution::error(
            "CONTENT_TOO_LARGE",
            format!(
                "content is {} bytes; limit is {} bytes",
                content.len(),
                WRITE_FILE_MAX_BYTES
            ),
        );
    }
    if let Err(error) = require_executable("cat") {
        return error;
    }
    let destination = resolve_path(&runtime.cwd, raw_path);
    let parent = match destination_parent(&destination) {
        Ok(value) => value,
        Err(error) => return error,
    };
    if let Err(error) = reject_symlink_or_special(parent, "dir") {
        return ToolExecution::error(
            "PARENT_UNAVAILABLE",
            format!(
                "parent {} is unavailable: {}",
                parent.display(),
                error.content
            ),
        );
    }
    let existing_permissions = match existing_regular_permissions(&destination) {
        Ok(value) => value,
        Err(error) => return error,
    };
    if existing_permissions.is_some() && !overwrite {
        return ToolExecution::error(
            "FILE_EXISTS",
            format!(
                "{} already exists; overwrite is false",
                destination.display()
            ),
        );
    }
    let (temp_path, temp_file) = match create_temp_file(parent) {
        Ok(value) => value,
        Err(error) => return error,
    };
    if let Some(permissions) = &existing_permissions {
        if let Err(error) = fs::set_permissions(&temp_path, permissions.clone()) {
            let _ = fs::remove_file(&temp_path);
            return ToolExecution::error(
                "WRITE_FAILED",
                format!("cannot preserve destination permissions: {error}"),
            );
        }
    }
    let output = match run_process(
        ProcessSpec {
            executable: "cat".into(),
            args: Vec::new(),
            cwd: runtime.cwd.clone(),
            stdin_bytes: Some(content.as_bytes().to_vec()),
            stdout: StdoutSpec::File(temp_file),
            stderr_limit: LOCAL_STDERR_MAX_BYTES,
            timeout: Duration::from_secs(LOCAL_TOOL_TIMEOUT_SECONDS),
        },
        cancel,
    ) {
        Ok(value) => value,
        Err(error) => {
            let _ = fs::remove_file(&temp_path);
            return spawn_error("cat", error);
        }
    };
    if let Some(code) = process_error_code(&output) {
        let _ = fs::remove_file(&temp_path);
        return ToolExecution::error(
            code,
            format!("cat staging write failed: {}", stderr_text(&output)),
        );
    }
    let mut replaced = existing_permissions.is_some();
    if overwrite {
        match existing_regular_permissions(&destination) {
            Ok(Some(permissions)) => {
                replaced = true;
                if let Err(error) = fs::set_permissions(&temp_path, permissions) {
                    let _ = fs::remove_file(&temp_path);
                    return ToolExecution::error(
                        "WRITE_FAILED",
                        format!("cannot preserve destination permissions: {error}"),
                    );
                }
            }
            Ok(None) => {}
            Err(error) => {
                let _ = fs::remove_file(&temp_path);
                return error;
            }
        }
    }
    if let Err(error) = sync_staged(&temp_path) {
        let _ = fs::remove_file(&temp_path);
        return error;
    }
    let commit = if overwrite {
        commit_replace(&temp_path, &destination)
    } else {
        commit_new_without_replace(&temp_path, &destination)
    };
    if let Err(error) = commit {
        return error;
    }
    ToolExecution::success(json!({
        "ok": true,
        "backend": "cat",
        "path": raw_path,
        "bytes_written": content.len(),
        "replaced": replaced,
    }))
}

fn shell(runtime: &ToolRuntime, arguments: &str, cancel: &CancellationToken) -> ToolExecution {
    let object = match parse_object(arguments) {
        Ok(value) => value,
        Err(error) => return error,
    };
    if let Err(error) = require_keys(&object, &["command"], &["timeout_seconds"]) {
        return error;
    }
    let command = match string_field(&object, "command", true) {
        Ok(value) => value,
        Err(error) => return error,
    };
    let timeout_seconds = match object.get("timeout_seconds") {
        None => SHELL_DEFAULT_TIMEOUT_SECONDS,
        Some(Value::Number(number)) => match number.as_u64() {
            Some(value) if (1..=SHELL_MAX_TIMEOUT_SECONDS).contains(&value) => value,
            _ => {
                return ToolExecution::error(
                    "INVALID_ARGUMENTS",
                    format!(
                        "timeout_seconds must be an integer from 1 through {}",
                        SHELL_MAX_TIMEOUT_SECONDS
                    ),
                )
            }
        },
        Some(_) => {
            return ToolExecution::error("INVALID_ARGUMENTS", "timeout_seconds must be an integer")
        }
    };
    if fs::metadata("/bin/sh").is_err() {
        return ToolExecution::error(
            "DEPENDENCY_MISSING",
            "required executable is missing: /bin/sh",
        );
    }
    let output = match run_process(
        ProcessSpec {
            executable: "/bin/sh".into(),
            args: vec!["-c".into(), command.into()],
            cwd: runtime.cwd.clone(),
            stdin_bytes: None,
            stdout: StdoutSpec::Capture {
                limit: SHELL_MAX_STDOUT_BYTES,
                terminate_on_limit: false,
            },
            stderr_limit: SHELL_MAX_STDERR_BYTES,
            timeout: Duration::from_secs(timeout_seconds),
        },
        cancel,
    ) {
        Ok(value) => value,
        Err(error) => return spawn_error("/bin/sh", error),
    };
    let stdout = output.stdout.as_ref();
    let command_succeeded = output.exit_code == Some(0) && output.signal.is_none();
    let value = json!({
        "ok": command_succeeded
            && !output.timed_out
            && !output.cancelled
            && output.process_group_cleaned
            && output.stderr.read_error.is_none()
            && stdout.map_or(true, |capture| capture.read_error.is_none()),
        "backend": "/bin/sh -c",
        "stdout": stdout.map(|capture| String::from_utf8_lossy(&capture.bytes).into_owned()).unwrap_or_default(),
        "stderr": String::from_utf8_lossy(&output.stderr.bytes).into_owned(),
        "exit_code": output.exit_code,
        "signal": output.signal,
        "timed_out": output.timed_out,
        "cancelled": output.cancelled,
        "stdout_truncated": stdout.is_some_and(|capture| capture.truncated),
        "stderr_truncated": output.stderr.truncated,
        "stdout_bytes_total": stdout.map(|capture| capture.total_bytes).unwrap_or(0),
        "stderr_bytes_total": output.stderr.total_bytes,
        "timeout_seconds": timeout_seconds,
        "process_group_cleaned": output.process_group_cleaned,
    });
    if output.cancelled {
        ToolExecution::error_value("CANCELLED", value)
    } else if output.timed_out {
        ToolExecution::error_value("SHELL_TIMEOUT", value)
    } else if !output.process_group_cleaned {
        ToolExecution::error_value("PROCESS_CLEANUP_FAILED", value)
    } else if output.stderr.read_error.is_some()
        || stdout.is_some_and(|capture| capture.read_error.is_some())
    {
        ToolExecution::error_value("SHELL_CAPTURE_FAILED", value)
    } else if !command_succeeded {
        ToolExecution::error_value("SHELL_COMMAND_FAILED", value)
    } else {
        ToolExecution::success(value)
    }
}

fn contextualize_web_error(
    mut result: web::WebExecution,
    tool: &str,
    url: &str,
    query: Option<&str>,
    backend: Option<Backend>,
) -> web::WebExecution {
    if !result.is_error {
        return result;
    }
    let Ok(mut value) = serde_json::from_str::<Value>(&result.content) else {
        return result;
    };
    let Some(object) = value.as_object_mut() else {
        return result;
    };
    object
        .entry("tool".to_string())
        .or_insert_with(|| Value::String(tool.to_string()));
    object
        .entry("url".to_string())
        .or_insert_with(|| Value::String(url.to_string()));
    if let Some(query) = query {
        object
            .entry("query".to_string())
            .or_insert_with(|| Value::String(query.to_string()));
    }
    if let Some(backend) = backend {
        object
            .entry("backend".to_string())
            .or_insert_with(|| Value::String(backend.name().to_string()));
    }
    result.content = value.to_string();
    result
}

fn web_url_tool(
    runtime: &ToolRuntime,
    tool: &'static str,
    arguments: &str,
    fixed_backend: Option<Backend>,
    cancel: &CancellationToken,
) -> ToolExecution {
    let object = match parse_object(arguments) {
        Ok(value) => value,
        Err(error) => return error,
    };
    if let Err(error) = require_keys(&object, &["url"], &[]) {
        return error;
    }
    let url = match string_field(&object, "url", true) {
        Ok(value) => value,
        Err(error) => return error,
    };
    if !runtime.web.enabled() {
        let error =
            web::WebExecution::simple_error("WEB_DISABLED", "managed web access is disabled");
        return ToolExecution::from_web(contextualize_web_error(error, tool, url, None, None));
    }
    let backend = match web::select_transport(fixed_backend) {
        Ok(value) => value,
        Err(error) => {
            return ToolExecution::from_web(contextualize_web_error(error, tool, url, None, None));
        }
    };
    let result = if tool == FETCH_URL_NAME {
        web::fetch_url(&runtime.web, url, backend, cancel)
    } else {
        web::raw_retrieve(&runtime.web, tool, url, backend, cancel)
    };
    ToolExecution::from_web(contextualize_web_error(
        result,
        tool,
        url,
        None,
        Some(backend),
    ))
}

fn search_tool(
    runtime: &ToolRuntime,
    arguments: &str,
    cancel: &CancellationToken,
) -> ToolExecution {
    let object = match parse_object(arguments) {
        Ok(value) => value,
        Err(error) => return error,
    };
    if let Err(error) = require_keys(&object, &["query"], &["max_results"]) {
        return error;
    }
    let query = match string_field(&object, "query", true) {
        Ok(value) if !value.trim().is_empty() => value,
        Ok(_) => {
            return ToolExecution::error(
                "INVALID_ARGUMENTS",
                "query must contain non-whitespace text",
            )
        }
        Err(error) => return error,
    };
    let max_results = match object.get("max_results") {
        None => 5usize,
        Some(Value::Number(number)) => match number.as_u64() {
            Some(value) if (1..=10).contains(&value) => value as usize,
            _ => {
                return ToolExecution::error(
                    "INVALID_ARGUMENTS",
                    "max_results must be an integer from 1 through 10",
                )
            }
        },
        Some(_) => {
            return ToolExecution::error("INVALID_ARGUMENTS", "max_results must be an integer")
        }
    };
    if !runtime.web.enabled() {
        let error =
            web::WebExecution::simple_error("WEB_DISABLED", "managed web access is disabled");
        return ToolExecution::from_web(contextualize_web_error(
            error,
            WEB_SEARCH_NAME,
            "provider-chain",
            Some(query),
            None,
        ));
    }
    let backend = match web::select_transport(None) {
        Ok(value) => value,
        Err(error) => {
            return ToolExecution::from_web(contextualize_web_error(
                error,
                WEB_SEARCH_NAME,
                "provider-chain",
                Some(query),
                None,
            ));
        }
    };
    let result = web::web_search(
        &runtime.web,
        query,
        max_results,
        &runtime.search_providers,
        backend,
        cancel,
    );
    ToolExecution::from_web(contextualize_web_error(
        result,
        WEB_SEARCH_NAME,
        "provider-chain",
        Some(query),
        Some(backend),
    ))
}
